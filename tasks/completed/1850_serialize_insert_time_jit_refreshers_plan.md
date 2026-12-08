# Serialize InsertTime JIT Refreshers Per Bucket Plan

**Issue**: https://github.com/madesroches/micromegas/issues/1850
**Depends on**: #1844 (merged as #1852, `tasks/1844_serialize_on_demand_refreshers_plan.md`)

## Overview

`update_insert_time_jit_view` refreshes the per-process InsertTime JIT views (`measures`,
`log_entries`, `async_events`, `images`, `otel_histograms`, `otel_spans`) optimistically: every
refresher judges its buckets once, then extracts and writes each stale one, and writers only
serialize at insert time. N concurrent refreshers of the same process pay about N× the block
fetch and decompression, and N× the object-store writes, per stale bucket. Dashboards issue
exactly this pattern. This plan reuses the pre-extract refresh lock from #1844, keyed per
(view, instance, bucket range): one refresher extracts the bucket, and the others re-judge it under
the lock and skip it once the holder has committed.

## Current State

- `rust/analytics/src/lakehouse/jit_partitions.rs`
  - `update_insert_time_jit_view` (l. 1494) plans buckets with `generate_process_jit_partitions`
    (l. 950), fetches the freshness candidates once (l. 1519), and judges every bucket with
    `resolve_bucket_coverage` (l. 1366), which also cascades: a covered bucket whose coverage
    comes from a straddling row that another stale bucket's write will retire is marked stale.
  - For each spec of a stale bucket, `write_spec_with_conflict_retry` (l. 1435) calls
    `write_partition_from_blocks` (l. 1592), which builds a `BlockPartitionSpec` and calls
    `write`. The spec's insert commits on a pooled connection. `same_run_ranges` accumulates
    every spec hull of the run (l. 1553), covered or written.
  - On a `PartitionOverlapConflict`, the bucket is refetched over the hull of its range and spec
    hulls (l. 1467) and `decide_conflict_retry` (l. 1420) runs the full `judge_bucket`: `Drop`
    when covered, otherwise one retry with the refetched retire mode. A second conflict is an
    error.
  - `judge_bucket` (l. 1311) is `Covered` when either (a) no intersecting row straddles the
    bucket edge and the rows inside it carry `>= required` objects with the current schema, or
    (b) a single straddling row covers the bucket's hull. `required` is the summed
    `block_ids_hash` of this refresher's specs.
  - Buckets are half-open and rung-aligned (`partition_ladder.rs:44`, `plan_buckets` l. 127); the
    open edge is always at the finest rung. Two refreshers at the same rung plan the same bucket
    ranges. Their specs (block hulls, `group_blocks_into_partitions` l. 299) can differ if their
    block snapshots differ.
- `rust/analytics/src/lakehouse/block_partition_spec.rs`: `BlockPartitionSpec::write` (l. 81)
  spawns `write_partition_from_rows` (fetch + parse + write + `insert_partition` on a pooled
  connection + warm) and streams the processed blocks to it. It does not implement
  `PartitionSpec::write_file` (`view.rs:37`, default bails). Block processing reads only blob
  storage.
- `rust/analytics/src/lakehouse/write_partition.rs` (from #1844): `LockPurpose { Insert,
  OnDemandRefresh }` and `partition_lock_key` (l. 419-446), `refresh_lock_delay`, `RefreshLock`
  (`conn`, `commit`, `release`), `acquire_refresh_lock` (l. 493), `delete_orphans` (l. 527).
  `insert_partition` (l. 582) takes `&mut PgConnection` and opens a savepoint on a
  `RefreshLock`'s connection. `write_partition_from_rows` (l. 1224) is `write_partition_file` +
  `insert_partition` on a pooled connection + `warm_object`.
- `rust/analytics/src/lakehouse/on_demand_jit.rs`: `write_unit_locked` (l. 611) is the precedent:
  lock, re-read on the lock's connection, decide, write files unregistered, then insert and
  commit in a `spawn_with_context` task that owns the lock, so a cancelled query cannot orphan a
  written file; outcomes counted in `on_demand_jit{outcome}`.
- `promotion_candidates` (`jit_promotion.rs:64`) only promotes buckets whose verdict is
  `Covered`, using row indices from the run-start candidates.
- The block snapshot comes from `view_instance('blocks', pid)` (`refresh_process_blocks`,
  l. 681), itself an on-demand view with #1844's lock and 1 s freshness window, so concurrent
  refreshers of one process usually plan from the same `blocks/<pid>` partitions.

## Design

### 1. One refresh-lock key space

Rename `LockPurpose::OnDemandRefresh` to `LockPurpose::Refresh`, documented as "held for the
whole extract of a unit or bucket by a refresher, so concurrent refreshers don't each extract it".
The key already hashes the view set and instance, so on-demand units and InsertTime buckets never
collide. The InsertTime caller passes
`partition_lock_key(LockPurpose::Refresh, view, instance, bucket.planned.range.begin, bucket.planned.range.end)`.

### 2. `BlockPartitionSpec::write_file`

Implement `write_file` for `BlockPartitionSpec`, so a bucket's files can be written unregistered
and inserted on the lock's connection, the way `SqlPartitionSpec` does it
(`sql_partition_spec.rs:195`):

- Factor the block-streaming body of `write` into a private generic
  `async fn stream_blocks<T>(&self, lake, logger, tx, join_handle: JoinHandle<Result<T>>) -> Result<T>`
  (logging, the empty-source shortcut, `buffer_unordered` dispatch, unknown-format skip).
- `write` spawns `write_partition_from_rows` and calls it, as today; `write_file` spawns
  `write_partition_file` and returns its `Partition`.
- `retire_match` and `same_run_ranges` stay on the struct because other views build it too;
  `write_file` ignores them, the caller passes them to `insert_partition`.

`write_partition_from_blocks` becomes
`make_block_spec(view_meta, schema, spec, block_processors, retire_match, same_run_ranges) -> Result<BlockPartitionSpec>`
(the struct construction and the empty check; `Result` because the empty-spec bail and
`blocks_insert_time_range` can fail), called after the decision with the decided values. Nothing else calls it.

### 3. The decision under the lock (pure)

Replace `decide_conflict_retry` with:

```rust
pub enum BucketDecision { Skip, Write { retire_match: RetireMatch } }
pub fn decide_locked_bucket(bucket: &JitBucket, view_meta: &ViewMetadata,
                            refetched: &[PartitionFreshnessRow], doomed: &[PartitionFreshnessRow])
                            -> Result<BucketDecision>
```

- The retire mode of `Write` always comes from `refetched` (`Overlap` iff a refetched row
  straddles the bucket edge), as `judge_bucket`'s stale branch computes it.
- `Skip` iff `judge_bucket` says `Covered`, except when the coverage comes from branch
  (b) — a single straddling row — and that row is in `doomed`. Then `Write`: this run's cascade
  is about to retire the row, which would leave the bucket with no row at all.
  - A covering straddler that is not doomed was committed after the run started, by a refresher
    at a coarser rung (different lock key) or by a promotion. It covers the bucket, so the bucket
    is skipped; writing `Overlap` over it would delete it and strip coverage from every other
    bucket it spans.
  - Rows inside a bucket are never doomed by another bucket's write: other buckets' spec hulls are
    disjoint from it, so neither `Containment` nor `Overlap` retires reach them.
- The after-conflict call passes the run's `doomed` again: a deadlock victim rolled back, so the
  straddler its sibling's `Overlap` write would retire still stands, and judging the bucket
  without `doomed` would skip it as covered. Matching on `(begin, end, updated)` keeps a row
  rewritten by another refresher from being taken for a doomed one.

`doomed` comes from `resolve_bucket_coverage`, which already computes it in its cascade loop: it
returns `BucketCoverage { verdicts: Vec<Coverage>, doomed: Vec<PartitionFreshnessRow> }`, `doomed`
being the run-start rows its last iteration marks for retirement. A row is matched by
`(begin_insert_time, end_insert_time, updated)`, so a coarse row rewritten over the same range by
another refresher after the run started is not mistaken for the doomed one.

A concurrent refresher of the same bucket writes rows inside it, so branch (a) is what
recognizes its work. The `>=` count rule means a waiter whose block snapshot is the same as the
holder's, or older, skips. A waiter that saw a block of this process the holder did not have
writes, which is new data, not a duplicate.

### 4. `write_bucket_locked`

New `async fn write_bucket_locked(lakehouse, view, view_meta, bucket, same_run_ranges,
block_processors, doomed) -> Result<BucketOutcome>` in `jit_partitions.rs`, modeled on
`write_unit_locked`:

1. `acquire_refresh_lock(&lake.db_pool, key)` (section 1).
2. `fetch_freshness_candidates(lock.conn(), view_meta, hull(range, spec hulls))`, the range the
   conflict path refetches today.
3. `decide_locked_bucket(...)`. `Skip` → `lock.release()`, return `Skipped`; the caller counts
   `concurrent_covered` (first call) or `conflict_dropped` (after-conflict call).
4. `Write { retire_match }`: for each spec, in ascending order, build
   `make_block_spec(view_meta, schema, spec, block_processors, retire_match, same_run_ranges)?`;
   on a failure, release and return the error.
5. In a `spawn_with_context` task that owns the lock: `write_file` each block spec, in order (on
   a failure, `delete_orphans` the files already written, release, and return the error, so a
   cancelled query cannot drop files halfway); then for each partition, in order,
   `insert_partition(lake, lock.conn(), partition, retire_match, same_run_ranges ++ earlier
   specs of this bucket, logger)`. Each insert runs in a savepoint and takes its own `Insert` key
   on the lock's session.
   - A `PartitionOverlapConflict` (checked with the existing `is_overlap_conflict` in
     `on_demand_jit.rs`, made `pub(crate)`), or a deadlock (`is_deadlock`: a sqlx `DatabaseError`
     with SQLSTATE `40P01` anywhere in the error chain, raised by the `Insert` key, the retire or
     the insert; a copy of `is_read_only_violation` in `ingestion/src/data_lake_connection.rs`
     with `40P01`) → `lock.release()` (rolls back the earlier inserts of the bucket too),
     `delete_orphans` on a pooled connection for every file of the bucket, return `Conflict`.
     A deadlock also counts `deadlock`.
   - Any other insert error → the same cleanup, return the error.
   - `lock.commit()`; on failure, `delete_orphans` on a pooled connection, as
     `write_unit_locked` does. On success, `warm_object` each file, log
     `[PARTITION_WRITE_COMMIT]`, count `written`, return `Written`.

The whole bucket commits at once, so readers see either its old rows or all of its new ones.
Today each spec commits separately.

Main loop in `update_insert_time_jit_view`: for a stale bucket, call `write_bucket_locked(…,
&coverage.doomed)`; on `Conflict`, call it again with the same `doomed`, at most twice; a
third `Conflict` is an error. A deadlock victim re-reads before the winner commits, so its first
after-conflict call can write again and hit `23P01` once the winner commits; the second
after-conflict call then sees committed state. The re-judge under the lock subsumes the unlocked refetch the conflict
path makes today. `same_run_ranges` is extended with the bucket's spec hulls as today, whatever
the outcome. `write_spec_with_conflict_retry` is removed. Verdicts are left as they were, so a
skipped bucket stays `Stale` for `promotion_candidates` and promotion never reuses its run-start
row indices.

New counter `imetric!("insert_time_jit", "count", outcome = …)` with `written`,
`concurrent_covered`, `conflict_dropped`, `deadlock`, mirroring `on_demand_jit`.

## Implementation Steps

1. `write_partition.rs`: rename `LockPurpose::OnDemandRefresh` to `Refresh` and update its doc;
   update `on_demand_jit.rs` and `analytics/tests/write_partition_tests.rs`.
2. `block_partition_spec.rs`: factor `stream_blocks`, implement `write_file`.
3. `jit_partitions.rs`: `resolve_bucket_coverage` returns `BucketCoverage` (verdicts + doomed
   rows); `BucketDecision`, `decide_locked_bucket` replacing `decide_conflict_retry` and `ConflictRetry`;
   `make_block_spec` replacing `write_partition_from_blocks`; `is_deadlock`; `write_bucket_locked`; rewire the
   main loop and remove `write_spec_with_conflict_retry`; the `insert_time_jit` counter.
4. Comments: point the `write_spec_with_conflict_retry` mention at `write_partition.rs:646` to
   `write_bucket_locked`; drop the `write_partition_from_blocks` mention at
   `partition_source_data.rs:40`.
5. Port `analytics/tests/jit_bucket_coverage_tests.rs`'s `decide_conflict_retry` tests and add
   the new ones (Testing Strategy); update its module doc, which names `decide_conflict_retry`.
6. Docs and `CHANGELOG.md`.

## Files to Modify

- `rust/analytics/src/lakehouse/jit_partitions.rs`
- `rust/analytics/src/lakehouse/block_partition_spec.rs`
- `rust/analytics/src/lakehouse/write_partition.rs`
- `rust/analytics/src/lakehouse/on_demand_jit.rs` (rename only)
- `rust/analytics/src/lakehouse/partition_source_data.rs` (comment only)
- `rust/analytics/tests/jit_bucket_coverage_tests.rs`, `rust/analytics/tests/write_partition_tests.rs`,
  new `rust/analytics/tests/block_partition_spec_tests.rs`
- `mkdocs/docs/admin/materialized-views.md`, `mkdocs/docs/admin/flight-sql.md`,
  `mkdocs/docs/admin/monolith.md`, `CHANGELOG.md`

## Trade-offs

- **Lock per bucket vs. per spec.** Spec hulls depend on each refresher's block snapshot, so their
  keys need not match between refreshers. The bucket range is rung-aligned and the same for every
  refresher at that rung.
- **One transaction per bucket vs. one commit per spec.** The lock is transaction-scoped, so
  committing a spec would release it mid-bucket. Inserting all specs on the lock's connection
  keeps the holder to one connection (as in #1844) and makes the bucket appear atomically. The
  cost is writing every file of the bucket before the first insert, which only matters for the
  rare multi-spec bucket.
- **Inserts on the lock's connection vs. a pooled connection per insert.** A second acquire per
  holder could deadlock a pool full of holders, each waiting for a connection to insert.

## Decisions

- No open-edge freshness window: the bucket's required count is per process, so other processes' ingestion never moves it.
- Keep today's full `judge_bucket` on the after-conflict call, so conflict handling for partial
  overlaps (another rung, another `now`) is unchanged, as the issue asks.
- Waiters process buckets in order behind the holder, as #1844 does; skipping ahead on a busy lock is out of scope.
- Reuse one `LockPurpose::Refresh` for on-demand units and InsertTime buckets rather than a third
  variant; the view in the key already separates them.
- Insert keys of a multi-spec bucket are held until the outer commit. Refreshers at different
  rungs can then deadlock through `Insert` keys, row locks on a retired straddler, or the
  exclusion constraint; Postgres aborts one side with `40P01`, which is handled like `Conflict`
  (the after-conflict call re-reads state). No up-front ordered key acquisition: it would remove
  only the cycles that run through `Insert` keys.
- No cross-rung locking (e.g. shared locks on ancestor buckets): it adds lock-ordering analysis
  and still leaves promotion out; cross-rung duplicate extracts stay wasted work, reconciled at
  insert time as today. A covering straddler is skipped unless this run doomed it (§3).
- Promotion and the EventTime views (`thread_spans`, `net_spans`) stay outside the refresh lock,
  as the issue scopes them.
- No live-DB test: duplicate extracts are wasted work with correct results, not a bug witnessed
  in the wild (repo `CLAUDE.md`). Cross-session locking is checked by hand.

## Documentation

- `mkdocs/docs/admin/materialized-views.md`, the *Connections* bullet: an in-progress extract of a
  per-process view (`measures`, `log_entries`, …) also holds one connection, and concurrent
  queries on the same process share each bucket's extract.
- `mkdocs/docs/admin/flight-sql.md`, `mkdocs/docs/admin/monolith.md`: the
  `MICROMEGAS_DB_MAX_CONNECTIONS` row says on-demand extracts hold a connection; extend it to
  per-process view extracts.
- `CHANGELOG.md` under Unreleased: concurrent refreshes of the same per-process view bucket share
  one extract, on any replica (#1850); new `insert_time_jit{outcome}` counter; no SQL changes.
  **Minor breaking change:** `LockPurpose::OnDemandRefresh` is renamed `Refresh`;
  `decide_conflict_retry` / `ConflictRetry` are replaced by `decide_locked_bucket` /
  `BucketDecision`; `write_partition_from_blocks` is replaced by `make_block_spec`;
  `resolve_bucket_coverage` returns `BucketCoverage`.

## Testing Strategy

No-DB unit tests under `rust/analytics/tests/`:

- `jit_bucket_coverage_tests.rs`, `decide_locked_bucket`:
  - Empty `doomed`: the three existing `decide_conflict_retry` cases, unchanged in meaning
    (covered → `Skip`; straddler → `Write { Overlap }`; short count → `Write { Containment }`).
  - With `doomed` populated: inside rows with `>= required` objects → `Skip`, including a surplus and rows from
    differently cut specs; inside rows short of `required` → `Write { Containment }`; a single
    straddling row covering the hull, in `doomed` → `Write { Overlap }` (the cascade case); the
    same row not in `doomed` (a coarser-rung or promoted row) → `Skip`; a doomed row's range
    rewritten with a newer `updated` → `Skip`; inside rows plus a straddler → `Write { Overlap }`;
    inside rows under an old schema → `Write`; no rows → `Write`.
  - `resolve_bucket_coverage`: the existing cascade test also checks that the retired straddler is
    in `doomed`; `buckets_with_independent_rows_do_not_cascade` checks that a covered bucket's
    rows are not.
- `jit_bucket_coverage_tests.rs`, `is_deadlock`: with the `FakeDatabaseError` / `fake_db_error(code)`
  stub `sqlx::error::DatabaseError` pattern from `rust/ingestion/tests/read_write_pool_tests.rs`, an
  error with code `40P01` (directly and wrapped in `anyhow` context) → true; `23P01` and a
  non-database error → false.
- `block_partition_spec_tests.rs` (new), with the offline context of
  `sql_partition_spec_sort_order_tests.rs` (lazy pool, `InMemory` store) and a stub
  `BlockProcessor`: `write_file` returns an unregistered `Partition` whose insert range and
  source hash are the spec's and whose file exists in the store; a block with no processor for
  its format is skipped, as with `write`.
- `write_partition_tests.rs`: the existing `Insert` vs. refresh key test, on the renamed variant.

## Manual Verification

Cross-session lock behavior and the extract count need Postgres and concurrent services, so the
repo rule keeps them out of automated tests.

1. `python3 local_test_env/ai_scripts/start_services.py`, then
   `python3 local_test_env/ai_scripts/run_generator.py`.
2. `micromegas-query "SELECT process_id FROM processes WHERE exe LIKE '%generator%' ORDER BY start_time DESC LIMIT 1" --begin 1h`.
3. From a Python thread pool, fire 8 concurrent
   `micromegas-query "SELECT count(*) FROM view_instance('measures', '<pid>')" --begin 1h`.
   Expected: in `/tmp/analytics.log`, one `[PARTITION_WRITE_START]` line containing `source_rows=`
   for `view=measures/<pid>` per bucket spec, not one per query (promotion's merge logs a
   `nb_partitions=` variant, which is not counted); about 7 `insert_time_jit{outcome="concurrent_covered"}`
   rows per stale bucket (each event is one sample of value 1; count the rows with
   `SELECT time, value, properties FROM view_instance('measures', '<flight-sql-srv process_id>') WHERE name = 'insert_time_jit'`,
   where the `process_id` comes from
   `SELECT process_id FROM processes WHERE exe LIKE '%flight-sql-srv%' ORDER BY start_time DESC LIMIT 1`,
   as step 2 does for the generator).
   All 8 queries return the same count.
4. While step 3 runs: `SELECT state, count(*) FROM pg_stat_activity WHERE datname = current_database() GROUP BY state;`
   run via `python3 local_test_env/db/connect.py` (or compare against a pre-run baseline). Expected: `idle in transaction` is at most the number of buckets
   being extracted at once (about 1 here), since waiters roll back between lock polls.
5. Repeat step 3 with `log_entries` and `--begin 7d` on half the queries and `--begin 1h` on the
   other half (two rungs). Expected: every query completes, no error in the log, and
   `SELECT * FROM list_partitions() WHERE view_set_name = 'log_entries' AND view_instance_id = '<pid>'`
   shows no overlapping insert ranges.

## Open Questions

None.
