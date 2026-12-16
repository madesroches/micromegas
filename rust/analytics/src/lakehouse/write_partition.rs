use crate::{
    lakehouse::async_parquet_writer::AsyncParquetWriter, response_writer::Logger, time::TimeRange,
};
use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use datafusion::{
    arrow::{
        array::{Array, ArrayRef, AsArray, RecordBatch},
        datatypes::{DataType, Schema},
    },
    parquet::{
        arrow::AsyncArrowWriter,
        basic::Compression,
        file::properties::{WriterProperties, WriterVersion},
    },
};
use micromegas_ingestion::data_lake_connection::DataLakeConnection;
use micromegas_telemetry::blob_storage::BlobStorage;
use micromegas_tracing::prelude::*;
use object_store::ObjectStoreExt;
use object_store::buffered::BufWriter;
use sqlx::{Connection, PgConnection, PgPool, Row};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock, atomic::AtomicI64};
use std::time::Duration;
use tokio::sync::mpsc::Receiver;

use super::{partition::Partition, partition_source_data, view::ViewMetadata};

/// Adds a file to the temporary_files table for cleanup.
///
/// Files added to temporary_files will be automatically deleted by the cleanup process
/// after the expiration time. The default expiration is 1 hour from now.
pub async fn add_file_for_cleanup<'c, E>(executor: E, file_path: &str, file_size: i64) -> Result<()>
where
    E: sqlx::PgExecutor<'c>,
{
    let expiration = Utc::now()
        + TimeDelta::try_hours(1)
            .with_context(|| "calculating expiration time for temporary file")?;

    instrument_named!(
        sqlx::query("INSERT INTO temporary_files VALUES ($1, $2, $3)")
            .bind(file_path)
            .bind(file_size)
            .bind(expiration)
            .execute(executor),
        "sql_insert_temporary_file"
    )
    .await
    .with_context(|| format!("adding file {file_path} to temporary files for cleanup"))?;

    Ok(())
}

/// A set of rows for a partition, along with their time range.
pub struct PartitionRowSet {
    pub rows_time_range: TimeRange,
    pub rows: RecordBatch,
    /// The true maximum value of the view's declared `Concatenated` leading sort column across
    /// this row set (`begin`, for `thread_spans`). `None` for every sender except
    /// `thread_spans_view.rs`, the only view that declares that ordering today; see
    /// `Partition::max_sort_key_time`'s docs for the field it eventually feeds.
    pub max_sort_key_time: Option<DateTime<Utc>>,
}

impl PartitionRowSet {
    /// Takes `max_sort_key_time` as a required third argument (rather than defaulting it to
    /// `None`) so every future caller has to make an explicit choice. `None` happens to be
    /// correct for every caller today -- none of them declares a `Concatenated` event-time
    /// ordering -- but a defaulted `new()` would hand that `None` out silently, and a future view
    /// that does declare the ordering could be wired through `::new` and get a wrong bound with
    /// no signal at all. The failure mode of a silent default here is a scan check that trusts a
    /// bound nobody computed.
    pub fn new(
        rows_time_range: TimeRange,
        rows: RecordBatch,
        max_sort_key_time: Option<DateTime<Utc>>,
    ) -> Self {
        Self {
            rows_time_range,
            rows,
            max_sort_key_time,
        }
    }
}

#[span_fn]
async fn retire_expired_partitions_batch(
    lake: &DataLakeConnection,
    expiration: DateTime<Utc>,
) -> Result<bool> {
    let batch_size: i32 = 1000;
    let mut transaction = lake.db_pool.begin().await?;
    let rows = instrument_named!(
        sqlx::query(
            "DELETE FROM lakehouse_partitions
         WHERE (view_set_name, view_instance_id, begin_insert_time, end_insert_time) IN (
             SELECT view_set_name, view_instance_id, begin_insert_time, end_insert_time
             FROM lakehouse_partitions
             WHERE end_insert_time < $1
             LIMIT $2
         )
         RETURNING file_path, file_size;",
        )
        .bind(expiration)
        .bind(batch_size)
        .fetch_all(&mut *transaction),
        "sql_delete_expired_partitions_batch"
    )
    .await
    .with_context(|| "deleting expired partitions batch")?;

    if rows.is_empty() {
        return Ok(false);
    }
    let count = rows.len();
    for row in &rows {
        let file_path: Option<String> = row.try_get("file_path")?;
        let file_size: i64 = row.try_get("file_size")?;
        if let Some(path) = file_path {
            debug!("retiring expired partition file {path} ({file_size} bytes)");
            add_file_for_cleanup(&mut *transaction, &path, file_size).await?;
        }
    }
    transaction.commit().await.with_context(|| "commit")?;
    info!("retired {count} expired partitions");
    Ok(count == batch_size as usize)
}

#[span_fn]
pub async fn retire_expired_partitions(
    lake: &DataLakeConnection,
    expiration: DateTime<Utc>,
) -> Result<()> {
    while retire_expired_partitions_batch(lake, expiration).await? {}
    Ok(())
}

/// A new partition overlaps an existing one that the write's retire step did not replace (SQLSTATE
/// 23P01 on `lakehouse_partitions_no_overlap`). Typed so that a caller that can recompute its
/// plan, such as the JIT views racing another writer, can tell it apart from other failures.
#[derive(Debug, thiserror::Error)]
#[error(
    "new partition {view_set_name}/{view_instance_id} [{}, {}] overlaps an existing partition \
     that this write's retire step ({retire_match:?}) did not replace, so this write cannot \
     replace it (likely a concurrent materialization or merge). Retire the conflicting partition \
     (e.g. retire_partition_by_metadata) or align the requested range/delta, then retry. \
     Postgres detail: {detail}",
    begin.to_rfc3339(),
    end.to_rfc3339()
)]
pub struct PartitionOverlapConflict {
    pub view_set_name: String,
    pub view_instance_id: String,
    pub begin: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub retire_match: RetireMatch,
    pub detail: String,
}

/// Which SQL predicate `retire_partitions` uses to find partitions to replace.
///
/// There is no JIT registry to infer "this view regroups blocks across runs" from
/// `view_set_name`/`view_instance_id` alone, so callers must say which rule applies to them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetireMatch {
    /// The existing partition is fully contained in the new
    /// `[begin_insert_time, end_insert_time]` range (`begin_insert_time >= $3 AND end_insert_time
    /// <= $4`, with an exact-match special case when the new range is degenerate). Correct
    /// whenever a view's cut points are stable across materialization runs: a rewritten range
    /// either exactly reproduces an old partition's range (matched by the exact-match case) or
    /// strictly extends it (matched by containment). This holds for every non-JIT (batch/merge)
    /// partition write and for an `InsertTime` JIT bucket that has no partition straddling its
    /// edge. Used by everything except the two `BlockOrder::EventTime` JIT views and an
    /// `InsertTime` JIT bucket with such a straddling partition.
    Containment,
    /// An *inclusive* insert-range intersection test -- `tstzrange(begin, end, '[]') &&
    /// tstzrange($3, $4, '[]')` -- with same-run siblings excluded by identity (see
    /// `same_run_ranges` below). The `'[]'` bounds matter twice over: a partition's
    /// `[begin_insert_time, end_insert_time]` is the inclusive min/max of its blocks' insert
    /// times, so two partitions that merely *touch* at one instant can both contain a block at
    /// that instant and must be considered intersecting; and an inclusive range is never empty,
    /// so degenerate `[t, t]` partitions (on either side) intersect anything containing `t` --
    /// with Postgres's default half-open ranges, `tstzrange(t, t)` is empty and `&&` is
    /// vacuously false.
    ///
    /// Also used by an `InsertTime` JIT bucket when a partition written at another rung (for
    /// example a legacy hour partition written while the hour was still open) straddles the
    /// bucket's edge: the straddler is replaced rather than tripping the exclusion constraint.
    ///
    /// Required by `thread_spans_view.rs` / `net_spans_view.rs`, whose `BlockOrder::EventTime`
    /// grouping can move an *earlier* cut point between `jit_update` runs (see
    /// `jit_partitions::group_blocks_into_partitions`), so a later run's narrower spec can leave
    /// behind a stale, wider partition that merely *overlaps* the new range instead of being
    /// contained by it -- `Containment` alone would never retire it, and the subsequent insert
    /// would trip the `lakehouse_partitions_no_overlap` exclusion constraint.
    ///
    /// Tolerated gap: retiring the stale partition and inserting the new, narrower one are two
    /// statements in one transaction, so a range the old partition covered but the new one does not
    /// yet (a sibling later in the same `jit_update` loop covers it) is transiently missing until
    /// that sibling is written -- or, if the loop fails, until the next successful `jit_update`.
    /// Tolerable because JIT partitions are regenerated on demand from `blocks_view` and are not
    /// the source of truth for their own data.
    Overlap,
}

/// Retires partitions from the active set.
///
/// `retire_match` selects the SQL predicate (see `RetireMatch`): `Containment` is an insert-range
/// containment test on the *existing* partition (with an exact-match special case for a
/// degenerate new range), correct whenever a view's cut points are stable across runs.
/// `Overlap` additionally matches (and retires) an existing partition that merely overlaps the new
/// range without containing it, which `BlockOrder::EventTime` JIT views need because their cut
/// points can move between runs, and an `InsertTime` JIT bucket needs when a partition of another
/// rung straddles it.
///
/// `same_run_ranges` lists the exact `(begin_insert_time, end_insert_time)` pairs the calling
/// `jit_update` run has already written (or found already up to date) earlier in its own loop; a
/// row matching one of these pairs is never retired, even when the `retire_match` predicate
/// would otherwise match it (see `RetireMatch::Overlap`'s docs for why this is identity-, not
/// shape-, based). Only meaningful for `RetireMatch::Overlap` -- pass `&[]` for `Containment`.
#[expect(clippy::too_many_arguments)]
#[span_fn]
pub async fn retire_partitions(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    view_set_name: &str,
    view_instance_id: &str,
    begin_insert_time: DateTime<Utc>,
    end_insert_time: DateTime<Utc>,
    retire_match: RetireMatch,
    same_run_ranges: &[TimeRange],
    logger: Arc<dyn Logger>,
) -> Result<()> {
    // For RetireMatch::Containment: this is not an overlap test, we need to assume that we are
    // not making a new smaller partition where a bigger one existed. It gets tricky in the jit
    // case where a partition can have only one block and begin_insert == end_insert -- handled by
    // the exact-match branch below. RetireMatch::Overlap (thread_spans/net_spans, and InsertTime JIT buckets beside a straddling
    // partition) additionally
    // matches a stale, wider partition that only overlaps the new range; see RetireMatch's docs.
    let same_run_begins: Vec<DateTime<Utc>> = same_run_ranges.iter().map(|r| r.begin).collect();
    let same_run_ends: Vec<DateTime<Utc>> = same_run_ranges.iter().map(|r| r.end).collect();

    //todo: use DELETE+RETURNING
    let old_partitions = match retire_match {
        RetireMatch::Containment if begin_insert_time == end_insert_time => {
            // For identical timestamps, look for exact matches to handle single-block partitions
            instrument_named!(
                sqlx::query(
                    "SELECT file_path, file_size
             FROM lakehouse_partitions
             WHERE view_set_name = $1
             AND view_instance_id = $2
             AND begin_insert_time = $3
             AND end_insert_time = $3
             ;",
                )
                .bind(view_set_name)
                .bind(view_instance_id)
                .bind(begin_insert_time)
                .fetch_all(&mut **transaction),
                "sql_select_old_partitions"
            )
            .await
            .with_context(|| "listing old partitions (exact match)")?
        }
        RetireMatch::Containment => {
            // For time ranges, use inclusive inequalities
            instrument_named!(
                sqlx::query(
                    "SELECT file_path, file_size
             FROM lakehouse_partitions
             WHERE view_set_name = $1
             AND view_instance_id = $2
             AND begin_insert_time >= $3
             AND end_insert_time <= $4
             ;",
                )
                .bind(view_set_name)
                .bind(view_instance_id)
                .bind(begin_insert_time)
                .bind(end_insert_time)
                .fetch_all(&mut **transaction),
                "sql_select_old_partitions"
            )
            .await
            .with_context(|| "listing old partitions (range)")?
        }
        RetireMatch::Overlap => {
            // Inclusive-bounds intersection, with rows matching a same-run range excluded by
            // identity; see RetireMatch::Overlap's docs for why the bounds must be '[]'.
            instrument_named!(
                sqlx::query(
                    "SELECT file_path, file_size
             FROM lakehouse_partitions
             WHERE view_set_name = $1
             AND view_instance_id = $2
             AND tstzrange(begin_insert_time, end_insert_time, '[]') && tstzrange($3, $4, '[]')
             AND NOT EXISTS (
                 SELECT 1 FROM unnest($5::timestamptz[], $6::timestamptz[]) AS same_run(b, e)
                 WHERE same_run.b = begin_insert_time AND same_run.e = end_insert_time
             )
             ;",
                )
                .bind(view_set_name)
                .bind(view_instance_id)
                .bind(begin_insert_time)
                .bind(end_insert_time)
                .bind(&same_run_begins)
                .bind(&same_run_ends)
                .fetch_all(&mut **transaction),
                "sql_select_old_partitions"
            )
            .await
            .with_context(|| "listing old partitions (overlap)")?
        }
    };

    // LOG: Found partitions for retirement (only if any found)
    if !old_partitions.is_empty() {
        logger
            .write_log_entry(format!(
                "[RETIRE_FOUND] view={}/{} time_range=[{}, {}] found_partitions={}",
                view_set_name,
                view_instance_id,
                begin_insert_time,
                end_insert_time,
                old_partitions.len()
            ))
            .await?;
    }

    let mut file_paths = Vec::new();
    for old_part in &old_partitions {
        let file_path: Option<String> = old_part.try_get("file_path")?;
        let file_size: i64 = old_part.try_get("file_size")?;
        if let Some(path) = file_path {
            logger
                .write_log_entry(format!(
                    "adding out of date partition {path} to temporary files to be deleted"
                ))
                .await?;
            add_file_for_cleanup(&mut **transaction, &path, file_size).await?;
            file_paths.push(path);
        }
    }

    match retire_match {
        RetireMatch::Containment if begin_insert_time == end_insert_time => {
            // For identical timestamps, delete exact matches to handle single-block partitions
            instrument_named!(
                sqlx::query(
                    "DELETE from lakehouse_partitions
             WHERE view_set_name = $1
             AND view_instance_id = $2
             AND begin_insert_time = $3
             AND end_insert_time = $3
             ;",
                )
                .bind(view_set_name)
                .bind(view_instance_id)
                .bind(begin_insert_time)
                .execute(&mut **transaction),
                "sql_delete_old_partitions"
            )
            .await
            .with_context(|| "deleting out of date partitions (exact match)")?
        }
        RetireMatch::Containment => {
            // For time ranges, use inclusive inequalities
            instrument_named!(
                sqlx::query(
                    "DELETE from lakehouse_partitions
             WHERE view_set_name = $1
             AND view_instance_id = $2
             AND begin_insert_time >= $3
             AND end_insert_time <= $4
             ;",
                )
                .bind(view_set_name)
                .bind(view_instance_id)
                .bind(begin_insert_time)
                .bind(end_insert_time)
                .execute(&mut **transaction),
                "sql_delete_old_partitions"
            )
            .await
            .with_context(|| "deleting out of date partitions (range)")?
        }
        RetireMatch::Overlap => {
            // Same predicate (and same-run exclusion) as the SELECT above, so exactly the rows
            // just listed (and scheduled for cleanup) are deleted.
            instrument_named!(
                sqlx::query(
                    "DELETE from lakehouse_partitions
             WHERE view_set_name = $1
             AND view_instance_id = $2
             AND tstzrange(begin_insert_time, end_insert_time, '[]') && tstzrange($3, $4, '[]')
             AND NOT EXISTS (
                 SELECT 1 FROM unnest($5::timestamptz[], $6::timestamptz[]) AS same_run(b, e)
                 WHERE same_run.b = begin_insert_time AND same_run.e = end_insert_time
             )
             ;",
                )
                .bind(view_set_name)
                .bind(view_instance_id)
                .bind(begin_insert_time)
                .bind(end_insert_time)
                .bind(&same_run_begins)
                .bind(&same_run_ends)
                .execute(&mut **transaction),
                "sql_delete_old_partitions"
            )
            .await
            .with_context(|| "deleting out of date partitions (overlap)")?
        }
    };
    Ok(())
}

/// What an advisory lock key guards. It is hashed into the key so two purposes never collide on
/// the same (view, instance, range).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LockPurpose {
    /// Serializes the insert of a partition (`insert_partition`).
    Insert,
    /// Held for the whole extract of a unit or bucket by a refresher, so concurrent refreshers
    /// don't each extract it. A separate key space keeps the short insert lock of other writers
    /// from waiting on an extract.
    Refresh,
}

/// Generates a deterministic advisory lock key for a partition range.
pub fn partition_lock_key(
    purpose: LockPurpose,
    view_set_name: &str,
    view_instance_id: &str,
    begin_insert_time: DateTime<Utc>,
    end_insert_time: DateTime<Utc>,
) -> i64 {
    let mut hasher = DefaultHasher::new();
    purpose.hash(&mut hasher);
    view_set_name.hash(&mut hasher);
    view_instance_id.hash(&mut hasher);
    begin_insert_time.hash(&mut hasher);
    end_insert_time.hash(&mut hasher);
    hasher.finish() as i64
}

/// Delay before retry number `attempt` (0-based) of the refresh lock: 50 ms doubling up to 2 s,
/// scaled by `0.5 + 0.5 * jitter` (`jitter` in `[0, 1]`) so waiters on one key don't retry in
/// lockstep.
pub fn refresh_lock_delay(attempt: u32, jitter: f64) -> Duration {
    const BASE_MS: u64 = 50;
    const CAP_MS: u64 = 2000;
    let backoff_ms = BASE_MS
        .saturating_mul(1u64.checked_shl(attempt).unwrap_or(u64::MAX))
        .min(CAP_MS);
    Duration::from_micros(((backoff_ms * 1000) as f64 * (0.5 + 0.5 * jitter)).round() as u64)
}

/// A transaction-scoped advisory lock held on its own pooled connection. The holder does all its
/// database work on [`RefreshLock::conn`]: advisory locks are re-entrant per session, so a
/// connection shared between two refreshers would hand both the lock.
pub struct RefreshLock {
    transaction: sqlx::Transaction<'static, sqlx::Postgres>,
}

impl RefreshLock {
    /// The connection that owns the lock.
    pub fn conn(&mut self) -> &mut PgConnection {
        &mut self.transaction
    }

    /// Commits what the holder wrote on the lock's connection and releases the lock.
    pub async fn commit(self) -> Result<()> {
        instrument_named!(self.transaction.commit(), "sql_transaction_commit")
            .await
            .with_context(|| "committing the refresh lock transaction")
    }

    /// Releases the lock when nothing was written. A failure is only logged: the lock goes away
    /// with the session either way.
    pub async fn release(self) {
        if let Err(e) = self.transaction.rollback().await {
            warn!("releasing the refresh lock failed: {e:?}");
        }
    }
}

/// Takes the advisory lock `key` for the lifetime of the returned [`RefreshLock`], polling with a
/// jittered backoff until it is free. No connection is held while waiting, so waiters don't fill
/// the pool. There is no deadline: cancelling the caller ends the wait, and dropping the lock
/// queues the rollback that sqlx flushes when the connection returns to the pool.
pub async fn acquire_refresh_lock(pool: &PgPool, key: i64) -> Result<RefreshLock> {
    let mut attempt: u32 = 0;
    loop {
        let mut transaction = instrument_named!(pool.begin(), "sql_transaction_begin")
            .await
            .with_context(|| "beginning the refresh lock transaction")?;
        // Scoped to this transaction so the connection, idle for the length of the extract,
        // survives a server-wide timeout shorter than an extract. The bound still frees the key
        // if a bug ever leaks the transaction.
        sqlx::query("SET LOCAL idle_in_transaction_session_timeout = '30min';")
            .execute(&mut *transaction)
            .await
            .with_context(|| "setting idle_in_transaction_session_timeout")?;
        let acquired: bool = instrument_named!(
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1);")
                .bind(key)
                .fetch_one(&mut *transaction),
            "sql_advisory_try_lock"
        )
        .await
        .with_context(|| "trying the refresh advisory lock")?;
        if acquired {
            return Ok(RefreshLock { transaction });
        }
        transaction
            .rollback()
            .await
            .with_context(|| "giving back the connection while waiting for the refresh lock")?;
        tokio::time::sleep(refresh_lock_delay(attempt, rand::random::<f64>())).await;
        attempt = attempt.saturating_add(1);
    }
}

/// Runs `delete_if_orphan` on every file of `partitions`, logging failures.
pub(crate) async fn delete_orphans(
    conn: &mut PgConnection,
    blob_storage: &BlobStorage,
    partitions: &[Partition],
) {
    for file_path in partitions.iter().filter_map(|p| p.file_path.as_ref()) {
        if let Err(cleanup_err) = delete_if_orphan(conn, blob_storage, file_path).await {
            warn!("delete_if_orphan failed for {file_path}: {cleanup_err}");
        }
    }
}

/// `delete_orphans` on a pooled connection, for callers that hold none.
pub(crate) async fn delete_orphans_pooled(lake: &DataLakeConnection, partitions: &[Partition]) {
    match lake.db_pool.acquire().await {
        Ok(mut conn) => delete_orphans(&mut conn, &lake.blob_storage, partitions).await,
        Err(e) => warn!("no connection to clean up uncommitted partition files: {e}"),
    }
}

/// Logs each committed partition and warms its file in the cache.
pub(crate) fn log_and_warm_committed(lake: &DataLakeConnection, partitions: &[Partition]) {
    for partition in partitions {
        info!(
            "[PARTITION_WRITE_COMMIT] view={}/{} time_range=[{}, {}] file_path={:?} - lock released",
            &partition.view_metadata.view_set_name,
            &partition.view_metadata.view_instance_id,
            partition.begin_insert_time(),
            partition.end_insert_time(),
            partition.file_path
        );
        if let Some(file_path) = &partition.file_path {
            lake.warm_object(file_path, partition.file_size);
        }
    }
}

/// Deletes `file_path` from object storage unless a partition row references it.
///
/// A failed commit may still have been applied server-side, so the returned error alone can't
/// tell us whether the file is orphaned. Check the authoritative state instead: the path carries
/// a per-write UUID, so if no `lakehouse_partitions` row references it, nothing ever will and it
/// is safe to delete.
pub(crate) async fn delete_if_orphan(
    conn: &mut PgConnection,
    blob_storage: &BlobStorage,
    file_path: &str,
) -> Result<()> {
    let referenced = instrument_named!(
        sqlx::query("SELECT 1 FROM lakehouse_partitions WHERE file_path = $1 LIMIT 1;")
            .bind(file_path)
            .fetch_optional(&mut *conn),
        "sql_select_partition_file_referenced"
    )
    .await
    .with_context(|| "checking whether partition file is referenced")?
    .is_some();
    if !referenced {
        let path = object_store::path::Path::from(file_path);
        blob_storage
            .inner()
            .delete(&path)
            .await
            .with_context(|| format!("deleting orphaned partition file {file_path}"))?;
    }
    Ok(())
}

/// Inserts a partition into `lakehouse_partitions`, retiring whatever `retire_match` says it
/// replaces first.
///
/// Not intended as a general-purpose API: `write_partition_from_rows` is the production entry
/// point that builds the `Partition` this function inserts. This is `pub` only so
/// `rust/analytics/tests/` (an external crate) can drive the SQL plumbing directly in a
/// persistence round-trip test, mirroring `thread_spans_view::update_partition`'s reason for
/// being `pub`.
///
/// Runs in a transaction opened on `conn`: a plain `BEGIN` on a pooled connection, a savepoint on
/// a [`RefreshLock`]'s, where only the savepoint rolls back on failure.
#[span_fn]
pub async fn insert_partition(
    lake: &DataLakeConnection,
    conn: &mut PgConnection,
    partition: &Partition,
    retire_match: RetireMatch,
    same_run_ranges: &[TimeRange],
    logger: Arc<dyn Logger>,
) -> Result<()> {
    let result =
        insert_partition_transaction(&mut *conn, partition, retire_match, same_run_ranges, logger)
            .await;
    if result.is_err()
        && let Some(file_path) = &partition.file_path
    {
        // The insert failed. A failed commit may still have been applied server-side, so we
        // can't assume the file is unreferenced -- delete_if_orphan checks and deletes only if
        // nothing references it. Best-effort: never mask the original error.
        if let Err(cleanup_err) = delete_if_orphan(conn, &lake.blob_storage, file_path).await {
            warn!("delete_if_orphan failed for {file_path}: {cleanup_err}");
        }
    }
    result
}

#[span_fn]
async fn insert_partition_transaction(
    conn: &mut PgConnection,
    partition: &Partition,
    retire_match: RetireMatch,
    same_run_ranges: &[TimeRange],
    logger: Arc<dyn Logger>,
) -> Result<()> {
    // Generate deterministic lock key for this partition
    let lock_key = partition_lock_key(
        LockPurpose::Insert,
        &partition.view_metadata.view_set_name,
        &partition.view_metadata.view_instance_id,
        partition.begin_insert_time(),
        partition.end_insert_time(),
    );

    let mut transaction = instrument_named!(conn.begin(), "sql_transaction_begin").await?;

    debug!(
        "[PARTITION_LOCK] view={}/{} time_range=[{}, {}] lock_key={} - acquiring advisory lock",
        &partition.view_metadata.view_set_name,
        &partition.view_metadata.view_instance_id,
        partition.begin_insert_time(),
        partition.end_insert_time(),
        lock_key
    );

    // Acquire advisory lock - this will block until we can proceed
    // pg_advisory_xact_lock automatically releases when transaction ends.
    // The lock only serializes writers of this exact (view, instance, range) key, avoiding
    // duplicate work. Correctness against overlapping writers of *different* ranges depends on
    // retire_match: under RetireMatch::Containment (every caller except thread_spans/net_spans
    // and InsertTime JIT buckets beside a straddling partition), it is enforced by the
    // lakehouse_partitions_no_overlap exclusion constraint at insert time --
    // a losing writer's insert fails loudly (PartitionOverlapConflict). Under RetireMatch::Overlap,
    // the Overlap retire step below routes around that constraint (it can delete a
    // differently-ranged, already-committed partition before this insert), so two concurrent
    // writers of different, overlapping ranges are instead reconciled afterwards -- by the next
    // `jit_update`'s up-to-date check for thread_spans/net_spans, by `resolve_bucket_coverage` and
    // `write_bucket_locked` for InsertTime JIT buckets -- not by the exclusion
    // constraint; see `RetireMatch::Overlap`'s docs.
    instrument_named!(
        sqlx::query("SELECT pg_advisory_xact_lock($1);")
            .bind(lock_key)
            .execute(&mut *transaction),
        "sql_advisory_lock"
    )
    .await
    .with_context(|| "acquiring advisory lock")?;

    // Decode source_data_hash back to the row count (it's stored as i64 little-endian bytes)
    let source_row_count = partition_source_data::hash_to_object_count(&partition.source_data_hash)
        .with_context(|| "decoding source_data_hash to row count")?;

    // LOG: Lock acquired, starting partition write
    logger
        .write_log_entry(format!(
            "[PARTITION_WRITE_START] view={}/{} time_range=[{}, {}] source_rows={} - lock acquired",
            partition.view_metadata.view_set_name,
            partition.view_metadata.view_instance_id,
            partition.begin_insert_time(),
            partition.end_insert_time(),
            source_row_count
        ))
        .await?;

    // Which partitions this call replaces depends on retire_match (see RetireMatch's docs):
    // Containment only replaces partitions fully covered by this write's range; Overlap (the two
    // BlockOrder::EventTime JIT views, and InsertTime JIT buckets beside a straddling partition)
    // also replaces a stale partition that merely overlaps it.
    retire_partitions(
        &mut transaction,
        &partition.view_metadata.view_set_name,
        &partition.view_metadata.view_instance_id,
        partition.begin_insert_time(),
        partition.end_insert_time(),
        retire_match,
        same_run_ranges,
        logger.clone(),
    )
    .await
    .with_context(|| "retire_partitions")?;

    debug!(
        "[PARTITION_INSERT_ATTEMPT] view={}/{} time_range=[{}, {}] source_rows={} file_path={:?}",
        &partition.view_metadata.view_set_name,
        &partition.view_metadata.view_instance_id,
        partition.begin_insert_time(),
        partition.end_insert_time(),
        source_row_count,
        partition.file_path
    );

    let insert_result = insert_partition_row(&mut transaction, partition).await;

    match insert_result {
        Ok(_) => {
            debug!(
                "[PARTITION_INSERT_SUCCESS] view={}/{} time_range=[{}, {}] source_rows={}",
                &partition.view_metadata.view_set_name,
                &partition.view_metadata.view_instance_id,
                partition.begin_insert_time(),
                partition.end_insert_time(),
                source_row_count
            );
        }
        Err(ref e) => {
            logger
                .write_log_entry(format!(
                    "[PARTITION_INSERT_ERROR] view={}/{} time_range=[{}, {}] source_rows={} error={}",
                    partition.view_metadata.view_set_name,
                    partition.view_metadata.view_instance_id,
                    partition.begin_insert_time(),
                    partition.end_insert_time(),
                    source_row_count,
                    e
                ))
                .await?;
            return Err(insert_failure(
                partition,
                retire_match,
                insert_result.unwrap_err(),
            ));
        }
    };

    // On failure the transaction rolls back and the caller's delete_if_orphan reclaims the
    // now-unreferenced parquet file.
    instrument_named!(transaction.commit(), "sql_transaction_commit")
        .await
        .with_context(|| "commit")?;

    info!(
        "[PARTITION_WRITE_REGISTERED] view={}/{} time_range=[{}, {}] file_path={:?}",
        &partition.view_metadata.view_set_name,
        &partition.view_metadata.view_instance_id,
        partition.begin_insert_time(),
        partition.end_insert_time(),
        partition.file_path
    );
    Ok(())
}

/// Replaces every partition of `view_meta` contained in `unit_range` by `partitions`, in one
/// transaction: readers see either the old rows or all of the new ones, never a gap. The
/// partitions must tile a sub-range of `unit_range` and have been written by `write_file`
/// without being registered.
///
/// On any failure every file of `partitions` that no row references is deleted, as
/// `insert_partition` does for its single file; a `PartitionOverlapConflict` rolls the whole
/// transaction back.
///
/// Like `insert_partition`, runs in a transaction opened on `conn`.
#[span_fn]
pub async fn insert_partitions_replacing(
    lake: &DataLakeConnection,
    conn: &mut PgConnection,
    view_meta: &ViewMetadata,
    unit_range: TimeRange,
    partitions: &[Partition],
    logger: Arc<dyn Logger>,
) -> Result<()> {
    let result = insert_partitions_replacing_transaction(
        &mut *conn, view_meta, unit_range, partitions, logger,
    )
    .await;
    if result.is_err() {
        delete_orphans(conn, &lake.blob_storage, partitions).await;
    }
    result
}

#[span_fn]
async fn insert_partitions_replacing_transaction(
    conn: &mut PgConnection,
    view_meta: &ViewMetadata,
    unit_range: TimeRange,
    partitions: &[Partition],
    logger: Arc<dyn Logger>,
) -> Result<()> {
    let lock_key = partition_lock_key(
        LockPurpose::Insert,
        &view_meta.view_set_name,
        &view_meta.view_instance_id,
        unit_range.begin,
        unit_range.end,
    );
    let mut transaction = instrument_named!(conn.begin(), "sql_transaction_begin").await?;
    instrument_named!(
        sqlx::query("SELECT pg_advisory_xact_lock($1);")
            .bind(lock_key)
            .execute(&mut *transaction),
        "sql_advisory_lock"
    )
    .await
    .with_context(|| "acquiring advisory lock")?;

    logger
        .write_log_entry(format!(
            "[PARTITION_WRITE_START] view={}/{} time_range=[{}, {}] nb_partitions={} - lock acquired",
            view_meta.view_set_name,
            view_meta.view_instance_id,
            unit_range.begin,
            unit_range.end,
            partitions.len()
        ))
        .await?;

    retire_partitions(
        &mut transaction,
        &view_meta.view_set_name,
        &view_meta.view_instance_id,
        unit_range.begin,
        unit_range.end,
        RetireMatch::Containment,
        &[],
        logger.clone(),
    )
    .await
    .with_context(|| "retire_partitions")?;

    for partition in partitions {
        if let Err(e) = insert_partition_row(&mut transaction, partition).await {
            logger
                .write_log_entry(format!(
                    "[PARTITION_INSERT_ERROR] view={}/{} time_range=[{}, {}] error={}",
                    partition.view_metadata.view_set_name,
                    partition.view_metadata.view_instance_id,
                    partition.begin_insert_time(),
                    partition.end_insert_time(),
                    e
                ))
                .await?;
            return Err(insert_failure(partition, RetireMatch::Containment, e));
        }
    }

    instrument_named!(transaction.commit(), "sql_transaction_commit")
        .await
        .with_context(|| "commit")?;

    for partition in partitions {
        info!(
            "[PARTITION_WRITE_REGISTERED] view={}/{} time_range=[{}, {}] file_path={:?}",
            &partition.view_metadata.view_set_name,
            &partition.view_metadata.view_instance_id,
            partition.begin_insert_time(),
            partition.end_insert_time(),
            partition.file_path
        );
    }
    Ok(())
}

/// Inserts one partition row inside `transaction`.
async fn insert_partition_row(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    partition: &Partition,
) -> std::result::Result<(), sqlx::Error> {
    // Insert the new partition with format version 2. Explicit column list (rather
    // than a bare positional VALUES(...)) so the statement's dependency on the table's shape is
    // visible at the call site: Postgres's ALTER TABLE ... ADD COLUMN always appends, so a bare
    // positional list cannot mis-bind from an ordinary migration, but it also can't catch a
    // *missing* bind -- adding column 15 without touching this statement would compile, run, and
    // silently store NULL forever. Naming every column (and partition_format_version's literal
    // `2` by name rather than by ordinal) is what makes that omission catchable in review.
    instrument_named!(
        sqlx::query(
            "INSERT INTO lakehouse_partitions (
                 view_set_name,
                 view_instance_id,
                 begin_insert_time,
                 end_insert_time,
                 min_event_time,
                 max_event_time,
                 updated,
                 file_path,
                 file_size,
                 file_schema_hash,
                 source_data_hash,
                 num_rows,
                 partition_format_version,
                 sort_order,
                 max_sort_key_time
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, 2, $13, $14);",
        )
        .bind(&*partition.view_metadata.view_set_name)
        .bind(&*partition.view_metadata.view_instance_id)
        .bind(partition.begin_insert_time())
        .bind(partition.end_insert_time())
        .bind(partition.min_event_time())
        .bind(partition.max_event_time())
        .bind(partition.updated)
        .bind(&partition.file_path)
        .bind(partition.file_size)
        .bind(&partition.view_metadata.file_schema_hash)
        .bind(&partition.source_data_hash)
        .bind(partition.num_rows)
        .bind(&partition.sort_order)
        .bind(partition.max_sort_key_time)
        .execute(&mut **transaction),
        "sql_insert_partition"
    )
    .await
    .map(|_| ())
}

/// Translates an exclusion-constraint violation (raw SQLSTATE 23P01) into a legible domain error:
/// it means an existing partition overlaps this one without being matched by this transaction's
/// retire step (RetireMatch::Containment: not fully contained by the new range;
/// RetireMatch::Overlap: not matched by the intersection predicate either, e.g. still committed by
/// a concurrent writer racing this one -- see RetireMatch::Overlap's "Concurrent writers" docs) --
/// e.g. a concurrent maintenance merge committed a wider partition.
fn insert_failure(
    partition: &Partition,
    retire_match: RetireMatch,
    e: sqlx::Error,
) -> anyhow::Error {
    let overlap_detail = e.as_database_error().and_then(|db_err| {
        (db_err.constraint() == Some("lakehouse_partitions_no_overlap")).then(|| db_err.to_string())
    });
    match overlap_detail {
        Some(detail) => PartitionOverlapConflict {
            view_set_name: partition.view_metadata.view_set_name.to_string(),
            view_instance_id: partition.view_metadata.view_instance_id.to_string(),
            begin: partition.begin_insert_time(),
            end: partition.end_insert_time(),
            retire_match,
            detail,
        }
        .into(),
        None => e.into(),
    }
}

/// Result of writing rows to a partition file.
struct PartitionWriteResult {
    num_rows: i64,
    file_path: Option<String>,
    file_size: i64,
    event_time_range: Option<TimeRange>,
    max_sort_key_time: Option<DateTime<Utc>>,
}

/// Result of `write_rows_and_track_times`: the partition's event time range, alongside the
/// folded `max_sort_key_time`. `pub` because `write_rows_and_track_times` is itself `pub` and is
/// called from `rust/analytics/tests/`, which compiles as an external crate.
#[derive(Debug)]
pub struct RowSetTrackingResult {
    pub event_time_range: Option<TimeRange>,
    pub max_sort_key_time: Option<DateTime<Utc>>,
}

/// Guards a declared non-nullable field against a `NULL` slipping through undetected.
///
/// The parquet writer does not enforce declared nullability itself: for a required top-level
/// leaf, `ArrowLevels` has no definition levels, so `write_leaf` treats every index as non-null
/// and a `NULL` in the batch is silently written as the type's default value (e.g. `""` for
/// `Utf8`) rather than rejected. Builder-based views already catch this via
/// `RecordBatch::try_new`'s own nullability check; what this guard adds is coverage for the two
/// kinds of batch that bypass that check -- `blocks` (`rows_to_record_batch`, whose schema is
/// inferred from Postgres and never compared to the declared one) and every DataFusion-produced
/// batch (`SqlBatchView` transforms, every merge). One `null_count()` per declared non-nullable
/// column per batch.
fn check_non_nullable_columns(batch: &RecordBatch, file_schema: &Schema, desc: &str) -> Result<()> {
    // Positional, not by-name: the parquet writer zips the declared schema's
    // fields against the batch's columns by position with no name check, and a batch's column
    // names need not match the declared schema's at all (e.g. `blocks`, whose batch is built
    // from Postgres column aliases while the declared schema uses `processes.foo`-style names).
    // A by-name lookup would therefore silently skip the check for exactly the view that needs
    // it most.
    for (i, field) in file_schema.fields().iter().enumerate() {
        if field.is_nullable() {
            continue;
        }
        let Some(column) = batch.columns().get(i) else {
            continue;
        };
        if column.null_count() > 0 {
            anyhow::bail!(
                "writing partition {desc}: column {} ({:?}) is declared NOT NULL but the batch \
                 carries {} null value(s)",
                i,
                field.name(),
                column.null_count()
            );
        }
    }
    Ok(())
}

/// Default size, in MiB, at which the parquet writer flushes the in-progress row group.
pub const DEFAULT_ROW_GROUP_FLUSH_MB: usize = 100;

/// Pure parse of the raw `MICROMEGAS_PARQUET_ROW_GROUP_FLUSH_MB` value; unset, unparseable, or 0
/// yield the default (warning on the latter two). Testable without mutating the process env.
pub fn parse_row_group_flush_bytes(raw: Result<String, std::env::VarError>) -> usize {
    let default = DEFAULT_ROW_GROUP_FLUSH_MB * 1024 * 1024;
    match raw {
        Err(_) => default,
        Ok(s) => match s.trim().parse::<usize>() {
            Ok(mb) if mb > 0 => mb.saturating_mul(1024 * 1024),
            _ => {
                warn!(
                    "Invalid MICROMEGAS_PARQUET_ROW_GROUP_FLUSH_MB value '{s}', using default {DEFAULT_ROW_GROUP_FLUSH_MB} MB"
                );
                default
            }
        },
    }
}

/// Reads `MICROMEGAS_PARQUET_ROW_GROUP_FLUSH_MB` once and caches the result, since it is
/// consulted on every partition write.
pub fn row_group_flush_bytes() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        parse_row_group_flush_bytes(std::env::var("MICROMEGAS_PARQUET_ROW_GROUP_FLUSH_MB"))
    })
}

/// Per-row byte length of a string/binary array, or `None` for any other type.
fn var_len_sizes(array: &dyn Array) -> Option<Vec<usize>> {
    let n = array.len();
    match array.data_type() {
        DataType::Utf8 => {
            let a = array.as_string::<i32>();
            Some((0..n).map(|i| a.value_length(i) as usize).collect())
        }
        DataType::LargeUtf8 => {
            let a = array.as_string::<i64>();
            Some((0..n).map(|i| a.value_length(i) as usize).collect())
        }
        DataType::Binary => {
            let a = array.as_binary::<i32>();
            Some((0..n).map(|i| a.value_length(i) as usize).collect())
        }
        DataType::LargeBinary => {
            let a = array.as_binary::<i64>();
            Some((0..n).map(|i| a.value_length(i) as usize).collect())
        }
        DataType::Utf8View => {
            let a = array.as_string_view();
            Some(a.views().iter().map(|v| (*v as u32) as usize).collect())
        }
        DataType::BinaryView => {
            let a = array.as_binary_view();
            Some(a.views().iter().map(|v| (*v as u32) as usize).collect())
        }
        _ => None,
    }
}

fn add_column_sizes(column: &ArrayRef, sizes: &mut [usize]) {
    let n = column.len();
    if n == 0 {
        return;
    }
    let data_type = column.data_type();
    if let Some(w) = data_type.primitive_width() {
        sizes.iter_mut().for_each(|s| *s += w);
        return;
    }
    match data_type {
        DataType::Boolean => sizes.iter_mut().for_each(|s| *s += 1),
        DataType::FixedSizeBinary(w) => sizes.iter_mut().for_each(|s| *s += *w as usize),
        DataType::Dictionary(key_type, _) => {
            let key_width = key_type.primitive_width().unwrap_or(0);
            let dict = column.as_any_dictionary();
            if dict.values().is_empty() {
                sizes.iter_mut().for_each(|s| *s += key_width);
                return;
            }
            match var_len_sizes(dict.values().as_ref()) {
                Some(lens) => {
                    let keys = dict.normalized_keys();
                    for (i, s) in sizes.iter_mut().enumerate() {
                        *s += key_width;
                        // A null row's raw key can be out of bounds for the values array.
                        if dict.keys().is_valid(i) {
                            *s += lens[keys[i]];
                        }
                    }
                }
                None => {
                    let per_row = column.get_array_memory_size() / n;
                    sizes.iter_mut().for_each(|s| *s += per_row);
                }
            }
        }
        _ => {
            if let Some(lens) = var_len_sizes(column.as_ref()) {
                for (s, l) in sizes.iter_mut().zip(lens) {
                    *s += l;
                }
            } else {
                let per_row = column.get_array_memory_size() / n;
                sizes.iter_mut().for_each(|s| *s += per_row);
            }
        }
    }
}

/// Estimated uncompressed bytes per row, summed over all columns.
pub fn estimate_row_sizes(batch: &RecordBatch) -> Vec<usize> {
    let mut sizes = vec![0usize; batch.num_rows()];
    for column in batch.columns() {
        add_column_sizes(column, &mut sizes);
    }
    sizes
}

/// Contiguous `(offset, len)` ranges whose estimated size stays within `budget`; a single row
/// over the budget gets its own range. An empty input yields no ranges.
pub fn slice_ranges(row_sizes: &[usize], budget: usize) -> Vec<(usize, usize)> {
    let mut ranges = vec![];
    let mut start = 0;
    let mut acc = 0usize;
    for (i, &size) in row_sizes.iter().enumerate() {
        if i > start && acc.saturating_add(size) > budget {
            ranges.push((start, i - start));
            start = i;
            acc = 0;
        }
        acc = acc.saturating_add(size);
    }
    if start < row_sizes.len() {
        ranges.push((start, row_sizes.len() - start));
    }
    ranges
}

/// Writes rows from the stream and tracks event time ranges.
///
/// Also folds a running `max_sort_key_time` across every received `PartitionRowSet`: the
/// partition-level value is `Some(max)` only if *every* received row set carried `Some` -- a
/// single `None` poisons the whole partition to `None`. This must be a running `max`, never
/// "last row set wins": this function is shared by four multi-row-set senders, and
/// `BlockPartitionSpec` in particular streams row sets *out of order* via `buffer_unordered`
/// (`block_partition_spec.rs`), where "last wins" would be actively wrong. `thread_spans_view.rs`
/// sends exactly one row set today, so the distinction is invisible there, but do not let that
/// fact simplify this fold away.
#[span_fn]
pub async fn write_rows_and_track_times(
    rb_stream: &mut Receiver<Result<PartitionRowSet, anyhow::Error>>,
    arrow_writer: &mut AsyncArrowWriter<AsyncParquetWriter>,
    file_schema: &Schema,
    logger: &Arc<dyn Logger>,
    desc: &str,
    flush_threshold_bytes: usize,
) -> Result<RowSetTrackingResult> {
    let mut min_event_time: Option<DateTime<Utc>> = None;
    let mut max_event_time: Option<DateTime<Utc>> = None;
    let mut max_sort_key_time: Option<DateTime<Utc>> = None;
    let mut any_row_set = false;
    let mut all_some_sort_key_time = true;
    let mut write_progression = 0;

    while let Some(msg) = rb_stream.recv().await {
        let row_set = msg?;
        any_row_set = true;
        min_event_time = Some(
            min_event_time
                .unwrap_or(row_set.rows_time_range.begin)
                .min(row_set.rows_time_range.begin),
        );
        max_event_time = Some(
            max_event_time
                .unwrap_or(row_set.rows_time_range.end)
                .max(row_set.rows_time_range.end),
        );
        match row_set.max_sort_key_time {
            Some(t) => {
                max_sort_key_time = Some(max_sort_key_time.map_or(t, |running| running.max(t)));
            }
            None => {
                all_some_sort_key_time = false;
            }
        }
        {
            // The guard is !Send, so it must not be live across the awaits below.
            let _span = span_scope!(name = "check_non_nullable_columns");
            check_non_nullable_columns(&row_set.rows, file_schema, desc)?;
        }
        // Flushing only between whole batches lets a batch of wide rows grow the row group far
        // past the threshold, so write bounded slices and check after each one.
        let budget = (flush_threshold_bytes / 8).max(1);
        let row_sizes = estimate_row_sizes(&row_set.rows);
        for (offset, len) in slice_ranges(&row_sizes, budget) {
            let slice = row_set.rows.slice(offset, len);
            instrument_named!(arrow_writer.write(&slice), "arrow_writer_write")
                .await
                .with_context(|| "arrow_writer.write")?;
            if arrow_writer.in_progress_size() > flush_threshold_bytes {
                instrument_named!(arrow_writer.flush(), "arrow_writer_flush")
                    .await
                    .with_context(|| "arrow_writer.flush")?;
            }
        }

        // Log progress every 10MB to avoid spamming and prevent idle timeout
        let progression = arrow_writer.bytes_written() / (10 * 1024 * 1024);
        if progression != write_progression {
            write_progression = progression;
            let written = arrow_writer.bytes_written();
            logger
                .write_log_entry(format!("{desc}: written {written} bytes"))
                .await
                .with_context(|| "writing log entry")?;
        }
    }

    let event_time_range = match (min_event_time, max_event_time) {
        (Some(begin), Some(end)) => Some(TimeRange { begin, end }),
        _ => None,
    };
    let max_sort_key_time = if any_row_set && all_some_sort_key_time {
        max_sort_key_time
    } else {
        None
    };
    Ok(RowSetTrackingResult {
        event_time_range,
        max_sort_key_time,
    })
}

/// Disposes of the object-store file of a partition that turned out empty.
///
/// The delete is deferred to the batched `temporary_files` cleanup so the object-store round
/// trip stays off the materialization path. The writer bumps `byte_counter` before handing bytes
/// to the store, so a zero counter means the object can't exist and there is nothing to clean up.
async fn release_empty_file(
    lake: &DataLakeConnection,
    file_path: &str,
    byte_counter: &Arc<AtomicI64>,
) -> Result<()> {
    let bytes_written = byte_counter.load(std::sync::atomic::Ordering::Relaxed);
    if bytes_written == 0 {
        return Ok(());
    }
    if let Err(register_err) = add_file_for_cleanup(&lake.db_pool, file_path, bytes_written).await {
        // No caller receives this file path on error, so nothing else would ever remove it.
        let path = object_store::path::Path::from(file_path);
        if let Err(delete_err) = lake.blob_storage.inner().delete(&path).await {
            warn!("failed to delete unregistered empty file {file_path}: {delete_err}");
        }
        return Err(register_err);
    }
    Ok(())
}

/// Finalizes the partition write, closing the file and creating metadata.
#[expect(clippy::too_many_arguments)]
#[span_fn]
async fn finalize_partition_write(
    event_time_range: Option<TimeRange>,
    max_sort_key_time: Option<DateTime<Utc>>,
    arrow_writer: AsyncArrowWriter<AsyncParquetWriter>,
    file_path: String,
    byte_counter: &Arc<AtomicI64>,
    logger: &Arc<dyn Logger>,
    desc: &str,
    lake: &DataLakeConnection,
) -> Result<PartitionWriteResult> {
    if let Some(event_time_range) = event_time_range {
        // Potentially non-empty partition: close the file and get metadata
        let close_result = instrument_named!(arrow_writer.close(), "arrow_writer_close").await;

        match close_result {
            Ok(parquet_metadata) => {
                let num_rows = parquet_metadata.file_metadata().num_rows();

                // Check if the file actually contains rows
                // Even if we tracked event times, the file might be empty
                if num_rows == 0 {
                    // File contains no rows - treat as empty partition
                    logger
                        .write_log_entry(format!(
                            "created 0-row file, treating as empty partition for {desc}"
                        ))
                        .await
                        .with_context(|| "writing log entry")?;

                    release_empty_file(lake, &file_path, byte_counter).await?;

                    return Ok(PartitionWriteResult {
                        num_rows: 0,
                        file_path: None,
                        file_size: 0,
                        event_time_range: None,
                        max_sort_key_time: None,
                    });
                }

                // Non-empty file: keep it and return the result
                debug!(
                    "wrote nb_rows={} size={} path={file_path}",
                    num_rows,
                    byte_counter.load(std::sync::atomic::Ordering::Relaxed)
                );
                let file_size = byte_counter.load(std::sync::atomic::Ordering::Relaxed);
                Ok(PartitionWriteResult {
                    num_rows,
                    file_path: Some(file_path),
                    file_size,
                    event_time_range: Some(event_time_range),
                    max_sort_key_time,
                })
            }
            Err(e) => {
                // Close failed - try to delete any partial file that may have been written
                warn!(
                    "arrow_writer.close failed, attempting to delete partial file: {}",
                    file_path
                );
                let path = object_store::path::Path::from(file_path.as_str());
                if let Err(delete_err) = lake.blob_storage.inner().delete(&path).await {
                    warn!(
                        "failed to delete partial file {}: {}",
                        file_path, delete_err
                    );
                }
                Err(e).with_context(|| "arrow_writer.close")
            }
        }
    } else {
        // Empty partition: no row set was ever handed to the writer, so there is no file to
        // keep; `release_empty_file` registers cleanup only if bytes were written.
        drop(arrow_writer);

        logger
            .write_log_entry(format!("creating empty partition record for {desc}"))
            .await
            .with_context(|| "writing log entry")?;

        release_empty_file(lake, &file_path, byte_counter).await?;

        Ok(PartitionWriteResult {
            num_rows: 0,
            file_path: None,
            file_size: 0,
            event_time_range: None,
            max_sort_key_time: None,
        })
    }
}

/// Writes a partition to a Parquet file from a stream of `PartitionRowSet`s.
///
/// `sort_order` is recorded on the resulting `Partition` as-is (see
/// `View::get_merged_partition_sort_order` and `MetadataPartitionSpec::sort_order`).
///
/// `retire_match` is forwarded to `retire_partitions` (see `RetireMatch`'s docs): pass
/// `RetireMatch::Containment` unless this call is one of the two `BlockOrder::EventTime` JIT
/// views (`thread_spans_view.rs` / `net_spans_view.rs`) or an `InsertTime` JIT bucket beside a
/// partition that straddles it, which must pass `RetireMatch::Overlap`.
///
/// `same_run_ranges` is forwarded to `retire_partitions` as-is (see its docs and
/// `RetireMatch::Overlap`'s); pass an empty `Vec` unless `retire_match` is `RetireMatch::Overlap`,
/// in which case it must list every insert range the calling `jit_update` run has already written
/// (or found already up to date) earlier in its own loop. Taken by value (not `&[TimeRange]`):
/// this whole call is normally wrapped in `spawn_with_context`, whose `Future` bound requires
/// `'static`, which a slice borrowed from the caller's loop-local accumulator cannot satisfy.
#[expect(clippy::too_many_arguments)]
#[span_fn(view = view_metadata.view_set_name)]
pub async fn write_partition_from_rows(
    lake: Arc<DataLakeConnection>,
    view_metadata: ViewMetadata,
    file_schema: Arc<Schema>,
    insert_range: TimeRange,
    source_data_hash: Vec<u8>,
    sort_order: Option<Vec<String>>,
    retire_match: RetireMatch,
    same_run_ranges: Vec<TimeRange>,
    rb_stream: Receiver<Result<PartitionRowSet, anyhow::Error>>,
    logger: Arc<dyn Logger>,
) -> Result<()> {
    let partition = write_partition_file(
        &lake,
        view_metadata,
        file_schema,
        insert_range,
        source_data_hash,
        sort_order,
        rb_stream,
        logger.clone(),
    )
    .await?;
    let file_size = partition.file_size;
    let warm_file_path = partition.file_path.clone();
    // On failure insert_partition reclaims the now-unreferenced parquet file via delete_if_orphan.
    let mut conn = lake
        .db_pool
        .acquire()
        .await
        .with_context(|| "acquiring a connection to insert the partition")?;
    insert_partition(
        &lake,
        &mut conn,
        &partition,
        retire_match,
        &same_run_ranges,
        logger,
    )
    .await
    .with_context(|| "insert_partition")?;
    drop(conn);

    // The file is now durable in S3 and registered in PostgreSQL: warm the
    // object cache with its key so the follow-up query's first read is a
    // cache hit instead of a cold origin GET. Fire-and-forget: this must
    // never delay or fail the write/materialization path.
    if let Some(file_path) = &warm_file_path {
        lake.warm_object(file_path, file_size);
    }
    Ok(())
}

/// Writes the rows of `rb_stream` to a new parquet file and returns the `Partition` describing
/// it, without registering it in `lakehouse_partitions`. The caller owns the file until it is
/// registered: if it never is, it must delete the file (see `delete_if_orphan`).
#[expect(clippy::too_many_arguments)]
#[span_fn(view = view_metadata.view_set_name)]
pub async fn write_partition_file(
    lake: &DataLakeConnection,
    view_metadata: ViewMetadata,
    file_schema: Arc<Schema>,
    insert_range: TimeRange,
    source_data_hash: Vec<u8>,
    sort_order: Option<Vec<String>>,
    mut rb_stream: Receiver<Result<PartitionRowSet, anyhow::Error>>,
    logger: Arc<dyn Logger>,
) -> Result<Partition> {
    let file_id = uuid::Uuid::new_v4();
    let file_path = format!(
        "views/{}/{}/{}/{}_{file_id}.parquet",
        view_metadata.view_set_name,
        view_metadata.view_instance_id,
        insert_range.begin.format("%Y-%m-%d"),
        insert_range.begin.format("%H-%M-%S")
    );
    let byte_counter = Arc::new(AtomicI64::new(0));
    let object_store_writer = AsyncParquetWriter::new(
        BufWriter::new(
            lake.blob_storage.inner(),
            object_store::path::Path::parse(&file_path).with_context(|| "parsing path")?,
        )
        .with_max_concurrency(2),
        byte_counter.clone(),
    );

    // Configure writer with page-level statistics enabled (default in Arrow 57.0+)
    // This ensures ColumnIndex with proper null_pages field is written for DataFusion 51+ compatibility
    let props = WriterProperties::builder()
        .set_writer_version(WriterVersion::PARQUET_2_0)
        .set_compression(Compression::LZ4_RAW)
        // Explicitly enable page-level statistics for clarity (this is the default in Arrow 57.0+)
        // This generates ColumnIndex structures with proper null_pages field
        .set_statistics_enabled(parquet::file::properties::EnabledStatistics::Page)
        // 8x finer than the 1 Mi default, so a clustered sort key actually pays off in row-group
        // pruning; only affects newly written partitions.
        .set_max_row_group_row_count(Some(128 * 1024))
        .build();
    let mut arrow_writer =
        AsyncArrowWriter::try_new(object_store_writer, file_schema.clone(), Some(props))
            .with_context(|| "allocating async arrow writer")?;

    let desc = format!(
        "[{}, {}] {} {}",
        view_metadata.view_set_name,
        view_metadata.view_instance_id,
        insert_range.begin.to_rfc3339(),
        insert_range.end.to_rfc3339()
    );

    // Write rows and track event time ranges
    let RowSetTrackingResult {
        event_time_range,
        max_sort_key_time,
    } = match write_rows_and_track_times(
        &mut rb_stream,
        &mut arrow_writer,
        &file_schema,
        &logger,
        &desc,
        row_group_flush_bytes(),
    )
    .await
    {
        Ok(result) => result,
        Err(e) => {
            // The writer is dropped without close/abort on this error path, which can
            // leave already-uploaded multipart data orphaned in object storage. Delete
            // any partial file before propagating the error (mirror finalize cleanup).
            drop(arrow_writer);
            warn!(
                "write_rows_and_track_times failed, attempting to delete partial file: {}",
                file_path
            );
            let path = object_store::path::Path::from(file_path.as_str());
            if let Err(delete_err) = lake.blob_storage.inner().delete(&path).await {
                warn!(
                    "failed to delete partial file {}: {}",
                    file_path, delete_err
                );
            }
            return Err(e).with_context(|| "write_rows_and_track_times");
        }
    };

    // Finalize the write (close file or create empty metadata)
    let result = finalize_partition_write(
        event_time_range,
        max_sort_key_time,
        arrow_writer,
        file_path,
        &byte_counter,
        &logger,
        &desc,
        lake,
    )
    .await?;

    info!(
        "wrote partition file view={}/{} time_range=[{}, {}] file_path={:?}",
        view_metadata.view_set_name,
        view_metadata.view_instance_id,
        insert_range.begin,
        insert_range.end,
        result.file_path
    );
    Ok(Partition {
        view_metadata,
        insert_time_range: insert_range,
        event_time_range: result.event_time_range,
        updated: sqlx::types::chrono::Utc::now(),
        file_path: result.file_path,
        file_size: result.file_size,
        source_data_hash,
        num_rows: result.num_rows,
        sort_order,
        max_sort_key_time: result.max_sort_key_time,
    })
}
