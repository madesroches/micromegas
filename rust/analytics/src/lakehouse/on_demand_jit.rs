//! Query-driven materialization of on-demand SQL views (DDL views with no `update_group`).
//!
//! A query over `query_range` fills and refreshes the partitions covering that range, so nothing
//! is materialized for ranges nobody reads. The range is cut along the bucket ladder (see
//! `partition_ladder`), each bucket's freshness is probed with the view's own authored
//! `count_src_query`, and the stale ones are rewritten with its `extract_query`.
//!
//! No partition is built from more source data than the view's byte cap (`max_jit_src_data`),
//! except at the finest rung: a stale unit whose source bytes exceed the cap is rewritten as finer
//! ladder buckets, committed together with the retire of the unit's rows, and promotion never
//! merges rows into a partition that would exceed the cap in bytes or in source bytes.
//!
//! A bucket grows into a [`Unit`] that contains every partition row it intersects (an earlier
//! query at a coarser rung, a promotion, or rows left by the daemon before a view was converted),
//! so a write's containment retire always replaces everything it overlaps and the verdict of a
//! unit never depends on another unit.

use super::{
    jit_partitions::{
        BucketSizing, JitPartitionConfig, PartitionFreshnessRow, RangeConvention,
        fetch_freshness_candidates,
    },
    jit_promotion::{PromotionTarget, is_promotable, promote_closed_buckets},
    lakehouse_context::LakehouseContext,
    partition::Partition,
    partition_cache::PartitionCache,
    partition_ladder::{
        BytesFn, LADDER, PlannedBucket, align_outward, finer_rung, plan_by_source_bytes,
        plan_dense_buckets, select_rung,
    },
    partition_source_data::hash_to_object_count,
    view::{PartitionSpec, View, ViewMetadata},
    write_partition::{
        LockPurpose, PartitionOverlapConflict, RetireMatch, acquire_refresh_lock, delete_orphans,
        delete_orphans_pooled, insert_partition, insert_partitions_replacing,
        log_and_warm_committed, partition_lock_key,
    },
};
use crate::{response_writer::ResponseWriter, time::TimeRange};
use anyhow::{Context, Result};
use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use futures::{FutureExt, StreamExt, TryStreamExt, stream};
use micromegas_tracing::prelude::*;
use sqlx::PgConnection;
use std::sync::Arc;

/// A unit written less than this long ago counts as fresh, whatever its source count says. Other
/// processes' global `blocks` partitions land about every second, so without it the count of the
/// open-edge unit moves even when this process added nothing, and every waiter would re-extract.
const FRESHNESS_WINDOW: TimeDelta = TimeDelta::seconds(1);

/// How many units' probes run at once. Writes stay sequential: each holds a connection and a
/// refresh lock.
const PROBE_CONCURRENCY: usize = 8;

/// A planned bucket, grown until it contains every partition row it intersects, and coalesced
/// with the units it came to overlap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub range: TimeRange,
    /// Indices into the rows the unit was planned from. All of them lie fully inside `range`.
    pub rows: Vec<usize>,
    /// Every bucket the unit absorbed was closed.
    pub closed: bool,
    /// `Some(rung)` when the unit is exactly one planned bucket, not grown.
    pub planned_rung: Option<TimeDelta>,
}

/// Whether a unit's rows already hold what its probe counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitVerdict {
    Covered,
    /// The unit's summed row counts exceed its probe, yet every row still matches its own count:
    /// a non-additive count (e.g. a count of source partitions) over unchanged sources.
    CoveredPerRow,
    Stale,
}

impl UnitVerdict {
    pub fn is_covered(self) -> bool {
        matches!(self, Self::Covered | Self::CoveredPerRow)
    }
}

struct GrownBucket {
    range: TimeRange,
    original: TimeRange,
    rung: TimeDelta,
    closed: bool,
    nb_buckets: usize,
}

/// Grows each planned bucket until it contains every row that intersects it, then coalesces the
/// units that came to overlap. `planned` is ascending and non-overlapping. Rows are half-open
/// against the unit (`Aligned`): SQL partitions touch at bucket edges, and a neighbor that merely
/// touches is not absorbed.
pub fn plan_units(planned: &[PlannedBucket], rows: &[PartitionFreshnessRow]) -> Vec<Unit> {
    let convention = RangeConvention::Aligned;
    let mut grown: Vec<GrownBucket> = planned
        .iter()
        .map(|bucket| {
            let mut range = bucket.range;
            loop {
                let mut next = range;
                for row in rows.iter().filter(|r| convention.row_intersects(r, range)) {
                    next.begin = next.begin.min(row.begin_insert_time);
                    next.end = next.end.max(row.end_insert_time);
                }
                if next == range {
                    break;
                }
                range = next;
            }
            GrownBucket {
                range,
                original: bucket.range,
                rung: bucket.rung,
                closed: bucket.closed,
                nb_buckets: 1,
            }
        })
        .collect();
    grown.sort_by_key(|g| g.range.begin);
    let mut merged: Vec<GrownBucket> = vec![];
    for g in grown {
        match merged.last_mut() {
            Some(last) if g.range.begin < last.range.end => {
                last.range.end = last.range.end.max(g.range.end);
                last.closed &= g.closed;
                last.nb_buckets += g.nb_buckets;
            }
            _ => merged.push(g),
        }
    }
    merged
        .into_iter()
        .map(|g| Unit {
            rows: rows
                .iter()
                .enumerate()
                .filter(|(_, r)| convention.row_intersects(r, g.range))
                .map(|(i, _)| i)
                .collect(),
            planned_rung: (g.nb_buckets == 1 && g.range == g.original).then_some(g.rung),
            closed: g.closed,
            range: g.range,
        })
        .collect()
}

/// Whether `rows` (sorted here by begin) cover `range` without a gap: the first begins at
/// `range.begin`, each begins where the previous one ends, and the last ends at `range.end`.
fn tiles(range: TimeRange, rows: &[&PartitionFreshnessRow]) -> bool {
    let mut sorted: Vec<&&PartitionFreshnessRow> = rows.iter().collect();
    sorted.sort_by_key(|r| r.begin_insert_time);
    let (Some(first), Some(last)) = (sorted.first(), sorted.last()) else {
        return false;
    };
    first.begin_insert_time == range.begin
        && last.end_insert_time == range.end
        && sorted
            .windows(2)
            .all(|pair| pair[0].end_insert_time == pair[1].begin_insert_time)
}

/// `Covered` when the unit has rows, every row was written with the view's current schema, and
/// either the rows' summed `source_data_hash` equals the count the probe returned (the
/// maintenance daemon's freshness rule, equality, summed), or the rows tile `unit.range` and were
/// all written at or after `fresh_after`. Tiling keeps a few finer partitions written by a
/// concurrent shorter query from passing for a fresh unit.
pub fn judge_unit(
    unit: &Unit,
    rows: &[PartitionFreshnessRow],
    file_schema_hash: &[u8],
    probed_count: i64,
    fresh_after: DateTime<Utc>,
) -> UnitVerdict {
    if unit.rows.is_empty() {
        return UnitVerdict::Stale;
    }
    let mut sum: i64 = 0;
    for &index in &unit.rows {
        let row = &rows[index];
        if row.file_schema_hash != file_schema_hash {
            return UnitVerdict::Stale;
        }
        match hash_to_object_count(&row.source_data_hash) {
            Ok(count) => sum += count,
            Err(_) => return UnitVerdict::Stale,
        }
    }
    if sum == probed_count {
        return UnitVerdict::Covered;
    }
    let unit_rows: Vec<&PartitionFreshnessRow> = unit.rows.iter().map(|&i| &rows[i]).collect();
    if unit_rows.iter().all(|r| r.updated >= fresh_after) && tiles(unit.range, &unit_rows) {
        UnitVerdict::Covered
    } else {
        UnitVerdict::Stale
    }
}

/// Whether a `Stale` verdict is worth a per-row check: the unit has at least two rows, all under
/// the current file schema, they tile `unit.range`, and their summed recorded count exceeds
/// `probed_count`. Only then can the excess come from a non-additive count over unchanged
/// sources rather than from added data (which gives a sum below the probe).
pub fn needs_per_row_check(
    unit: &Unit,
    rows: &[PartitionFreshnessRow],
    file_schema_hash: &[u8],
    probed_count: i64,
) -> bool {
    if unit.rows.len() < 2 {
        return false;
    }
    let unit_rows: Vec<&PartitionFreshnessRow> = unit.rows.iter().map(|&i| &rows[i]).collect();
    if unit_rows
        .iter()
        .any(|r| r.file_schema_hash != file_schema_hash)
        || !tiles(unit.range, &unit_rows)
    {
        return false;
    }
    let mut sum: i64 = 0;
    for row in &unit_rows {
        match hash_to_object_count(&row.source_data_hash) {
            Ok(count) => sum = sum.saturating_add(count),
            Err(_) => return false,
        }
    }
    sum > probed_count
}

/// Whether another writer rewrote the whole unit after `seen` (the unit's rows at probe time)
/// was read: the unit's rows tile `unit.range`, all have the current schema, and none is in
/// `seen`, compared by `(begin_insert_time, end_insert_time, updated)`. A rewrite retires every
/// row inside the unit, so a row that is not in `seen` means a writer replaced them all.
pub fn rewritten_since(
    unit: &Unit,
    rows: &[PartitionFreshnessRow],
    seen: &[PartitionFreshnessRow],
    file_schema_hash: &[u8],
) -> bool {
    let unit_rows: Vec<&PartitionFreshnessRow> = unit.rows.iter().map(|&i| &rows[i]).collect();
    tiles(unit.range, &unit_rows)
        && unit_rows.iter().all(|row| {
            row.file_schema_hash == file_schema_hash
                && !seen.iter().any(|s| {
                    (s.begin_insert_time, s.end_insert_time, s.updated)
                        == (row.begin_insert_time, row.end_insert_time, row.updated)
                })
        })
}

/// What a refresher does with a unit once it holds the unit's refresh lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockedDecision {
    /// The re-settled unit is not exactly the locked range: a concurrent writer wrote a
    /// differently-ranged, overlapping partition, so the lock key no longer matches.
    Grown,
    /// A concurrent writer already did the work.
    Covered,
    /// Extract and write the unit.
    Write,
}

/// Decides under the lock, from the rows re-read after acquiring it (`grown_units`, `new_rows`).
/// `seen_rows` are the unit's rows when the refresher probed it, `probed_count` its probe's count.
pub fn decide_locked(
    unit: &Unit,
    grown_units: &[Unit],
    new_rows: &[PartitionFreshnessRow],
    seen_rows: &[PartitionFreshnessRow],
    file_schema_hash: &[u8],
    probed_count: i64,
    fresh_after: DateTime<Utc>,
) -> LockedDecision {
    let [grown] = grown_units else {
        return LockedDecision::Grown;
    };
    if grown.range != unit.range {
        return LockedDecision::Grown;
    }
    if rewritten_since(grown, new_rows, seen_rows, file_schema_hash)
        || judge_unit(grown, new_rows, file_schema_hash, probed_count, fresh_after)
            == UnitVerdict::Covered
    {
        LockedDecision::Covered
    } else {
        LockedDecision::Write
    }
}

/// Whether `partition` belongs to one of `sources`: same view set, instance and file schema.
fn is_source_partition(partition: &Partition, sources: &[ViewMetadata]) -> bool {
    sources.iter().any(|s| {
        partition.view_metadata.view_set_name == s.view_set_name
            && partition.view_metadata.view_instance_id == s.view_instance_id
            && partition.view_metadata.file_schema_hash == s.file_schema_hash
    })
}

/// Bytes of source data an extract over `range` reads: the `file_size` of the `sources`'
/// partitions, each prorated by the share of its insert range that lies in `range`. A zero-width
/// partition counts whole when its insert time is in `[begin, end)`. Prorating assumes data is
/// spread evenly in insert time, which is good enough for a cap: extracts filter their sources by
/// insert time. Partitions of other views, or of a source under another file schema, count for
/// nothing.
pub fn source_bytes(partitions: &[Partition], sources: &[ViewMetadata], range: TimeRange) -> i64 {
    let mut total: i64 = 0;
    for partition in partitions {
        if !is_source_partition(partition, sources) {
            continue;
        }
        let (begin, end) = (partition.begin_insert_time(), partition.end_insert_time());
        if begin == end {
            if range.begin <= begin && begin < range.end {
                total = total.saturating_add(partition.file_size);
            }
            continue;
        }
        let overlap = end.min(range.end) - begin.max(range.begin);
        if overlap <= TimeDelta::zero() {
            continue;
        }
        let width = (end - begin).num_microseconds().unwrap_or(i64::MAX).max(1);
        let shared = overlap.num_microseconds().unwrap_or(i64::MAX);
        let prorated = i128::from(partition.file_size) * i128::from(shared) / i128::from(width);
        total = total.saturating_add(i64::try_from(prorated).unwrap_or(i64::MAX));
    }
    total
}

/// Restricts a source snapshot to the partitions of `sources`, so repeated `source_bytes` calls
/// don't scan every view's partitions.
fn source_partitions(cache: &PartitionCache, sources: &[ViewMetadata]) -> Vec<Partition> {
    cache
        .partitions
        .iter()
        .filter(|p| is_source_partition(p, sources))
        .cloned()
        .collect()
}

/// What to do with a unit judged stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaleUnitPlan {
    /// Write the unit as one partition.
    WriteWhole,
    /// Replace every row of `range` (the unit's) with partitions over `leaves`.
    Replace {
        range: TimeRange,
        leaves: Vec<PlannedBucket>,
    },
}

/// A unit within the byte cap is written whole. Otherwise it is rebuilt as the leaves
/// `plan_by_source_bytes` picks, which replace the unit's rows in one commit, however coarse those
/// rows were. A unit that is itself one finest-rung bucket has nothing to split, so it is written
/// whole whatever its size.
pub fn plan_stale_unit(unit: &Unit, bytes: BytesFn<'_>, cap: i64) -> StaleUnitPlan {
    if bytes(unit.range) <= cap {
        return StaleUnitPlan::WriteWhole;
    }
    let leaves: Vec<PlannedBucket> = plan_by_source_bytes(unit.range, bytes, cap)
        .into_iter()
        .map(|leaf| PlannedBucket {
            closed: unit.closed,
            ..leaf
        })
        .collect();
    match leaves.as_slice() {
        [only] if only.range == unit.range => StaleUnitPlan::WriteWhole,
        _ => StaleUnitPlan::Replace {
            range: unit.range,
            leaves,
        },
    }
}

/// Picks what to merge within one covered, closed bucket: the whole of `range` when `rows` merge
/// within the byte cap and a rebuild of `range` would read at most `cap` source bytes. Otherwise,
/// when the rows would merge but a cap is exceeded, each child bucket of the next finer rung gets
/// the same treatment over the rows lying inside it. A child that a row straddles is skipped,
/// since the row cannot be split. With fewer than two rows there is nothing to merge.
pub fn split_promotion(
    range: TimeRange,
    rung: TimeDelta,
    rows: &[&PartitionFreshnessRow],
    bytes: BytesFn<'_>,
    cap: i64,
) -> Vec<PromotionTarget> {
    if rows.len() < 2 || !is_promotable(rows, i64::MAX, i64::MAX) {
        return vec![];
    }
    if is_promotable(rows, i64::MAX, cap) && bytes(range) <= cap {
        return vec![PromotionTarget {
            bucket: range,
            inputs: rows.iter().map(|r| (*r).clone()).collect(),
            source_count: None,
        }];
    }
    let Some(finer) = finer_rung(rung) else {
        return vec![];
    };
    let convention = RangeConvention::Aligned;
    let mut targets = vec![];
    let mut begin = range.begin;
    while begin < range.end {
        let child = TimeRange::new(begin, begin + finer);
        begin += finer;
        if rows
            .iter()
            .any(|r| convention.row_intersects(r, child) && !convention.row_inside(r, child))
        {
            continue;
        }
        let inside: Vec<&PartitionFreshnessRow> = rows
            .iter()
            .filter(|r| convention.row_inside(r, child))
            .copied()
            .collect();
        targets.extend(split_promotion(child, finer, &inside, bytes, cap));
    }
    targets
}

/// For each target, the range to count when its merge must record the bucket's own count: the
/// hull of its inputs (what `promote_one` merges), when the target lies inside a `CoveredPerRow`
/// unit. A `Covered` unit has `None`: its rows' counts add up to any subset's.
pub fn promotion_count_ranges(
    units: &[Unit],
    verdicts: &[UnitVerdict],
    targets: &[PromotionTarget],
) -> Vec<Option<TimeRange>> {
    targets
        .iter()
        .map(|target| {
            let unit = units
                .iter()
                .zip(verdicts)
                .find(|(unit, _)| contains(unit.range, target.bucket));
            let (_, UnitVerdict::CoveredPerRow) = unit? else {
                return None;
            };
            target
                .inputs
                .iter()
                .map(|r| TimeRange::new(r.begin_insert_time, r.end_insert_time))
                .reduce(hull)
        })
        .collect()
}

/// Picks the units to promote: covered, closed, exactly one planned bucket at the query's `rung`
/// (not grown). `split_promotion` then decides what to merge within each, under the byte cap.
/// Pure, like `promotion_candidates`.
pub fn promotion_targets(
    units: &[Unit],
    rows: &[PartitionFreshnessRow],
    verdicts: &[UnitVerdict],
    rung: TimeDelta,
    bytes: BytesFn<'_>,
    cap: i64,
) -> Vec<PromotionTarget> {
    let mut targets = vec![];
    for (unit, verdict) in units.iter().zip(verdicts) {
        if !verdict.is_covered() || !unit.closed || unit.planned_rung != Some(rung) {
            continue;
        }
        let inputs: Vec<&PartitionFreshnessRow> = unit.rows.iter().map(|&i| &rows[i]).collect();
        targets.extend(split_promotion(unit.range, rung, &inputs, bytes, cap));
    }
    targets
}

fn hull(a: TimeRange, b: TimeRange) -> TimeRange {
    TimeRange::new(a.begin.min(b.begin), a.end.max(b.end))
}

fn contains(outer: TimeRange, inner: TimeRange) -> bool {
    outer.begin <= inner.begin && outer.end >= inner.end
}

/// Fetches the rows over `start`, plans the units and, as long as a unit grew past the fetched
/// range, fetches again over the grown range. Rows written under a previous schema can overlap
/// rows written under the current one, because the no-overlap constraint is per schema hash, so
/// growth can chain.
async fn settle_units(
    conn: &mut PgConnection,
    view_meta: &ViewMetadata,
    planned: &[PlannedBucket],
    start: TimeRange,
) -> Result<(Vec<Unit>, Vec<PartitionFreshnessRow>)> {
    let mut fetch_range = start;
    loop {
        let rows = fetch_freshness_candidates(&mut *conn, view_meta, fetch_range).await?;
        let units = plan_units(planned, &rows);
        let units_hull = units.iter().map(|u| u.range).reduce(hull);
        match units_hull {
            Some(h) if !contains(fetch_range, h) => fetch_range = hull(fetch_range, h),
            _ => return Ok((units, rows)),
        }
    }
}

/// Which views' partitions an on-demand view's probe and extract sessions can see.
#[derive(Debug, Clone)]
pub enum SnapshotScope {
    /// Every view's partitions (the extract is an arbitrary SQL query over the lakehouse).
    AllViews,
    /// Only the listed views' partitions, for an extract known to read nothing else.
    Views(Vec<ViewMetadata>),
}

/// Brings the on-demand sources up to date over `range`, then snapshots the partitions of `scope`
/// over it. The extract and count sessions read the snapshot and cannot refresh upstream
/// themselves.
async fn snapshot_sources(
    lakehouse: &Arc<LakehouseContext>,
    on_demand_sources: &[Arc<dyn View>],
    scope: &SnapshotScope,
    range: TimeRange,
) -> Result<Arc<PartitionCache>> {
    for source in on_demand_sources {
        source
            .jit_update(lakehouse.clone(), Some(range))
            .await
            .with_context(|| {
                format!("refreshing on-demand source {}", source.get_view_set_name())
            })?;
    }
    let pool = &lakehouse.lake().db_pool;
    match scope {
        SnapshotScope::AllViews => Ok(Arc::new(
            PartitionCache::fetch_overlapping_insert_range(pool, range).await?,
        )),
        SnapshotScope::Views(views) => {
            let mut partitions = vec![];
            for view in views {
                let cache = PartitionCache::fetch_overlapping_insert_range_for_view(
                    pool,
                    view.view_set_name.clone(),
                    view.view_instance_id.clone(),
                    range,
                )
                .await?;
                partitions.extend(cache.partitions);
            }
            let mut cache = PartitionCache::empty(range);
            cache.partitions = partitions;
            Ok(Arc::new(cache))
        }
    }
}

pub(crate) fn is_overlap_conflict(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|e| e.downcast_ref::<PartitionOverlapConflict>().is_some())
}

fn record_outcome(outcome: &'static str) {
    imetric!("on_demand_jit", "count", outcome = outcome, 1_u64);
}

/// Probes `unit` with the view's authored count query and judges it. The returned spec can write
/// exactly `unit.range`.
async fn probe_unit(
    lakehouse: &Arc<LakehouseContext>,
    view: &Arc<dyn View>,
    view_meta: &ViewMetadata,
    cache: &Arc<PartitionCache>,
    unit: &Unit,
    rows: &[PartitionFreshnessRow],
) -> Result<(Arc<dyn super::view::PartitionSpec>, UnitVerdict)> {
    let fresh_after = Utc::now() - FRESHNESS_WINDOW;
    let spec = view
        .make_batch_partition_spec(lakehouse.clone(), cache.clone(), unit.range)
        .await
        .with_context(|| "make_batch_partition_spec")?;
    let probed = hash_to_object_count(&spec.get_source_data_hash())?;
    let verdict = judge_unit(unit, rows, &view_meta.file_schema_hash, probed, fresh_after);
    if verdict == UnitVerdict::Stale
        && needs_per_row_check(unit, rows, &view_meta.file_schema_hash, probed)
    {
        for &index in &unit.rows {
            let row = &rows[index];
            let row_spec = view
                .make_batch_partition_spec(
                    lakehouse.clone(),
                    cache.clone(),
                    TimeRange::new(row.begin_insert_time, row.end_insert_time),
                )
                .await
                .with_context(|| "make_batch_partition_spec for a row")?;
            if hash_to_object_count(&row_spec.get_source_data_hash())?
                != hash_to_object_count(&row.source_data_hash)?
            {
                return Ok((spec, UnitVerdict::Stale));
            }
        }
        return Ok((spec, UnitVerdict::CoveredPerRow));
    }
    Ok((spec, verdict))
}

/// `probe_unit`, keeping the spec only when the unit is stale and will be written.
async fn probe_for_write(
    lakehouse: &Arc<LakehouseContext>,
    view: &Arc<dyn View>,
    view_meta: &ViewMetadata,
    cache: &Arc<PartitionCache>,
    unit: &Unit,
    rows: &[PartitionFreshnessRow],
) -> Result<(Option<Arc<dyn PartitionSpec>>, UnitVerdict)> {
    let (spec, verdict) = probe_unit(lakehouse, view, view_meta, cache, unit, rows).await?;
    Ok(((verdict == UnitVerdict::Stale).then_some(spec), verdict))
}

/// Writes the files of a stale unit as `plan` says, one at a time and unregistered, so the caller
/// can insert them together and readers see either the old rows or the whole replacement. A leaf
/// over the cap (only possible at the finest rung) is logged and counted as `over_cap`. `conn` only
/// serves the cleanup of earlier leaves' files when a later leaf fails. Returns the written
/// partitions.
#[allow(clippy::too_many_arguments)]
async fn write_stale_unit(
    conn: &mut PgConnection,
    lakehouse: &Arc<LakehouseContext>,
    view: &Arc<dyn View>,
    cache: &Arc<PartitionCache>,
    unit: &Unit,
    whole: &Arc<dyn PartitionSpec>,
    plan: &StaleUnitPlan,
    bytes: BytesFn<'_>,
    cap: i64,
) -> Result<Vec<Partition>> {
    let lake = lakehouse.lake();
    let logger: Arc<dyn crate::response_writer::Logger> = Arc::new(ResponseWriter::new(None));
    let flush_threshold_bytes = lakehouse.row_group_flush_bytes().await?;
    let over_cap = |range: TimeRange| {
        let nb_bytes = bytes(range);
        if nb_bytes > cap {
            warn!(
                "on-demand partition [{}, {}) reads {nb_bytes} source bytes, over the cap of {cap}, \
                 and cannot be split further",
                range.begin.to_rfc3339(),
                range.end.to_rfc3339()
            );
            record_outcome("over_cap");
        }
    };
    match plan {
        StaleUnitPlan::WriteWhole => {
            let partition = whole
                .write_file(lake.clone(), logger, flush_threshold_bytes)
                .await?;
            over_cap(unit.range);
            Ok(vec![partition])
        }
        StaleUnitPlan::Replace { leaves, .. } => {
            let mut written: Vec<Partition> = Vec::with_capacity(leaves.len());
            for leaf in leaves {
                let result = async {
                    let spec = view
                        .make_batch_partition_spec(lakehouse.clone(), cache.clone(), leaf.range)
                        .await
                        .with_context(|| "make_batch_partition_spec")?;
                    spec.write_file(lake.clone(), logger.clone(), flush_threshold_bytes)
                        .await
                }
                .await;
                match result {
                    Ok(partition) => written.push(partition),
                    Err(e) => {
                        // Unregistered files are in no `temporary_files` row, nothing else will
                        // reclaim them.
                        delete_orphans(&mut *conn, &lake.blob_storage, &written).await;
                        return Err(e).with_context(|| {
                            format!(
                                "writing on-demand leaf [{}, {})",
                                leaf.range.begin.to_rfc3339(),
                                leaf.range.end.to_rfc3339()
                            )
                        });
                    }
                }
            }
            for leaf in leaves {
                over_cap(leaf.range);
            }
            Ok(written)
        }
    }
}

/// How a locked write attempt ended.
enum LockedOutcome {
    Written,
    /// A concurrent writer finished the unit while this refresher waited for the lock.
    ConcurrentlyCovered,
    /// The unit now overlaps a differently-ranged partition: it needs `resolve_conflict`.
    Grown,
    /// The insert lost an overlap race: it needs `resolve_conflict`.
    Conflict,
}

fn pseudo_bucket(unit: &Unit, rung: TimeDelta) -> PlannedBucket {
    PlannedBucket {
        range: unit.range,
        rung: unit.planned_rung.unwrap_or(rung),
        closed: unit.closed,
        nb_blocks: 0,
        nb_objects: 0,
    }
}

/// Takes the unit's refresh lock before the extract, so one of several concurrent refreshers
/// extracts the unit and the others skip it once it commits. Under the lock it re-reads the
/// unit's rows and writes only when no concurrent writer already covered the unit. The re-read,
/// the insert and the commit all run on the lock's connection, in a task that outlives a cancelled
/// query.
#[allow(clippy::too_many_arguments)]
async fn write_unit_locked(
    lakehouse: &Arc<LakehouseContext>,
    view: &Arc<dyn View>,
    view_meta: &ViewMetadata,
    cache: &Arc<PartitionCache>,
    unit: &Unit,
    rung: TimeDelta,
    seen_rows: &[PartitionFreshnessRow],
    whole: &Arc<dyn PartitionSpec>,
    plan: &StaleUnitPlan,
    bytes: BytesFn<'_>,
    cap: i64,
) -> Result<LockedOutcome> {
    let lake = lakehouse.lake();
    let key = partition_lock_key(
        LockPurpose::Refresh,
        &view_meta.view_set_name,
        &view_meta.view_instance_id,
        unit.range.begin,
        unit.range.end,
    );
    let mut lock = acquire_refresh_lock(&lake.db_pool, key).await?;
    let (grown_units, new_rows) = settle_units(
        lock.conn(),
        view_meta,
        &[pseudo_bucket(unit, rung)],
        unit.range,
    )
    .await?;
    let decision = decide_locked(
        unit,
        &grown_units,
        &new_rows,
        seen_rows,
        &view_meta.file_schema_hash,
        hash_to_object_count(&whole.get_source_data_hash())?,
        Utc::now() - FRESHNESS_WINDOW,
    );
    match decision {
        LockedDecision::Grown => {
            lock.release().await;
            return Ok(LockedOutcome::Grown);
        }
        LockedDecision::Covered => {
            lock.release().await;
            info!(
                "on-demand unit [{}, {}) was written by a concurrent refresher: skipping",
                unit.range.begin.to_rfc3339(),
                unit.range.end.to_rfc3339()
            );
            record_outcome("concurrent_covered");
            return Ok(LockedOutcome::ConcurrentlyCovered);
        }
        LockedDecision::Write => {}
    }
    let written = write_stale_unit(
        lock.conn(),
        lakehouse,
        view,
        cache,
        unit,
        whole,
        plan,
        bytes,
        cap,
    )
    .await?;
    // The files exist now: the insert and commit run in a task that owns the lock, so a cancelled
    // query cannot roll the transaction back and leave them unreferenced.
    let task_lake = lake.clone();
    let task_meta = view_meta.clone();
    let task_plan = plan.clone();
    let task_written = written.clone();
    let registered = spawn_with_context(async move {
        let lake = &task_lake;
        let logger: Arc<dyn crate::response_writer::Logger> = Arc::new(ResponseWriter::new(None));
        let inserted = match &task_plan {
            StaleUnitPlan::WriteWhole => {
                insert_partition(
                    lake,
                    lock.conn(),
                    &task_written[0],
                    RetireMatch::Containment,
                    &[],
                    logger,
                )
                .await
            }
            StaleUnitPlan::Replace { range, .. } => {
                insert_partitions_replacing(
                    lake,
                    lock.conn(),
                    &task_meta,
                    *range,
                    &task_written,
                    logger,
                )
                .await
            }
        };
        if let Err(e) = inserted {
            if is_overlap_conflict(&e) {
                lock.release().await;
                return Ok(false);
            }
            return Err(e);
        }
        if let Err(e) = lock.commit().await {
            // The commit may still have been applied server-side: delete only files no row
            // references.
            delete_orphans_pooled(lake, &task_written).await;
            return Err(e);
        }
        log_and_warm_committed(lake, &task_written);
        record_outcome("written");
        Ok(true)
    })
    .await
    .map_err(|e| anyhow::anyhow!("on-demand insert task failed: {e}"))??;
    if !registered {
        return Ok(LockedOutcome::Conflict);
    }
    Ok(LockedOutcome::Written)
}

/// The unit's rows as probed, for `write_unit_locked` to tell a concurrent rewrite from them.
fn unit_rows(unit: &Unit, rows: &[PartitionFreshnessRow]) -> Vec<PartitionFreshnessRow> {
    unit.rows.iter().map(|&i| rows[i].clone()).collect()
}

/// A concurrent reader wrote an overlapping unit first. Looks at the rows again, recomputes the
/// unit (it may have grown), and either drops the write because the concurrent one already
/// covers it or writes once more under the grown unit's lock, through the same byte-cap rule as
/// the first attempt. A second conflict is an error.
#[allow(clippy::too_many_arguments)]
async fn resolve_conflict(
    lakehouse: &Arc<LakehouseContext>,
    view: &Arc<dyn View>,
    on_demand_sources: &[Arc<dyn View>],
    extract_sources: &[ViewMetadata],
    scope: &SnapshotScope,
    max_jit_src_bytes: i64,
    view_meta: &ViewMetadata,
    unit: &Unit,
    rung: TimeDelta,
    snapshot_range: &mut TimeRange,
    cache: &mut Arc<PartitionCache>,
) -> Result<()> {
    let pool = &lakehouse.lake().db_pool;
    let (units, rows) = settle_units(
        &mut *pool.acquire().await?,
        view_meta,
        &[pseudo_bucket(unit, rung)],
        unit.range,
    )
    .await?;
    let [grown] = units.as_slice() else {
        anyhow::bail!(
            "recomputing a conflicted unit yielded {} units",
            units.len()
        );
    };
    if !contains(*snapshot_range, grown.range) {
        *snapshot_range = hull(*snapshot_range, grown.range);
        *cache = snapshot_sources(lakehouse, on_demand_sources, scope, *snapshot_range).await?;
    }
    let (spec, verdict) = probe_unit(lakehouse, view, view_meta, cache, grown, &rows).await?;
    match verdict {
        UnitVerdict::Covered | UnitVerdict::CoveredPerRow => {
            info!(
                "on-demand unit [{}, {}) is now covered by a concurrent writer: dropping write",
                unit.range.begin.to_rfc3339(),
                unit.range.end.to_rfc3339()
            );
            record_outcome("conflict_dropped");
        }
        UnitVerdict::Stale => {
            let partitions = source_partitions(cache, extract_sources);
            let bytes = |range: TimeRange| source_bytes(&partitions, extract_sources, range);
            let plan = plan_stale_unit(grown, &bytes, max_jit_src_bytes);
            let outcome = write_unit_locked(
                lakehouse,
                view,
                view_meta,
                cache,
                grown,
                rung,
                &unit_rows(grown, &rows),
                &spec,
                &plan,
                &bytes,
                max_jit_src_bytes,
            )
            .await
            .with_context(|| "writing the on-demand unit after a conflict")?;
            if matches!(outcome, LockedOutcome::Grown | LockedOutcome::Conflict) {
                anyhow::bail!(
                    "on-demand unit [{}, {}) conflicted again after being recomputed",
                    grown.range.begin.to_rfc3339(),
                    grown.range.end.to_rfc3339()
                );
            }
        }
    }
    Ok(())
}

fn default_grace() -> TimeDelta {
    match JitPartitionConfig::default().bucket_sizing {
        BucketSizing::RangeDriven { grace } => grace,
        BucketSizing::Fixed(_) => TimeDelta::zero(),
    }
}

/// Brings an on-demand view up to date for `query_range`: sizes buckets from the range, probes
/// each one, rewrites the stale ones, then promotes closed history to the range's rung.
///
/// `on_demand_sources` are refreshed over the range the units cover before source partitions are
/// snapshotted. `extract_sources` are the views the extract query scans, whose snapshotted
/// partitions measure the source bytes of a range against `max_jit_src_bytes`. `scope` bounds the
/// partitions snapshotted for the probe and extract sessions. `view` is owned because promotion
/// hands it to `create_merged_partition`.
#[span_fn]
pub async fn update_on_demand_view(
    lakehouse: Arc<LakehouseContext>,
    view: Arc<dyn View>,
    on_demand_sources: &[Arc<dyn View>],
    extract_sources: &[ViewMetadata],
    scope: &SnapshotScope,
    max_jit_src_bytes: i64,
    query_range: TimeRange,
) -> Result<()> {
    let now = Utc::now();
    let rung = select_rung(query_range);
    let aligned = align_outward(query_range, rung)?;
    // Without the clamp the open edge would materialize empty buckets up to the end of the rung.
    let end_of_minute = now.duration_trunc(LADDER[0])? + LADDER[0];
    let insert_range = TimeRange::new(aligned.begin, aligned.end.min(end_of_minute));
    let planned = plan_dense_buckets(insert_range, rung, LADDER[0], now, default_grace());
    let (Some(first), Some(last)) = (planned.first(), planned.last()) else {
        return Ok(());
    };
    let view_meta = view.get_meta();
    let (units, rows) = settle_units(
        &mut *lakehouse.lake().db_pool.acquire().await?,
        &view_meta,
        &planned,
        TimeRange::new(first.range.begin, last.range.end),
    )
    .await?;

    let mut snapshot_range = units
        .iter()
        .map(|u| u.range)
        .reduce(hull)
        .with_context(|| "planned buckets without units")?;
    let mut cache = snapshot_sources(&lakehouse, on_demand_sources, scope, snapshot_range).await?;
    let mut src_partitions = source_partitions(&cache, extract_sources);

    // Kept for the promotion counts: `cache` may be replaced by a wider snapshot after a conflict,
    // which the verdicts were not judged against.
    let probe_cache = cache.clone();
    // Boxed so the stream's closure does not have to be higher-ranked over the unit borrow, which
    // the compiler cannot prove `Send` through `async_trait`.
    let probe_futures: Vec<_> = units
        .iter()
        .map(|unit| {
            probe_for_write(&lakehouse, &view, &view_meta, &probe_cache, unit, &rows).boxed()
        })
        .collect();
    let probes: Vec<(Option<Arc<dyn PartitionSpec>>, UnitVerdict)> = stream::iter(probe_futures)
        .buffered(PROBE_CONCURRENCY)
        .try_collect()
        .await?;

    let mut verdicts = Vec::with_capacity(units.len());
    for (unit, (spec, verdict)) in units.iter().zip(probes) {
        verdicts.push(verdict);
        let Some(spec) = spec else {
            record_outcome(if verdict == UnitVerdict::CoveredPerRow {
                "covered_per_row"
            } else {
                "covered"
            });
            continue;
        };
        let bytes = |range: TimeRange| source_bytes(&src_partitions, extract_sources, range);
        let plan = plan_stale_unit(unit, &bytes, max_jit_src_bytes);
        let outcome = write_unit_locked(
            &lakehouse,
            &view,
            &view_meta,
            &cache,
            unit,
            rung,
            &unit_rows(unit, &rows),
            &spec,
            &plan,
            &bytes,
            max_jit_src_bytes,
        )
        .await
        .with_context(|| {
            format!(
                "writing on-demand unit [{}, {})",
                unit.range.begin.to_rfc3339(),
                unit.range.end.to_rfc3339()
            )
        })?;
        if matches!(outcome, LockedOutcome::Grown | LockedOutcome::Conflict) {
            resolve_conflict(
                &lakehouse,
                &view,
                on_demand_sources,
                extract_sources,
                scope,
                max_jit_src_bytes,
                &view_meta,
                unit,
                rung,
                &mut snapshot_range,
                &mut cache,
            )
            .await?;
            src_partitions = source_partitions(&cache, extract_sources);
        }
    }

    let bytes = |range: TimeRange| source_bytes(&src_partitions, extract_sources, range);
    let mut targets = promotion_targets(&units, &rows, &verdicts, rung, &bytes, max_jit_src_bytes);
    let count_ranges = promotion_count_ranges(&units, &verdicts, &targets);
    for (target, count_range) in targets.iter_mut().zip(count_ranges) {
        let Some(count_range) = count_range else {
            continue;
        };
        let spec = view
            .make_batch_partition_spec(lakehouse.clone(), probe_cache.clone(), count_range)
            .await
            .with_context(|| "make_batch_partition_spec for a promotion count")?;
        target.source_count = Some(hash_to_object_count(&spec.get_source_data_hash())?);
    }
    promote_closed_buckets(
        lakehouse,
        view,
        targets,
        i64::MAX,
        max_jit_src_bytes,
        RangeConvention::Aligned,
    )
    .await;
    Ok(())
}
