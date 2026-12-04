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
  - The file schema hash is `process_blocks_file_schema_hash()` = `blocks_file_schema_hash()`
    followed by one instance version byte (`1`). A `blocks` schema bump therefore invalidates
    every instance. The extra byte lets the derivation change without touching `blocks`.
- **Time filter and bounds** are the same as `BlocksView` (`begin_time`/`insert_time`), and so is
  the sort order: `get_reported_sort_order` returns `["insert_time"]`.
- **Merges.** `merge_partitions` and `get_merged_partition_sort_order` reuse `BlocksView`'s
  ordered/plain merger logic. Factor the merger construction and selection out of `BlocksView`
  so both views share them; promotion needs this.
- **`get_update_group`** returns `None`: the daemon never touches it.
- **`jit_update(lakehouse, query_range)`:**
  - With `None`, use `[process.start_time, now]`, like `MetricsView::jit_update`. Find the
    process with `find_process`.
  - Then call `update_on_demand_view`:
    - `on_demand_sources`: none.
    - `extract_sources`: `[global blocks ViewMetadata]`.
    - snapshot scope: global `blocks` only (§2).
    - `max_jit_src_bytes`: the same default SQL views use.
- **`make_batch_partition_spec(lakehouse, existing_partitions, range)`**, which is the probe:
  - `record_count = global_blocks_count(&existing_partitions.partitions, range)`, a pure
    function. It sums `hash_to_object_count(source_data_hash)` over the global `blocks`
    partitions whose file schema hash is current and that intersect `range` under
    `RangeConvention::Aligned`. No query runs; the user asked for exactly this, so the freshness
    check costs metadata only.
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
or a retirement. The bucket is then judged stale and re-extracted. A daemon merge keeps the sum,
because merges sum their inputs, so merges cause no rescan. No grace or frontier logic is needed:
a bucket the daemon hasn't fully materialized yet is re-extracted when its next global partition
appears. A global partition that straddles several instance buckets is counted whole in each of
them. That is consistent, because both the probe and the recorded value use the same rule. When
promotion merges such buckets, the merged row's summed hash over-counts, and the coarse unit is
judged stale and rewritten once. It then converges, because `settle_units` grows later units to
contain that row.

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
- **New helper** `instance_partitions(lakehouse, &ProcessBlocksView, query_range) -> Result<(TimeRange, PartitionCache)>`:
  1. Calls `blocks.jit_update(lakehouse, Some(TimeRange::new(query_range.begin, now)))`.
  2. Returns the instance's partitions over that insert range
     (`PartitionCache::fetch_overlapping_insert_range_for_view` filtered to the instance's
     schema hash).

  The upper bound is `now`, not `query_range.end`, because blocks whose events fall inside the
  query can be inserted after its end. The lower bound is `query_range.begin`, because a block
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
  build `ProcessBlocksView::new(process_id, default_audience)` in place of `BlocksView::new`.
  The compiler enumerates every site through the signature change.

### 4. Registration

Add a `BlocksViewMaker { default_audience }` and register it with
`factory.add_view_set("blocks", ...)` in `default_view_factory`.

- `make_view("global")` returns `BlocksView::new`.
- A UUID returns `ProcessBlocksView`.
- Anything else is an error, as the other makers do.

The global `blocks` view stays in `global_views`, so `SELECT ... FROM blocks` is unchanged. The
SQL surface is additive only: a new instance kind, with no column, name or type change.

```
consumer jit_update(query_range)
   └─ instance_partitions ── ProcessBlocksView::jit_update([begin, now])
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
2. Create `process_blocks_view.rs` with `ProcessBlocksView`, `process_blocks_file_schema_hash`,
   `global_blocks_count` and `BlocksViewMaker`. Register the module in `lakehouse/mod.rs`.
3. `on_demand_jit.rs`: add `SnapshotScope` and thread it through `update_on_demand_view`,
   `snapshot_sources` and `resolve_conflict`. `sql_batch_view.rs` passes `SnapshotScope::AllViews`.
4. `jit_partitions.rs`:
   - Add `instance_partitions`.
   - Switch `generate_process_jit_partitions`, `generate_stream_jit_partitions`,
     `get_insert_time_range`, `fetch_process_blocks`, `fetch_bucket_counts`,
     `fetch_stream_metadata_map` and `update_insert_time_jit_view` to the instance.
   - Update the doc comments that say these read the global `blocks` view.
5. `net_spans_view.rs` and `thread_spans_view.rs`: build the instance.
6. `view_factory.rs`: register `BlocksViewMaker`. Update the module docs' `## blocks` section.
7. Fix the tests that call the generators with a global `BlocksView`:
   `jit_process_batch_db_test.rs` and `thread_spans_ordering_db_test.rs:2301`.
8. Docs (see Documentation), then `cargo fmt` and `cargo clippy --workspace -- -D warnings`.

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
- `rust/analytics/tests/process_blocks_refresh_db_test.rs` (new)
- `mkdocs/docs/admin/materialized-views.md`, plus the query-guide page describing `view_instance`

## Trade-offs

- **Freshness token: global count vs. per-process count.** A per-process count needs a scan of
  the global partitions, which costs as much as the extract itself. Comparing `updated`
  timestamps would avoid the scan but would also rescan after every daemon merge, and it depends
  on clock agreement between hosts. The summed global `source_data_hash` costs metadata only and
  survives merges.
- **Reusing `update_on_demand_view` vs. a bespoke driver.** Reusing it brings bucket planning,
  unit growth, the byte cap, overlap-race handling and promotion of small open-edge partitions,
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
- `mkdocs/docs/admin/materialized-views.md`: list the `blocks` per-process instance among the
  JIT views and explain that it backs the other per-process views.
- The query-guide page that lists the `view_instance` view sets: add `blocks`.
- `view_factory.rs` module docs: `## blocks` section.

## Testing Strategy

No-DB unit tests in `rust/analytics/tests/process_blocks_view_tests.rs`:

- `global_blocks_count`:
  - sums only global `blocks` partitions under the current schema;
  - ignores other views, other instances and old schema hashes;
  - uses Aligned intersection: a partition touching the range edge from outside is excluded, a
    straddling one counts whole;
  - returns 0 with no partitions.
- `process_blocks_file_schema_hash` starts with `blocks_file_schema_hash()` and differs from it.
- `BlocksViewMaker`: `global` returns the global view, a UUID returns an instance whose view set
  is `blocks` and whose instance id is that UUID, and a non-UUID is an error.
- `ProcessBlocksView::get_update_group()` is `None`, and its schema equals `blocks_view_schema()`.
- `SnapshotScope::Views` filtering, if factored as a pure function over fetched rows.
- `judge_unit` with a probe equal to the summed global counts reports covered, and reports stale
  after a source count changes. This pins that the instance's verdicts follow the global count
  rather than the per-process row count.

Live-DB regression test `rust/analytics/tests/process_blocks_refresh_db_test.rs` (`#[ignore]`).
It pins the bug from the wild that this issue reports: every refresh rescanned the global view.

1. Seed a process with blocks across several minutes and materialize the global `blocks`.
2. Run `ProcessBlocksView::jit_update` twice.
3. Assert the second run rewrites no instance partition, by comparing the
   `(begin, end, updated)` rows.
4. Add a block and re-materialize that global minute.
5. Assert only the instance bucket containing that minute is rewritten, and that its rows include
   the new block.

A fake store cannot reproduce the partition-count bookkeeping between the daemon writer and the
instance writer.

`jit_process_batch_db_test.rs` keeps asserting that the batched specs match fetch-and-group, now
over the instance.

## Manual Verification

Not automated, because it checks end-to-end query timing and logs against running services.

1. Run `python3 local_test_env/ai_scripts/start_services.py`, then run a test app that emits
   metrics for a few minutes.
2. Run `micromegas-query "SELECT count(*) FROM view_instance('measures', '<pid>')" --begin 1h`
   twice. Expected: in `/tmp/analytics.log`, the second run writes no `blocks` instance
   partition except at the open edge.
3. Run `micromegas-query "SELECT \"streams.tags\", count(*) FROM view_instance('blocks', '<pid>') GROUP BY 1" --begin 1h`.
   Expected: per-tag block counts for that process only.
