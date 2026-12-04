# Per-Process Blocks View Instance Plan

**GitHub Issue**: https://github.com/madesroches/micromegas/issues/1822

## Overview

Refreshing a per-process JIT view (`view_instance('measures', pid)` and its siblings) over a
wide range is slow because `generate_process_jit_partitions` scans every row group of every
global `blocks` partition in range, about four times per refresh. The global `blocks` view is
organized by insert time, so parquet stats cannot prune on `process_id`. The cost scales with the
query range across all processes and is paid again on every refresh.

This plan adds `view_instance('blocks', process_id)`, an on-demand per-process instance of
`blocks` materialized **from the global `blocks` lakehouse view**, never from PostgreSQL. Each
instance partition records the **global** block count of the source partitions it was built from
as its `source_data_hash`. Checking a bucket's freshness then means summing the
`source_data_hash` of the global partitions over that range, which is a metadata lookup in
`lakehouse_partitions` with no parquet read. A refresh only re-extracts the buckets whose global
source partitions changed, which is usually the open edge. All per-process JIT views then plan
from the instance instead of the global view.

## Current State

- `rust/analytics/src/lakehouse/jit_partitions.rs`
  - `generate_process_jit_partitions` (l. 918) reads the global `BlocksView` four times:
    1. MIN/MAX `insert_time` over the partitions whose event range overlaps the query
       (`LivePartitionProvider::fetch`, l. 928-975).
    2. `fetch_bucket_counts` (l. 493), the per-minute counts.
    3. `fetch_stream_metadata_map` (l. 623).
    4. `fetch_process_blocks` (l. 571), one call per batch window.

    Each pass filters on `process_id` and `"streams.tags"` over `query_partitions` against
    global partitions.
  - `generate_stream_jit_partitions` (l. 788), used by `thread_spans`, has the same shape keyed by
    `stream_id`, with `get_insert_time_range` (l. 674) as its first pass.
  - `update_insert_time_jit_view` (l. 1477) builds `BlocksView::new(default_audience)`, the
    global view, and calls `generate_process_jit_partitions`. It serves `measures`,
    `log_entries`, `async_events`, `images`, `otel_histograms` and `otel_spans`.
  - `net_spans_view.rs:349-372` and `thread_spans_view.rs:390-399` build the global
    `BlocksView` themselves and call the generators directly.
- `rust/analytics/src/lakehouse/blocks_view.rs`: `BlocksView` is global only.
  - `jit_update` bails for any instance other than `global`.
  - Its schema is `blocks_view_schema()` and its file schema hash is
    `blocks_file_schema_hash()` (`vec![5]`).
  - Its partitions record `source_data_hash` = the block count of their insert range
    (`fetch_metadata_partition_spec`) and carry `sort_order = ["insert_time"]`, so row-group
    stats do prune on `insert_time`.
  - Merges sum their inputs' `source_data_hash`.
- `rust/analytics/src/lakehouse/view_factory.rs:329-379`: `blocks` is only a global view and has
  no `ViewMaker`, so `view_instance('blocks', <pid>)` fails with "view set blocks not found".
- `rust/analytics/src/lakehouse/on_demand_jit.rs`: `update_on_demand_view` (l. 478) is the
  query-driven driver for on-demand SQL views.
  - It plans ladder buckets clamped to the current minute (`plan_dense_buckets`) and grows them
    into units (`settle_units`).
  - `snapshot_sources` (l. 346) snapshots partitions with
    `PartitionCache::fetch_overlapping_insert_range`, which covers **every** view.
  - `probe_unit` (l. 375) calls `view.make_batch_partition_spec` and compares the spec's
    `source_data_hash` with the unit rows' summed hashes (`judge_unit`).
  - Stale units are written under the byte cap (`plan_stale_unit`/`write_stale_unit`), overlap
    races go through `resolve_conflict`, and closed history is promoted with
    `RangeConvention::Aligned`.
  - `SqlBatchView::make_batch_partition_spec` (`sql_batch_view.rs:280`) produces a
    `SqlPartitionSpec` (`sql_partition_spec.rs`) whose `record_count` becomes the written
    partition's `source_data_hash`. The written partition covers exactly the unit range, and a
    0-row extract writes an empty partition record.
- `rust/analytics/src/lakehouse/query.rs:103`: `query_partitions_context` builds a session whose
  `source` table reads a given partition list.
- `AudienceGuard::authorize_view_instance` (`audience_guard.rs:512`) authorizes a UUID instance id
  against the caller's grants on that process. `blocks` carries a physical `audience` column, so
  instance rows are also row-filtered.
- `retire_expired_partitions` (`write_partition.rs:128`) expires partitions of every view
  instance by `end_insert_time`, so instance partitions age out with the global ones.

## Design

### 1. `ProcessBlocksView` (new `rust/analytics/src/lakehouse/process_blocks_view.rs`)

The view set is `blocks` and the instance id is the process id (`Uuid`).

- **Schema.**
  - The schema is `blocks_view_schema()`: identical columns, so users query it like `blocks` and
    the consumers' SQL runs unchanged.
  - The file schema hash is `blocks_file_schema_hash()` unchanged, so a `blocks` schema bump
    invalidates every instance.
- **Time filter and bounds** are the same as `BlocksView` (`begin_time`/`insert_time`), and so is
  the sort order: `get_reported_sort_order` returns `["insert_time"]`.
- **Merges.** `merge_partitions` and `get_merged_partition_sort_order` reuse `BlocksView`'s
  ordered/plain merger logic. Factor the merger construction and selection out of `BlocksView`
  so both views share them; promotion needs this.
- **`get_update_group`** returns `None`: the daemon never touches it.
- **`jit_update(lakehouse, query_range)`:**
  - With `None`, use `[process.start_time, now]`, like `MetricsView::jit_update`. Find the
    process with `find_process`, using `lakehouse.default_audience()` as `metrics_view.rs:168`
    does.
  - With `Some(range)`, extend it to `TimeRange::new(range.begin, now)`. Blocks whose events
    fall inside the range can be inserted after `range.end`, and global `blocks` returns them
    (`begin_time <= end AND insert_time >= begin`), so a direct
    `view_instance('blocks', pid)` query must too.
  - Then call `update_on_demand_view`:
    - `on_demand_sources`: none.
    - `extract_sources`: `[global blocks ViewMetadata]`.
    - snapshot scope: global `blocks` only (§2).
    - `max_jit_src_bytes`: `i64::MAX`, so a stale unit is always written whole.
- **`make_batch_partition_spec(lakehouse, existing_partitions, range)`**, which is the probe:
  - `record_count = global_blocks_count(&existing_partitions.partitions, range)`, a pure
    function. It sums `hash_to_object_count(source_data_hash)` over the global `blocks`
    partitions whose file schema hash is current and that intersect `range` under
    `RangeConvention::Aligned`.
  - The returned `SqlPartitionSpec` has:
    - `ctx` = `query_partitions_context(lakehouse, blocks_view_schema(), <those same global partitions>)`.
    - extract query: `SELECT * FROM source WHERE process_id = '{pid}' AND insert_time >= '{begin}' AND insert_time < '{end}'`.
    - `sort_order = Some(["insert_time"])`.
    - `record_count` as above.

    A process with no blocks in the range still writes an empty partition record carrying the
    global count, so the bucket counts as covered on the next refresh.

**Why the global count is a sound freshness token.** The instance row for range R is a pure
function of the set of global partitions intersecting R. Any change to that set changes the sum:
a new minute partition at the open edge, a rewrite after late commits, a `regenerate_partitions`
or a retirement. The bucket is then judged stale and re-extracted. A daemon merge wholly inside a unit
keeps the sum, because merges sum their inputs. A coarser (hourly/daily) merge is counted whole
by the probe in each straddled instance bucket, so those buckets are re-extracted once (bounded
by `insert_time` row-group pruning) and then converge. No grace or frontier logic is needed:
a bucket the daemon hasn't fully materialized yet is re-extracted when its next global partition
appears. A global partition that straddles several instance buckets is counted whole in each of
them. That is consistent, because both the probe and the recorded value use the same rule. When
promotion merges such buckets, the merged row's summed hash over-counts, and the coarse unit is
judged stale and rewritten once. It then converges, because `settle_units` grows later units to
contain that row. The byte-cap split path is disabled (`max_jit_src_bytes = i64::MAX`) because
split leaves would each count a straddling global partition whole, so their counts would not sum
to the unit's probe and the unit would stay stale.

### 2. Snapshot scope in `update_on_demand_view`

Add a `SnapshotScope` argument, `AllViews | Views(Vec<ViewMetadata>)`, to
`update_on_demand_view` and thread it to both `snapshot_sources` call sites, including the one
inside `resolve_conflict`.

- `AllViews` keeps today's `fetch_overlapping_insert_range`.
- `Views` fetches each listed view's partitions with
  `PartitionCache::fetch_overlapping_insert_range_for_view` and concatenates them.
- `SqlBatchView` passes `AllViews`, so its behavior is unchanged.
- The blocks instance passes `Views([global blocks])`. It runs on every per-process query, and
  snapshotting every view's partitions over a multi-day range would make the instance's own
  overhead grow with the deployment again.

### 3. Consumers plan from the instance

- Change the `generate_process_jit_partitions`, `generate_stream_jit_partitions` and
  `fetch_process_blocks` signatures: replace `blocks_view: &BlocksView` with
  `blocks: &ProcessBlocksView`. Only the file schema and the partition source change; every
  existing SQL pass stays as written.
- **New helper** `instance_partitions(lakehouse, &ProcessBlocksView, query_range, rung: TimeDelta) -> Result<(TimeRange, PartitionCache)>`.
  `generate_process_jit_partitions` calls it with its `rung` and `generate_stream_jit_partitions`
  with its `slice`, and each passes the result on (the stream generator to `get_insert_time_range`):
  1. Computes `begin = query_range.begin.duration_trunc(rung)?`, where `rung` is the parameter
     (the consumer's coarsest rung/slice).
  2. Calls `blocks.jit_update(lakehouse, Some(TimeRange::new(begin, query_range.end)))`;
     `jit_update` extends the end to `now` (§1).
  3. Returns the instance's partitions over `[begin, now]`
     (`PartitionCache::fetch_overlapping_insert_range_for_view` filtered to the instance's
     schema hash).

  The lower bound is aligned down to the consumer's rung because the generators align
  `min_insert` outward (to the hour for `BucketSizing::Fixed(1h)` consumers such as `net_spans`
  and `thread_spans`), and passes 2-4 filter only by identity and `insert_time`, so blocks in
  `[hour_start, query_range.begin)` must be in the instance. Beyond that alignment, a block
  whose events overlap the query has `insert_time >= end_time >= query_range.begin`.
- **`generate_process_jit_partitions`:**
  - Pass 1 runs the same MIN/MAX SQL (event-overlap predicate unchanged) over the instance
    partitions instead of `LivePartitionProvider::fetch`.
  - `source_partitions` becomes the instance cache narrowed to the aligned insert range, in
    place of `fetch_overlapping_insert_range_for_view` on global `blocks`.
  - Passes 2-4 are unchanged in SQL and batching, but they read the instance.
- **`generate_stream_jit_partitions` / `get_insert_time_range`:** same change. The instance is
  keyed by the stream's `process.process_id`; the SQL keeps filtering on `stream_id`.
- **Call sites:** `update_insert_time_jit_view`, `net_spans_view.rs` and `thread_spans_view.rs`
  build `ProcessBlocksView::new(process_id)` in place of `BlocksView::new`.
  The compiler enumerates every site through the signature change.

### 4. Registration

Add a `BlocksViewMaker { default_audience }` and register it with
`factory.add_view_set("blocks", ...)` in `default_view_factory`.

- `make_view("global")` returns `BlocksView::new`.
- A UUID returns `ProcessBlocksView`.
- Anything else is an error, as the other makers do.

`default_audience` serves only the `global` branch; `ProcessBlocksView` does not use it.

The global `blocks` view stays in `global_views`, so `SELECT ... FROM blocks` is unchanged. The
SQL surface is additive only: a new instance kind, with no column, name or type change.

```
consumer jit_update(query_range)
   └─ generate_*_jit_partitions
      ├─ instance_partitions ── ProcessBlocksView::jit_update([begin, now])
      │                            └─ update_on_demand_view(scope = global blocks)
      │                                 probe: Σ global source_data_hash (metadata only)
      │                                 stale unit → extract pid rows from global partitions
      └─ passes 1-4 over the instance partitions (tiny) → buckets → consumer writes
```

## Implementation Steps

1. `blocks_view.rs`:
   - Factor the merger pair and its selection into a shared helper, e.g.
     `BlocksMergers::new(schema)` with `merge`/`merged_sort_order` methods.
   - Make `insert_time_sort_order` `pub(crate)`.
2. Create `process_blocks_view.rs` with `ProcessBlocksView`, `global_blocks_count` and `BlocksViewMaker`. Register the module in `lakehouse/mod.rs`.
3. `on_demand_jit.rs`: add `SnapshotScope` and thread it through `update_on_demand_view`,
   `snapshot_sources` and `resolve_conflict`. `sql_batch_view.rs` passes `SnapshotScope::AllViews`.
4. `jit_partitions.rs`:
   - Add `instance_partitions` (with its `rung` parameter), called from the two generators.
   - `generate_stream_jit_partitions_segment` keeps taking `&BlocksView` unchanged: it only reads
     the partitions it is given.
   - Switch `generate_process_jit_partitions`, `generate_stream_jit_partitions`,
     `get_insert_time_range`, `fetch_process_blocks`, `fetch_bucket_counts`,
     `fetch_stream_metadata_map` and `update_insert_time_jit_view` to the instance.
   - Update the doc comments that say these read the global `blocks` view.
5. `net_spans_view.rs` and `thread_spans_view.rs`: build the instance.
6. `view_factory.rs`: register `BlocksViewMaker`. Update the module docs' `## blocks` section.
7. Fix the tests that call the generators with a global `BlocksView`:
   `jit_process_batch_db_test.rs` and the `thread_spans_ordering_db_test.rs` callers of
   `generate_stream_jit_partitions` (not the `_segment` variant, which is unchanged).
8. `CHANGELOG.md`: add an Unreleased entry for the additive SQL change
   (`view_instance('blocks', process_id)`), with a **Minor breaking change** clause naming the
   re-signed functions: `generate_process_jit_partitions`, `generate_stream_jit_partitions`,
   `fetch_process_blocks`, and `update_on_demand_view` (now takes
   `SnapshotScope`).
9. Docs (see Documentation), then `cargo fmt` and `cargo clippy --workspace -- -D warnings`.

## Files to Modify

- `rust/analytics/src/lakehouse/process_blocks_view.rs` (new)
- `rust/analytics/src/lakehouse/blocks_view.rs`
- `rust/analytics/src/lakehouse/mod.rs`
- `rust/analytics/src/lakehouse/on_demand_jit.rs`
- `rust/analytics/src/lakehouse/sql_batch_view.rs`
- `rust/analytics/src/lakehouse/jit_partitions.rs`
- `rust/analytics/src/lakehouse/net_spans_view.rs`
- `rust/analytics/src/lakehouse/thread_spans_view.rs`
- `rust/analytics/src/lakehouse/view_factory.rs`
- `rust/analytics/src/lakehouse/view_descriptions/blocks.md`
- `rust/analytics/tests/process_blocks_view_tests.rs` (new)
- `rust/analytics/tests/jit_process_batch_db_test.rs`
- `rust/analytics/tests/thread_spans_ordering_db_test.rs`
- `mkdocs/docs/query-guide/schema-reference.md`
- `CHANGELOG.md`

## Trade-offs

- **Freshness token: global count vs. per-process count.** A per-process count needs a scan of
  the global partitions, which costs as much as the extract itself. Comparing `updated`
  timestamps would avoid the scan but would also rescan after every daemon merge, and it depends
  on clock agreement between hosts. The summed global `source_data_hash` costs metadata only and
  survives merges inside a unit (coarser merges cost a one-time re-extract).
- **Reusing `update_on_demand_view` vs. a bespoke driver.** Reusing it brings bucket planning,
  unit growth, overlap-race handling and promotion of small open-edge partitions,
  which the issue asks for, with only the snapshot scope added. A bespoke driver would duplicate
  all of it.
- **A separate `ProcessBlocksView` vs. branching inside `BlocksView`.** The global view is
  daemon-written from PostgreSQL and the instance is query-written from the lakehouse. Their
  `make_batch_partition_spec` and `jit_update` share nothing, so two types keep each simple. The
  mergers are shared.
- **Keeping the four passes vs. collapsing them into one read.** The issue suggests collapsing
  them. Once they read the instance, each pass covers one process's blocks, a few MB at most. A
  single read of every block over `[begin, now]` would drop the `target_rows_per_query` batching
  that bounds memory on processes with very many blocks. The redirect alone removes the global
  scans, which are the measured cost, so the passes stay.
- **Instance range `[query.begin, now]`.** For a process that ended long ago, this keeps empty
  buckets materialized up to now. They are empty records with no file, promoted into coarse
  rows, and the probe is metadata, so the cost stays small. Bounding the range by the process's
  last block would need the scan this plan removes.

## Decisions

- The instance is built from the global `blocks` lakehouse view, never from PostgreSQL (user).
- The instance's `source_data_hash` is the global block count of its source partitions, so a
  freshness check never scans parquet (user).
- A block whose `insert_time` is earlier than `query.begin` because of a client clock ahead of
  the server is not seen. This is an accepted risk: today the same block is only seen when it
  shares a global partition with in-range blocks.

## Documentation

- `view_descriptions/blocks.md`: replace "Global view only" with a short note on
  `view_instance('blocks', process_id)` for per-process block and stream statistics.
- `mkdocs/docs/query-guide/schema-reference.md`: the `### blocks` section, the `### View Instances`
  section and the overview table row: add the `blocks` per-process instance.
- `view_factory.rs` module docs: `## blocks` section.

## Testing Strategy

No-DB unit tests in `rust/analytics/tests/process_blocks_view_tests.rs`:

- `global_blocks_count`:
  - sums only global `blocks` partitions under the current schema;
  - ignores other views, other instances and old schema hashes;
  - uses Aligned intersection: a partition touching the range edge from outside is excluded, a
    straddling one counts whole;
  - returns 0 with no partitions.
- `BlocksViewMaker`: `global` returns the global view, a UUID returns an instance whose view set
  is `blocks` and whose instance id is that UUID, and a non-UUID is an error.
- `ProcessBlocksView::get_update_group()` is `None`, and its schema equals `blocks_view_schema()`.
- `global_blocks_count` composed with `plan_units`/`judge_unit` over constructed rows and
  partitions (copy the `row` and `source_partition` helpers from `on_demand_jit_tests.rs`):
  - a global partition straddling several buckets leaves each bucket Covered once written with
    its probe;
  - a promoted row whose summed hash over-counts is judged Stale against the coarse probe;
  - the rewritten coarse row is Covered on a later finer-rung plan (the unit grows to contain it).

`jit_process_batch_db_test.rs` keeps asserting that the batched specs match fetch-and-group, now
over the instance.

## Manual Verification

Not automated, because it checks end-to-end query timing and logs against running services.

1. Run `python3 local_test_env/ai_scripts/start_services.py`, then run a test app that emits
   metrics for a few minutes.
2. Run `micromegas-query "SELECT count(*) FROM view_instance('measures', '<pid>')" --begin 1h`
   twice. Expected: in `/tmp/analytics.log`, the second run writes no `blocks` instance
   partition except at the open edge (or a daemon merge landed between the runs).
3. Run `micromegas-query "SELECT \"streams.tags\", count(*) FROM view_instance('blocks', '<pid>') GROUP BY 1" --begin 1h`.
   Expected: per-tag block counts for that process only.

## Open Questions

- Instance range `[query.begin, now]` makes a cold historical query extract every global blocks
  partition from `query.begin` to now (process_id cannot prune row groups), where today pass 1
  reads only partitions overlapping the query. Apply the proposed fix: bound the instance's upper
  insert edge by metadata (max `end_insert_time` of global blocks partitions overlapping the
  query, or `processes.last_update_time` + margin) instead of `now`? Otherwise, correct the
  Trade-offs bullet to state the cold-extract cost.
- After a coarser daemon merge, each finer instance bucket the merged global partition straddles
  is a separate stale unit re-reading most of the merged file (128K-row groups, no page indexes,
  so `insert_time` pruning barely helps). Apply the proposed fix: coalesce consecutive stale units
  sharing a straddling source partition into one write? Otherwise, correct the "bounded by
  `insert_time` row-group pruning" claim and accept the repeated-read cost.
