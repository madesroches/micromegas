# On-Demand View Freshness Probe Cost Plan

**Issue**: https://github.com/madesroches/micromegas/issues/1856

## Overview

A repeat read of an on-demand view over a dense built-in source (`measures`, `log_entries`) spends
almost all of its time in freshness probes: 60 one-minute buckets over a 1 h range take about a
minute, against 1–5 s for the equivalent direct query. Two things combine: the probes run one at a
time, and once the daemon merges an hour of source data, each one-minute `count_src_query` reads
the `insert_time` column of every row of that minute out of the hourly file.

This plan lets a view's `count_src_query` count source *partition rows* instead of source rows,
through a new table function, `view_partitions_for_insert_range`, served from the probe's snapshot.
Such a count reads no parquet. It is not additive across partitions (a source partition
straddling two buckets counts whole in each), so the judge and promotion learn to handle
non-additive counts. The probes also run concurrently, with a bound.

## Current State

- `rust/analytics/src/lakehouse/on_demand_jit.rs`
  - `update_on_demand_view` (l. 835) settles the units, snapshots the sources once
    (`snapshot_sources`, l. 446), then loops over the units (l. 872): `probe_unit`, and for a
    stale unit `plan_stale_unit` + `write_unit_locked`, with `resolve_conflict` on a lost race.
    Every probe is awaited before the next one starts. It ends with `promotion_targets` +
    `promote_closed_buckets`.
  - `plan_units` (l. 83) grows each planned bucket to contain every row it intersects, so a unit
    can hold several rows: leaves of a byte-cap split (`plan_stale_unit`, l. 316,
    `StaleUnitPlan::Replace`), or finer rows written by earlier, shorter queries. Above the byte
    cap a unit stays multi-row for good.
  - `probe_unit` (l. 495) calls `view.make_batch_partition_spec(lakehouse, cache, unit.range)`,
    which runs the count, and judges the unit with `judge_unit` (l. 157): `Covered` when the
    rows' summed `source_data_hash` equals the count, or the rows tile the unit (`tiles`, l. 139)
    and were written within `FRESHNESS_WINDOW`.
  - `decide_locked` (l. 224) re-judges under the refresh lock with `judge_unit` and the probe's
    count; `resolve_conflict` is the second `probe_unit` caller.
  - `promotion_targets` / `split_promotion` (l. 341) pick covered closed units (or finer children
    under the cap) to merge.
- `rust/analytics/src/lakehouse/jit_promotion.rs`: `PromotionTarget { bucket, inputs }` (l. 28);
  `promote_one` re-reads the rows under a lock and calls `create_merged_partition` over their hull.
- `rust/analytics/src/lakehouse/merge.rs`: `create_merged_partition` sets the merged
  partition's `source_data_hash` to the sum of its inputs' (`partition_set_stats`, l. 369, whose
  comment already notes the view should own the merged hash). Its other caller is
  `batch_update.rs:216` (daemon merges).
- `rust/analytics/src/lakehouse/sql_batch_view.rs`: `make_batch_partition_spec` (l. 280) builds a
  `SessionRange::Snapshot` session over `cache.filter_insert_range(range)`, substitutes
  `{begin}`/`{end}` into `count_src_query`, and runs it (`fetch_sql_partition_spec`). On-demand
  views use `SnapshotScope::AllViews` (l. 356).
- `rust/analytics/src/lakehouse/query.rs`: `register_lakehouse_functions` (l. 143) registers
  `view_instance` with the session's `part_provider` and `list_partitions` with the DB pool only
  (`list_partitions` always queries live Postgres, unfiltered).
- `rust/analytics/src/lakehouse/partition_cache.rs`: `QueryPartitionProvider::fetch` filters by
  *insert* time in `PartitionCache` (l. 329) but by *event* time in `LivePartitionProvider`
  (l. 387).
- Precedent: `ProcessBlocksView` (`process_blocks_view.rs:89`, `global_blocks_count`) already
  judges freshness from a sum over source partition metadata, straddling partitions counted
  whole, and sidesteps the non-additivity by passing an infinite byte cap so a unit is never
  split (l. 215).

### Measurements (production deployment, today)

Hourly merged global partitions: `measures` ≈ 260 M rows / 2.4 GB, `log_entries` ≈ 38 M rows /
1 GB. `EXPLAIN ANALYZE` of a one-minute `insert_time` count inside a merged hour:

| source | row groups matched | bytes scanned | scan time |
|---|---|---|---|
| `measures` | 32 of 5.67 K | 26 MB | 1.7–1.8 s |
| `log_entries` | 5 of 846 | 5 MB | ~2 s (first run: 9.4 s opening the footer) |

Row-group pruning on `insert_time` already works. The remaining cost is reading the
`insert_time` column of the minute's own rows (4.3 M for `measures`), which an exact count over
a merged file cannot avoid.

## Design

### `view_partitions_for_insert_range`

```sql
SELECT COALESCE(SUM(num_rows), 0) AS count
FROM view_partitions_for_insert_range('log_entries', 'global', '{begin}', '{end}')
```

`view_partitions_for_insert_range(view_set_name, view_instance_id, begin, end)` returns the
partitions of that view instance, under its current file schema, whose insert range overlaps
`[begin, end)`, each whole. Columns are those of `list_partitions()` without
`partition_format_version`. The rows come from the
session's partition provider: in a probe's count session that is the snapshot the extract reads,
so the count is consistent with the extract and runs no Postgres query; in a user session it is
the live provider.

- New file `view_partitions_table_function.rs`, registered in `register_lakehouse_functions`
  next to `view_instance`, with `part_provider`, `view_factory` (for the instance's current file
  schema hash) and the call's `AudienceGuard`. The view is resolved in `call_with_args`, like
  `view_instance` (`view_instance_table_function.rs`), but with this function's own rule:
  `view_factory.get_global_view(name)`
  when the id is `'global'` (which also covers DDL and daemon-updated SQL view sets and the
  built-in globals), `plan_err!` on `None`; `make_view(name, id)` for a UUID id, its error mapped
  to `DataFusionError::Plan`. An unknown view set name therefore fails to plan, so DDL validation
  rejects it instead of letting it count 0 forever. Partition metadata
  has no per-row filter, so the audience rule is `list_partitions`' rather than
  `view_instance`'s: `'global'` is returned only when `global_rows_visible(view_set_name)`, a UUID
  instance only when it is in `readable_ids`, and the result is empty when
  denied. Do not reuse `view_instance`'s `authorize_view_instance`: it would leak `'global'`
  partition rows to scoped callers. Probe sessions run as maintenance (`ReadScope::All`) and are
  unaffected. Like `list_partitions`, `scan` keeps only the id-kind check
  (`IdKind::ProcessOrStream`), the audience check and the (async) provider call, with an empty
  result for an instance id that is neither a UUID nor `'global'`.
- `begin`/`end` are parsed with `crate::dfext::expressions::exp_to_timestamp`, which accepts RFC 3339 strings or timestamps. `SUM` over `Int64` is `Int64`, and `COALESCE(..., 0)` keeps
  an empty range at 0 (a bare `SUM` is NULL there and `fetch_sql_partition_spec` reads the value
  without a null check), so the `count` column passes `check_count_query_schema`, and the `{begin}`/`{end}` rule still holds.
- `QueryPartitionProvider` gains `fetch_insert_range(view_set_name, view_instance_id,
  insert_range, file_schema_hash)`, since `fetch`'s range means event time in the live provider:
  `PartitionCache` filters its partitions (as `fetch` does today, with the same bail when the
  range is wider than the cache), `LivePartitionProvider` runs
  `begin_insert_time < $end AND end_insert_time > $begin` with the view, instance and schema
  filters, `NullPartitionProvider` returns nothing. The two test providers in
  `rust/analytics/tests/session_range_tests.rs` implement it too.
- It is left unbanned from stored scans, like `list_partitions`: its arguments are literals after
  `{begin}`/`{end}` substitution, and in count and extract queries (which run as maintenance) its
  rows do not depend on the caller. A merge query calling it is planned in the reader's own
  session and sees only the rows that reader may see.

What a partition count detects: a source partition added (late data), removed (retention) or
rewritten with a different `num_rows`, and a source rebuilt under a new schema. It also flags a
source merge that produces a partition wider than the bucket: the bucket's count jumps to the
merged partition's rows, so the bucket is rewritten once out of the merged file and records the new value.

### Non-additive counts

Nothing declares or infers whether a view's count adds up across partitions: the probe's own
numbers tell. Take a unit whose current-schema rows tile it, with `Σ` the sum of their recorded
counts and `probed` the unit's fresh count. If nothing changed since the rows were written:

- a data count adds up, so `Σ == probed`;
- a partition count counts every source partition overlapping the unit at least once in `Σ`
  (the rows tile the unit) and exactly once in `probed`, so `Σ >= probed`, larger exactly when
  some source partition straddles a row boundary.

So `Σ == probed` is Covered as today, and `Σ < probed` means something was added that some row
has not seen: Stale. Only `Σ > probed` can be a non-additive count over unchanged sources, or
removed data (retention, a source rewrite with fewer rows); the per-row check below separates the
two. Late data, the common change for a data count, gives `Σ < probed` and never pays for it.

### Judge

`UnitVerdict` gains `CoveredPerRow`. Only `resolve_conflict` matches exhaustively; the
comparisons in `promotion_targets` (l. 395) and the update loop (l. 876) must treat it as covered
(e.g. `matches!`). `decide_locked` needs no change, since `judge_unit` never returns it.
`probe_unit` keeps its callers:

```text
spec = view.make_batch_partition_spec(unit.range)     // the unit count, as today
verdict = judge_unit(unit, rows, schema, probed, fresh_after)
if verdict == Stale && needs_per_row_check(unit, rows, schema, probed):
    for row in unit rows:                              // stops at the first mismatch
        c = view.make_batch_partition_spec(row range) count
        if c != hash_to_object_count(row.source_data_hash): return (spec, Stale)
    return (spec, CoveredPerRow)
return (spec, verdict)
```

`needs_per_row_check`, a `pub` pure function in `on_demand_jit.rs`: the unit has at least two rows,
all under the current file schema, they tile `unit.range` (`tiles`), and their summed recorded
count exceeds `probed`. A unit with a hole is stale, so it is rewritten once; on-demand writes
cover their whole bucket, so steady-state units tile.

Each per-row count opens a session, like the unit count. With a partition count it reads only
snapshot metadata; with a data count it only runs after data was removed, and stops at the first
row that lost some.

Metric: `on_demand_jit{outcome}` gains `covered_per_row`, recorded by `update_on_demand_view` in
place of `covered`; `resolve_conflict` records `conflict_dropped` for either covered verdict.

### Promotion

`PromotionTarget` gains `source_count: Option<i64>`, and `create_merged_partition` takes it:
`Some(n)` is written as the merged partition's `source_data_hash`, `None` keeps the sum of the
inputs. `batch_update.rs` and process JIT promotion pass `None`.

`promotion_candidates` (`jit_promotion.rs`) and `split_promotion` (`on_demand_jit.rs`) leave it
`None`; `update_on_demand_view` fills it afterwards. A pure `pub fn
promotion_count_ranges(units, verdicts, targets) -> Vec<Option<TimeRange>>` in `on_demand_jit.rs`
returns, for each target, the hull of its inputs (the range `promote_one` merges) only when the
target lies inside a `CoveredPerRow` unit's range (each target lies inside exactly one unit, since
`split_promotion` recurses only within `unit.range`), else `None`. `update_on_demand_view` runs the
async count per `Some` range, from `make_batch_partition_spec` over the initial probe snapshot,
kept as `probe_cache = cache.clone()` (an `Arc`) before the write pass, not over `cache`, which
`resolve_conflict` may replace with a wider snapshot the verdicts were not judged against. A unit covered by `Σ == probed` has no source partition straddling a row boundary, so the sum of any subset of its
rows inside a child bucket is that child's count too, so `None` is exact for such a unit. A `Covered` unit that `judge_unit` accepted despite `Σ != probed` (rows tile the unit and were written within `FRESHNESS_WINDOW`) gets `None` too, so a merge straddling it records the inflated sum and the next probe rewrites the unit once. `promote_one`
passes `target.source_count` to `create_merged_partition`. Without the count,
a merge of a `CoveredPerRow` unit would record an inflated sum and be rewritten on the next
probe, undoing the merge.

### Bounded concurrent probes

`update_on_demand_view` probes all units first, then writes the stale ones in order as today:

```text
probes = stream::iter(&units)
    .map(|unit| async { probe_unit(..., unit, &rows).await
        .map(|(spec, v)| (matches!(v, Stale).then_some(spec), v)) })   // Covered drops its spec
    .buffered(PROBE_CONCURRENCY)        // order preserved, first error aborts
    .try_collect()
for (unit, (spec, verdict)) in zip(units, probes):
    Covered -> record outcome
    Stale   -> plan_stale_unit + write_unit_locked (+ resolve_conflict) as today
```

`PROBE_CONCURRENCY = 8`, next to `FRESHNESS_WINDOW`. Covered units drop their spec, so only
stale specs (and their sessions) are held until written. Writes stay sequential: each holds a
connection and a refresh lock.

Behavior change: after a `resolve_conflict` widens the snapshot, later units used to be probed
against the widened snapshot; now every unit is probed against the initial one. Both are
consistent snapshots taken seconds apart, and `decide_locked` still guards the write.

### Expected effect

For a view whose count uses `view_partitions_for_insert_range`, a 1 h range of one-minute
buckets, refreshed every 60 s:

- Steady state: every closed bucket is covered from metadata, concurrently, with no parquet read;
  the two open-edge minutes are extracted as today. Expected ~1–2 s, against 27–115 s
  (`measures`) and 3.5–27 s (`log_entries`) today.
- Source minute merges (one-second partitions into one minute, ~95 s after the minute) keep the
  sum of a one-minute bucket unchanged.
- After the hourly source merge, each one-minute bucket overlapping the new hourly partition is
  rewritten once out of the merged file, sequentially. That read costs about what a counting read
  costs today; later reads are covered again.
- Switching an existing view's count to a partition count makes its existing partitions
  mismatch, so each bucket is rewritten once on its next read.
- Views that keep a data count gain only the concurrency (~8 s for the 1 h `measures` read).

## Implementation Steps

1. `partition_cache.rs`: `QueryPartitionProvider::fetch_insert_range` and its three
   implementations; the two test providers.
2. `view_partitions_table_function.rs` (new), `lakehouse/mod.rs`, `query.rs`: the table function
   and its registration (a `pub` constructor taking `(part_provider, view_factory,
   audience_guard)` and a `pub mod` in `lakehouse/mod.rs`, like `ListPartitionsTableFunction::new`,
   so the audience test can build it directly); update the `query.rs` comment (l. 152-154) listing the functions that
   share the call-level guard; in the `audience_guard.rs` module doc, after the
   five-entry-point paragraph, add a sentence that `list_partitions` and
   `view_partitions_for_insert_range` also take the call-level guard but only to omit rows
   (`global_rows_visible` / `readable_ids`), not as arg-addressed entry points, so the count
   stays five.
3. `jit_promotion.rs`, `merge.rs`, `batch_update.rs`: `PromotionTarget::source_count`, the
   `create_merged_partition` parameter, `promote_one` forwarding it.
4. `on_demand_jit.rs`: `UnitVerdict::CoveredPerRow`, `needs_per_row_check` and the per-row
   check in `probe_unit`, the `covered_per_row` outcome, `PROBE_CONCURRENCY` and the two-pass
   loop, `promotion_count_ranges` and the promotion counts it drives.
5. `CHANGELOG.md` (Unreleased): the SQL change is additive: new `view_partitions_for_insert_range`
   table function; per-row freshness and promotion counts
   for non-additive counts; concurrent probes; **Minor breaking change** clause for
   `QueryPartitionProvider::fetch_insert_range`, `UnitVerdict::CoveredPerRow`,
   `PromotionTarget::source_count` and the `create_merged_partition` signature.
6. Docs (below).

## Files to Modify

- `rust/analytics/src/lakehouse/partition_cache.rs`
- `rust/analytics/src/lakehouse/view_partitions_table_function.rs` (new)
- `rust/analytics/src/lakehouse/mod.rs`
- `rust/analytics/src/lakehouse/query.rs`
- `rust/analytics/src/lakehouse/audience_guard.rs`
- `rust/analytics/src/lakehouse/on_demand_jit.rs`
- `rust/analytics/src/lakehouse/jit_promotion.rs`
- `rust/analytics/src/lakehouse/merge.rs`
- `rust/analytics/src/lakehouse/batch_update.rs`
- `rust/analytics/tests/session_range_tests.rs`
- `rust/analytics/tests/audience_guard_tests.rs`
- `rust/analytics/tests/on_demand_jit_tests.rs`
- `mkdocs/docs/admin/materialized-views.md`
- `mkdocs/docs/admin/efficient-views.md`
- `mkdocs/docs/admin/authorization.md`
- `mkdocs/docs/admin/functions-reference.md`
- `mkdocs/docs/query-guide/functions-reference.md`
- `CHANGELOG.md`

## Trade-offs

- **Recording a fingerprint of the count's inputs next to each partition** (a new
  `lakehouse_partitions` column, refreshed when the count still matches): answers more buckets
  without a rewrite after a source merge, but needs a migration, a read-path `UPDATE`, and the
  count sources tracked by validation. A rewrite out of the merged file costs about what the
  count it avoids costs.
- **Computing the partition count in Rust for every view** instead of letting the author opt in:
  silently replaces counts that filter, and makes every view non-additive.
- **An infinite byte cap**, as `ProcessBlocksView` does: avoids non-additive split units without
  touching the judge, but gives up the byte cap that keeps on-demand extracts bounded.
- **Concurrency alone** cuts a repeat read to ~8 s and still pays the full scan on every refresh.
- **An in-process memo**: each `flight-sql-srv` replica would pay the cold probes separately and
  lose them on restart.

## Decisions

- Partition counts are opt-in, through the count query; data counts keep today's semantics and
  cost.
- A unit with a hole is stale under the per-row check; only odd leftovers pay a rewrite.
- Daemon-updated views may use partition counts, unchanged: `verify_overlapping_partitions`
  (`batch_update.rs:23`) merges only when the summed hashes match the range's count, so where a
  source partition straddles its partitions the daemon leaves the range unmerged at
  `source_partition_delta` granularity (each pass re-counts it); a merge that does run had a
  matching sum, so its summed hash is correct.
- Whether a count is additive is never declared or inferred from its SQL; the judge and
  promotion act on `Σ` against the fresh count.
- `ProcessBlocksView` keeps its infinite byte cap. The per-row check applies to it as to any
  view, so lowering that cap is possible later.
- A partition count names a daemon-updated or built-in view set, never an on-demand one: the
  latter is never refreshed by `snapshot_sources` and its partitions are reshaped per query rung,
  so the downstream would keep rewriting; an author obligation like the `update_group` one.
- `PROBE_CONCURRENCY = 8`, a tunable to revisit once probe latency is visible in production.
- `update_group` validation does not resolve the view set a partition count names; ordering it
  below the counting view is a documented author obligation.

## Documentation

- `mkdocs/docs/admin/materialized-views.md`, On-demand views:
  - **Partition sizes** bullet: a bucket is checked with `count_src_query`; a bucket made of
    finer partitions that tile it is also covered when each partition still matches its own
    count.
  - **Cost** bullet: replace "one count query per bucket ... a 7-day query is about 50 count
    queries" with: probes run up to 8 at a time; a count over source rows reads them on every
    query, a count over source partitions reads only metadata (next bullet).
  - **`count_src_query`** bullet: add the `view_partitions_for_insert_range` form as the cheap
    alternative, and what it implies: a straddling source partition counts whole, so the first
    read after the daemon merges a source hour rewrites each bucket narrower than the hour once;
    switching an existing view to it rewrites each bucket once. A daemon-updated view may use
    it too; where a source partition straddles its partitions, the daemon leaves the range
    unmerged at `source_partition_delta` granularity (each pass re-counts it). The view set a partition count names must sit in a lower
    `update_group` than a daemon-updated view that counts it, and must not be an on-demand view
    (author obligations, like the existing count-source rule); validation checks neither.
  - "Author obligations (not enforced, but easy to get wrong)" section (l. 239): add both
    obligations as bullets (the named view set in a lower `update_group`; never an on-demand
    view).
  - `count_src_query` row of the Options table (l. 67): it currently says a daemon-updated view
    must count a raw, insert_time-bearing source table (never the view's own extract source) and
    an on-demand view counts the table its extract reads; allow a partition count through
    `view_partitions_for_insert_range`, for daemon-updated views too. Also reword the opening
    "Counts the underlying source rows…" to "Counts the underlying source rows or source
    partitions…".
  - The bullet at l. 146 ("counts the rows of the tables the extract reads, not blocks"): reword
    its heading so it allows a partition count.
  - "What is checked at `CREATE` time" `update_group` rules (~l. 195-197) and the `update_group`
    row of the Options table (~l. 69): add a qualifier that a view set named in
    `view_partitions_for_insert_range` is not covered by those checks, pointing to the author
    obligations section.
- `mkdocs/docs/admin/efficient-views.md`: recommend the partition count for on-demand views over
  dense sources; l. 83 ("A daemon-updated view counts blocks...; an on-demand view counts the
  table its extract reads") must allow a partition count through
  `view_partitions_for_insert_range`, including for daemon-updated views.
- `mkdocs/docs/admin/authorization.md` (l. 199-218): add `view_partitions_for_insert_range` to
  the `list_partitions` sentence (rows silently omitted, same `'global'` rule); leave the "five
  arg-addressed functions" list and count unchanged.
- `mkdocs/docs/admin/functions-reference.md`: the new table function, next to the full
  `list_partitions` entry (l. 48); `mkdocs/docs/query-guide/functions-reference.md`: a stub link
  to it, as `list_partitions` has.

## Testing Strategy

Unit tests (no DB):
- `rust/analytics/tests/on_demand_jit_tests.rs`:
  - `needs_per_row_check`: true for two or more tiling current rows whose sum exceeds the
    probe; false when the sum equals or is below it, on a hole, an outdated schema, or a single
    row.
  - `promotion_targets` (via the `targets_for` helper, next to `promotion_targets_eligibility`):
    a `CoveredPerRow` unit is promoted like a `Covered` one.
  - `promotion_count_ranges`: `Covered` gives `None`, `CoveredPerRow` gives the inputs' hull, and
    split children map to their own unit.
- In `rust/analytics/tests/session_range_tests.rs` (it already imports `PartitionCache` and has
  `make_offline_lakehouse_context`):
  - Both test files build a `LogViewMaker`-backed `ViewFactory` (`LogViewMaker {}.make_view("global")`
    into `ViewFactory::new`, as `on_demand_jit_tests.rs` does) and partition fixtures
    (`PartitionCache::empty(range)` plus pushes onto `partitions`) carrying the `LogView`'s file
    schema hash, so the current-schema filter keeps them.
  - An unknown view set name fails to plan in `view_partitions_for_insert_range`.
  - `PartitionCache::fetch_insert_range`: overlap by insert time, view/instance/schema filtering,
  straddling partitions included whole.
  - The table function over a `PartitionCache` session: rows and `COALESCE(SUM(num_rows), 0)`
    for a range (0 on an empty range); current schema only.
- Audience gate, in `rust/analytics/tests/audience_guard_tests.rs` (reusing `unroutable_index()`
  and `audiences()`; `global_rows_visible` does no I/O): over a `PartitionCache` holding a
  `'global'` `log_entries` partition, with `AudienceGuard::new(audiences(&["team-alpha"]), false,
  vec![], unroutable_index())`, `view_partitions_for_insert_range('log_entries', 'global', ...)`
  returns no rows; with `lakehouse_admin = true`, or `log_entries` among the public view sets, it
  returns them; an id that is neither a UUID nor `'global'` returns nothing. `make_session_context`
  with a scoped caller needs the `processes`/`streams` global views, so the test builds the table
  function directly and registers it on a bare `SessionContext`, as the existing
  `MaterializedView` audience test does.

`LivePartitionProvider::fetch_insert_range` needs a real Postgres; per the project's testing
rule no live-DB test is added for a new feature. It is covered by the manual steps.

## Manual Verification

1. Locally (`python3 local_test_env/ai_scripts/start_services.py`), create an on-demand view over
   `log_entries` whose count is the `view_partitions_for_insert_range` form, and read it twice
   over the last 10 minutes. Expected: the second read reports covered outcomes for the closed
   buckets and runs no parquet scan in its probes.
2. Call `view_partitions_for_insert_range('log_entries', 'global', ...)` directly in a query and
   compare with the overlapping rows of `list_partitions()` under the current schema.
3. On a test environment with merged hourly partitions, read the last hour of an on-demand view
   over `measures` with a partition count, repeatedly. Expected: a few seconds per read, one
   slower read after each hourly merge, and `covered_per_row` for units over the byte cap.
