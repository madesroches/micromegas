# On-Demand View Freshness Probe Cost Plan

**Issue**: https://github.com/madesroches/micromegas/issues/1856

## Overview

A repeat read of an on-demand view over a dense built-in source (`measures`, `log_entries`) spends
almost all of its time in freshness probes: 60 one-minute buckets over a 1 h range take about a
minute, against 1–5 s for the equivalent direct query. Two things combine: the probes run one at a
time, and once the daemon merges an hour of source data, each one-minute `count_src_query` reads
the `insert_time` column of every row of that minute out of the hourly file.

This plan records, on each partition row, the summed `num_rows` of the source partitions its
count was taken over (`lakehouse_partitions.source_row_count`). A probe whose sources still add up
to that number is answered without running the count. When the sum changes but the count still
matches (a merge), the probe records the new sum, so the next read on any replica skips the
count. The remaining probes run concurrently, with a bound.

## Current State

- `rust/analytics/src/lakehouse/on_demand_jit.rs`
  - `update_on_demand_view` (l. 835) settles the units, snapshots the sources once
    (`snapshot_sources`, l. 446), then loops over the units (l. 872): `probe_unit`, and for a
    stale unit `plan_stale_unit` + `write_unit_locked`, with `resolve_conflict` on a lost race.
    Every probe is awaited before the next one starts.
  - `probe_unit` (l. 495) calls `view.make_batch_partition_spec(lakehouse, cache, unit.range)`,
    which runs the count, and judges the unit with `judge_unit` (l. 157): `Covered` when the
    rows' summed `source_data_hash` equals the count, or the rows tile the unit and were written
    within `FRESHNESS_WINDOW`.
  - `is_source_partition` (l. 250) and `source_bytes` (l. 263) already compute per-source
    metadata aggregates over a snapshot for the byte cap.
  - Its callers are `SqlBatchView::jit_update` (DDL on-demand views) and `ProcessBlocksView`
    (`process_blocks_view.rs:214`, whose count is a cheap Postgres query).
- `rust/analytics/src/lakehouse/sql_batch_view.rs`
  - `make_batch_partition_spec` (l. 280) selects the snapshot's partitions over the range
    (`filter_insert_range`), builds a `SessionRange::Snapshot` session over them, substitutes
    `{begin}`/`{end}` into `count_src_query`, and calls `fetch_sql_partition_spec`
    (`sql_partition_spec.rs:328`), which runs the count and returns a `SqlPartitionSpec`.
  - `get_file_schema_hash` (l. 332) hashes the output schema only. Redefining a view with the
    same schema keeps its partitions; `retire_partitions` is the way to force a rebuild.
- `rust/analytics/src/lakehouse/view_definition.rs`
  - `validate_view_definition` walks the extract, merge and count plans (l. 610). Scans of the
    extract plan are collected as `extract_sources` (the byte-cap source list); scans of the count
    plan are walked but discarded (l. 615).
- `rust/analytics/src/lakehouse/jit_partitions.rs`
  - `PartitionFreshnessRow` (l. 1089) and `fetch_freshness_candidates` (l. 1102) carry the
    columns the probe judges from.
- `rust/analytics/src/lakehouse/write_partition.rs`: `insert_partition_row` (via
  `insert_partition` / `insert_partitions_replacing`) writes `lakehouse_partitions` rows from `Partition`
  (`partition.rs:8`).
- `rust/analytics/src/lakehouse/migration.rs`: latest is `upgrade_v11_to_v12` (l. 670);
  `upgrade_v6_to_v7` (`sort_order`) is the precedent for a nullable column on
  `lakehouse_partitions`.

### Measurements (production deployment, today)

Hourly merged global partitions: `measures` ≈ 260 M rows / 2.4 GB, `log_entries` ≈ 38 M rows /
1 GB. `EXPLAIN ANALYZE` of a one-minute `insert_time` count inside a merged hour:

| source | row groups matched | bytes scanned | scan time |
|---|---|---|---|
| `measures` | 32 of 5.67 K | 26 MB | 1.7–1.8 s |
| `log_entries` | 5 of 846 | 5 MB | ~2 s (first run: 9.4 s opening the footer) |

Row-group pruning on `insert_time` already works. The remaining cost is reading the
`insert_time` column of the minute's own rows (4.3 M for `measures`), which an exact count over
a merged file cannot avoid. What makes it repeat on every read is that nothing records that the
inputs of the count have not changed.

## Design

### Source row count

`source_row_count(partitions, count_sources) -> Option<i64>`, a pure function in
`on_demand_jit.rs` next to `source_bytes`:
- `None` when `count_sources` is empty (the count reads no lakehouse view, so there is nothing
  to compare and the probe always counts).
- Otherwise the sum of `num_rows` over the partitions of `partitions` that belong to one of
  `count_sources` (`is_source_partition`). The caller passes the same selection the count
  session reads (`filter_insert_range(range)`), so a partition straddling the range counts whole.

Partitions of other views are left out: in an `AllViews` snapshot, process-scoped partitions
written by unrelated queries, and the view's own new partitions, would otherwise move the sum all
the time. A source rebuilt under a new file schema stops matching `is_source_partition` for the
old one, so the sum moves.

What it detects is what the count check detects today: rows added (late data, new blocks) or
removed (retention). Like `judge_unit`'s count equality, it does not detect a rewrite that keeps
the row count, nor a redefinition of the count query under an unchanged schema (the same as a
redefined extract query today). A merge keeps the rows, so the sum is unchanged when the merged
partitions lie within the unit; when the merged partition is wider than the unit, the sum grows
to the merged partition's rows and the probe counts once.

### Count sources

`validate_view_definition` collects the count plan's scans into `count_sources` instead of
discarding them, and returns them with the other two lists. `SqlBatchView` stores them next to
`extract_sources` (`with_on_demand_sources` takes them).

### Schema

`upgrade_v12_to_v13`: `ALTER TABLE lakehouse_partitions ADD COLUMN source_row_count BIGINT;`
(nullable). Existing rows are `NULL` and fall back to counting until their next refresh. The
column is not added to `list_partitions()`. No SQL surface change.

- `Partition` gains `source_row_count: Option<i64>`; `insert_partition_row` writes it. Reads in
  `partition_cache.rs` leave it `None`: only the probe consults it, through
  `PartitionFreshnessRow`.
- `PartitionFreshnessRow` gains `source_row_count: Option<i64>`, selected by
  `fetch_freshness_candidates`.

### Write

`View` gains `fn source_row_count(&self, cache: &PartitionCache, range: TimeRange) ->
Option<i64>`, defaulting to `None`. `SqlBatchView` implements it with the function above over
`cache.filter_insert_range(range)`. `make_batch_partition_spec` computes the same value from the
partitions it hands the count session and passes it to `SqlPartitionSpec`, which sets it on the
`Partition` returned by `SqlPartitionSpec::write_file`; on-demand JIT sets it there before
registration. The shared `Partition`
literal in `write_partition_file` (`write_partition.rs`) sets `source_row_count: None`.

Merged partitions (promotion, daemon merges) and other specs get `None`: the next probe of such
a unit counts once and records it.

### Probe

`probe_unit` becomes:

```text
src_rows = view.source_row_count(cache, unit.range)
if row_count_covers(unit, rows, file_schema_hash, src_rows):
    return (None, Covered)                 // no count query; records row_count_covered
spec = view.make_batch_partition_spec(...)  // runs the count
probed = spec count
verdict = judge_unit(unit, rows, ...)
if row_count_needs_refresh(unit, rows, file_schema_hash, src_rows, probed):
    refresh_source_row_count(pool, view_meta, row, src_rows)   // best effort
return (Some(spec), verdict)
```

Two pure functions in `on_demand_jit.rs`:
- `row_count_covers`: `src_rows` is `Some`, the unit has exactly one row, that row's range is
  the unit's range, its `file_schema_hash` is current, and its `source_row_count == src_rows`.
- `row_count_needs_refresh`: `src_rows` is `Some`, the same single-row, current-schema conditions, the row's count
  (`hash_to_object_count(source_data_hash)`) equals `probed`, and its `source_row_count` is not
  `src_rows`. Only count equality refreshes: a unit `Covered` by the `FRESHNESS_WINDOW` rule did
  not prove its count holds.

Units of several rows are left to counting: a probe counts the whole unit, so it cannot vouch
for each finer row's own count. Once promotion merges them, the unit is one row again.

`refresh_source_row_count` (in `jit_partitions.rs`, next to `fetch_freshness_candidates`) runs

```sql
UPDATE lakehouse_partitions SET source_row_count = $1
WHERE view_set_name = $2 AND view_instance_id = $3 AND file_schema_hash = $4
  AND begin_insert_time = $5 AND end_insert_time = $6 AND updated = $7
```

on a pooled connection. `updated` is not changed, so `rewritten_since` and the
`FRESHNESS_WINDOW` rule are unaffected. A concurrent rewrite gives the row a new `updated`,
and the statement touches nothing. A failure (read-only connection, transient error) is logged
with `warn!` and swallowed: the probe already has its verdict.

`decide_locked` is unchanged: under the lock it compares against the spec's count, and a unit
that reaches the lock was probed by counting, since a row-count hit is always `Covered`.

Metric: `on_demand_jit{outcome}` gains `row_count_covered`, recorded on a row-count hit (the
caller records `covered` only for a count-based cover, i.e. spec `Some`); a refresh is counted as
`row_count_refreshed`, only when the `UPDATE` succeeds.

`resolve_conflict` (`on_demand_jit.rs`, the second `probe_unit` caller) uses the same probe: a
row-count hit counts as `conflict_dropped`, and a Stale verdict always carries a spec.

### Bounded concurrent probes

`update_on_demand_view` probes all units first, then writes the stale ones in order as today:

```text
probes = stream::iter(&units)
    .map(|unit| probe_unit(..., unit, &rows))
    .buffered(PROBE_CONCURRENCY)        // order preserved, first error aborts
    .try_collect()
for (unit, (spec, verdict)) in zip(units, probes):
    Covered -> record outcome
    Stale   -> plan_stale_unit + write_unit_locked (+ resolve_conflict) as today
```

`PROBE_CONCURRENCY = 8`, next to `FRESHNESS_WINDOW`. Covered units drop their spec, so only
stale specs (and their sessions) are held until written. Writes stay sequential: each holds a
connection and a refresh lock, and on a repeat read nothing is stale.

Behavior change: after a `resolve_conflict` widens the snapshot, later units used to be probed
against the widened snapshot; now every unit is probed against the initial one. Both are
consistent snapshots taken seconds apart, and `decide_locked` still guards the write.

### Expected effect

- Buckets written after their source hour was merged: row-count hits from the first repeat
  read, on every replica.
- Buckets written before the merge, narrower than the merged partition (one-minute buckets in a
  merged hour): one counting read after it, which records the new sums; then hits everywhere.
- Buckets at least as wide as the merged partitions: the merge leaves their sum unchanged, so
  they keep hitting through it.
- Open-edge minutes, whose source partitions keep changing, still count, over small
  one-second and one-minute partitions.

Estimated on the production deployment for two on-demand views, one over `measures`, one over
`log_entries`, each with a plain `insert_time` count. The source is written as one-second
partitions, merged into one-minute partitions ~95 s after the minute and into hourly partitions
~16 min after the hour. The recorded counts of the existing buckets confirm that both merges
keep the row count exactly. Timings are wall clock from a client, and contention between 8
concurrent probes over the same merged file was not measured.

| read of a 1 h range, refreshed every 60 s | over `measures` | over `log_entries` |
|---|---|---|
| today, repeat read | 27–115 s | 3.5–27 s |
| plan, steady state | ~2–3 s | ~1–2 s |
| plan, first read after the hourly merge | ~10–15 s | ~3–5 s |

- Steady state: ~0.2–0.5 s of metadata, 58 hits with no query, and the two open-edge minutes
  counted (~0.5–1 s, concurrently) and extracted (~0.3–0.4 s each).
- After the hourly merge, ~44 buckets of the rolling window overlap the new hourly partition and
  count once each: 1.8–2.8 s per minute for `measures` (5.5 s with a cold footer), 0.5–0.9 s for
  `log_entries`, 8 at a time. Only the first reader on any replica pays it.
- The first read after deployment counts every bucket once, since existing rows have no
  recorded row count.
- Cold reads of a range never read before stay dominated by the sequential extracts and writes.

## Implementation Steps

1. `migration.rs`: `upgrade_v12_to_v13` adding the column; bump
   `LATEST_LAKEHOUSE_SCHEMA_VERSION`; wire it into `execute_lakehouse_migration`.
2. `partition.rs`, `write_partition.rs`, `jit_partitions.rs`: add the field to `Partition` and
   `PartitionFreshnessRow`, add the column and bind in `insert_partition_row`, set
   `source_row_count: None` in the shared `Partition` literal in `write_partition_file`, select
   it in `fetch_freshness_candidates`, add `refresh_source_row_count`; fix every construction
   site the compiler reports (`None`).
3. `view_definition.rs`, `view_registry.rs`, `sql_batch_view.rs`: collect and store
   `count_sources`.
4. `on_demand_jit.rs`: `source_row_count` next to `source_bytes`.
5. `view.rs`: `View::source_row_count` with a `None` default; implement it in `SqlBatchView`;
   pass the value into `SqlPartitionSpec` (`sql_partition_spec.rs`), including its callers
   `SqlPartitionSpec::new` (`process_blocks_view.rs`) and `fetch_sql_partition_spec`
   (`export_log_view.rs`); on-demand JIT sets it on
   the `Partition` returned by `SqlPartitionSpec::write_file` before registration.
6. `on_demand_jit.rs`: `row_count_covers`, `row_count_needs_refresh`, the new `probe_unit`
   (returns `Option<spec>`; used by `resolve_conflict` too), `PROBE_CONCURRENCY` and the
   two-pass loop.
7. `CHANGELOG.md` (Lakehouse): lakehouse schema v13, no SQL changes, **Minor breaking change**
   clause for the new `Partition` / `PartitionFreshnessRow` fields, `View::source_row_count`,
   the changed `SqlPartitionSpec` constructor and the `SqlPartitionSpec::new` /
   `fetch_sql_partition_spec` signatures, the extra list returned by `validate_view_definition` and taken by `with_on_demand_sources`.
8. Docs (below).

## Files to Modify

- `rust/analytics/src/lakehouse/migration.rs`
- `rust/analytics/src/lakehouse/partition.rs`
- `rust/analytics/src/lakehouse/write_partition.rs`
- `rust/analytics/src/lakehouse/jit_partitions.rs`
- `rust/analytics/src/lakehouse/view.rs`
- `rust/analytics/src/lakehouse/view_definition.rs`
- `rust/analytics/src/lakehouse/view_registry.rs`
- `rust/analytics/src/lakehouse/sql_batch_view.rs`
- `rust/analytics/src/lakehouse/sql_partition_spec.rs`
- `rust/analytics/src/lakehouse/process_blocks_view.rs`
- `rust/analytics/src/lakehouse/export_log_view.rs`
- `rust/analytics/src/lakehouse/on_demand_jit.rs`
- other `Partition { .. }` construction sites the compiler reports
- `rust/analytics/tests/on_demand_jit_tests.rs`
- `rust/analytics/tests/view_definition_validation_tests.rs` (helper `try_validate_sources`
  destructures the return tuple and needs a third element)
- `mkdocs/docs/admin/materialized-views.md`
- `CHANGELOG.md`

## Trade-offs

- **Concurrency alone** cuts a repeat read to ~8 s and still pays the full scan on every
  refresh. The recorded row count removes the repeated work; concurrency bounds the cold read.
- **A separate memo table** (`fingerprint → count`): no read-path `UPDATE` of partition rows,
  but a new table, a retention sweep, and a lookup per probe. The column on the row needs none
  of those: it is read with the freshness rows the probe already fetches and is retired with its
  row.
- **An in-process memo**: each `flight-sql-srv` replica would pay the cold probes separately and
  lose them on restart.
- **Answering freshness from prorated `num_rows` instead of counting**: after the hourly merge
  the prorated share of the merged hour differs from the per-minute counts the buckets were
  written with, so every bucket of the hour would be re-extracted out of the merged file once.
  It also replaces the author's `count_src_query`, which may filter.
- **Skipping closed buckets by comparing `updated`**: the merge rewrites the sources after the
  buckets were written, so it never fires for the expensive hours, and it races with partitions
  inserted between the snapshot and the commit.
- **Sorting merged source partitions by `insert_time`**: pruning already selects only the
  minute's row groups.
- **A daemon-updated per-minute row-count view** that count queries read instead of the source:
  removes even the post-merge counting read, but needs every author to change their count query
  and a guarantee that counts are never written ahead of their rows. Kept as a possible follow-up.
- **Stale extracts out of merged hours** are out of scope: on a repeat read nothing is stale.

## Decisions

- Cross-replica efficiency is required, so the probe shortcut state lives in Postgres.
- The shortcut is a column on `lakehouse_partitions`, not a separate memo table.
- The recorded value is the summed `num_rows` of the count sources, not a hash: it detects the
  same changes the count check does, survives merges within the unit, and is readable.
- Only single-row units use or refresh it.
- Static tables registered by a `SessionConfigurator` are not counted: a count over a static
  table whose file is replaced in place keeps its old verdict until a count source changes.
  Accepted; count queries over static tables are not a pattern in use.
- `PROBE_CONCURRENCY = 8`, a tunable to revisit once probe latency is visible in production.

## Documentation

- `mkdocs/docs/admin/materialized-views.md`, On-demand views, **Cost** bullet: probes run up to 8
  at a time; each partition records the row count of the source partitions its count was taken
  over, and a bucket whose sources still hold that many rows is not counted again, on any
  replica. After the daemon merges a source hour, the first query over it counts each bucket
  narrower than the hour once more. Redefining a view's count query with an unchanged schema
  does not invalidate this; use `retire_partitions` to force a rebuild, as for the extract query.
  This replaces the bullet's current "one count query per bucket ... a 7-day query is about 50
  count queries" sentence rather than extending it.
- Same file, **Partition sizes** bullet: it says each bucket is checked with `count_src_query`
  and rewritten only when its count no longer matches. Update it: a single-row bucket whose
  recorded source row count still matches is covered without running the count.

## Testing Strategy

Unit tests (no DB), in `rust/analytics/tests/on_demand_jit_tests.rs` next to the `source_bytes` tests:
- `source_row_count`: the sum of `num_rows` of the count-source partitions; changes when a
  source partition is added, removed or has a different `num_rows`; unchanged when source
  partitions within the range are replaced by one merged partition of the same total;
  unaffected by partitions of other views (including the view itself) or of the source under
  another file schema; `None` with no count sources.
- `row_count_covers` / `row_count_needs_refresh`: hit on a matching single row; miss on
  `None` (either side), on a mismatch, on an outdated schema, on a row narrower than the unit,
  on two rows; refresh only on count equality with a different or missing recorded sum, never
  for a `FRESHNESS_WINDOW`-only cover.
- `validate_view_definition` returns the count query's scanned views as `count_sources` (extend
  the existing no-DB validation tests in
  `rust/analytics/tests/view_definition_validation_tests.rs`).

The migration, the `UPDATE` and the column round trip need a real Postgres; per the project's
testing rule no live-DB test is added for a new feature. They are covered by the manual steps.

## Manual Verification

Performance on dense sources and cross-replica behavior only show on a deployment with merged
hourly partitions and several query servers, which no unit test or local environment reproduces.

1. Locally (`python3 local_test_env/ai_scripts/start_services.py`), create an on-demand view with
   a plain `insert_time` count over `log_entries` and read it twice over the last 10 minutes.
   Expected: the second read reports `on_demand_jit{outcome="row_count_covered"}` for the
   closed buckets, and their `lakehouse_partitions.source_row_count` equals the `SUM(num_rows)`
   of the overlapping `log_entries` partitions in `list_partitions()`.
2. On a test environment with at least two `flight-sql-srv` replicas and an on-demand view over
   `measures`, read the last hour through replica A, then through replica B. Expected: B's
   `setup_ms` in the query audit log is a few hundred ms, not ~50 s.
3. After the daemon merges an hour, read it twice. Expected: the first read counts once per
   bucket (`row_count_refreshed`, roughly 10–15 s), the second only hits.

## Open Questions

- Should validation set `count_sources` empty (always count) when the count plan scans any provider that is not a `MaterializedView`, or should the static-tables Decision be widened to "scans of anything other than a materialized view are not tracked (accepted)"? `inspect_scan` records only `MaterializedView` providers, so table functions (`list_partitions`, `list_view_sets`, `parse_block`, `deployment_notes`) joined with a lakehouse view yield a non-empty `count_sources` that omits them, and the shortcut could report Covered after they change; the code can't settle which cost is acceptable.
