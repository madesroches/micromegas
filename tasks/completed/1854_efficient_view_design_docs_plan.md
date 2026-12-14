# Efficient Materialized View Design Docs Plan

**GitHub Issue**: https://github.com/madesroches/micromegas/issues/1854

## Overview

Add one admin docs page that tells a view author what makes a materialized view cheap to maintain
and to query: which merge strategy to pick, what the sort-merge costs in memory, how to choose the
sort columns and partition deltas, and what the extract side costs. Today these rules are spread
across `materialized-views.md`, `views-as-code.md` and the `check_view_merge()` reference, and they
cover correctness more than cost. The `merge_sort_order` row of the options table is also reworded,
because it reads as "always declare one". Docs only; no code changes.

## Current State

- `mkdocs/docs/admin/materialized-views.md` covers the DDL, the options table (the
  `merge_sort_order` row says "enabling a streaming k-way merge instead of a buffering sort"),
  on-demand views, `CREATE`-time checks and "Author obligations" (composable aggregates,
  `insert_time` filtering).
- `mkdocs/docs/admin/views-as-code.md:55-90` documents `plan`'s merge check and `--strict`.
- `mkdocs/docs/admin/functions-reference.md:721` documents `check_view_merge(ddl)`.
- Nav: `mkdocs/mkdocs.yml:172-173` lists "Materialized Views" then "View Sets as Code".

Behavior the new page describes, checked in code:

- **Two merge strategies** (`rust/analytics/src/lakehouse/merge.rs`, see
  `tasks/completed/1491_merge_scan_memory_plan.md` and
  `tasks/completed/1392_kway_merge_sorted_partitions_plan.md`). Without `merge_sort_order` the
  merge is a **concatenate**: every input partition in one file group, read by one sequential
  reader (`repartition_file_scans = false`). With `merge_sort_order` it is a **sort-merge**
  (`ScanOrdering::PerFile`, `merge.rs:349`): one ordered reader per input partition, collapsed by
  a `SortPreservingMergeExec`. The sort-merge applies only when every input partition certifies
  the sort order and at least one is non-empty; otherwise `SqlBatchView::merge_partitions` falls
  back to concatenate (`sql_batch_view.rs:413-420`), e.g. for partitions written before the option
  was added. In a daemon merge, a merge query that re-aggregates (`GROUP BY`) over unordered
  input plans a hash aggregate that holds every group; over the sort-merged input it streams.
- **Batch size** is 8,192 rows by default, configurable via the DataFusion settings
  (`datafusion.execution.batch_size`; see `mkdocs/docs/admin/flight-sql.md` and `maintenance.md`). Each of the k sort-merge streams holds at least one decoded batch; a partition with
  fewer rows than one batch is held whole.
- **Daemon merge ladder** (`rust/public/src/servers/maintenance.rs`, `EverySecondTask` /
  `EveryMinuteTask` / `EveryHourTask` / `EveryDayTask`; `rust/analytics/src/lakehouse/batch_update.rs:24-200`).
  Passes run at 1 s, 1 min, 1 h and 1 day widths. A pass whose width is above
  `source_partition_delta` (extract) or `merge_partition_delta` (merge) recurses into sub-ranges
  of that delta instead. A pass that finds up-to-date sub-partitions merges them; one that finds
  stale ones re-extracts from source. In steady state a daemon merge has k ≤ 60 (seconds →
  minute, minutes → hour) or k ≤ 24 (hours → day). Missed or failed passes leave finer partitions
  that the next wider pass merges directly (`create_merged_partition` merges every partition fully
  inside the slot regardless of width, `merge.rs:415-420`), so k can reach hundreds or thousands
  (up to 3,600 one-second partitions in an hour pass). The widest partition the daemon writes is
  the larger of the two deltas, capped by the 1-day pass.
- **Query path**: querying `<name>` runs `merge_partitions_query` over every partition the query
  range selects (`sql_batch_view.rs:377-400`), in the normal query session, not
  `make_merge_session_context` (`merge.rs:47-73`): `repartition_file_scans` stays on and the
  streaming settings forced in `plan_sorted_merge` (`merge.rs:116-127`) do not apply (see
  `flight-sql.md`), so a query gets no guaranteed streaming sort-merge even with
  `merge_sort_order`. More partitions in range means more files read and more concurrent readers;
  a small `merge_partition_delta` (e.g. `1 hour`) means a 7-day query reads 168+ partitions.
- **Update groups**: `run_update_groups` (`maintenance.rs:59`) fetches the overlapping partition
  list (`PartitionCache::fetch_overlapping_insert_range`) once per distinct group per pass. Each
  extra distinct group costs one more partition-list query on every pass, every second.
- **`count_src_query`**: daemon-updated views count a raw `insert_time`-bearing table
  (`blocks`); on-demand views count the table the extract reads (already in
  `materialized-views.md`).

## Design

### New page: `mkdocs/docs/admin/efficient-views.md`, titled "Designing Efficient Views"

Sections, in order. Each states the rule and the reason in a few sentences and links to the
existing reference text instead of repeating it.

1. **Choosing the merge strategy.** Concatenate (no `merge_sort_order`) vs. sort-merge. The
   concatenate path is the cheap one for a pass-through `SELECT * FROM {source}` merge, even over
   many GB: one reader, output is the inputs back to back. Declare `merge_sort_order` when the
   merge re-aggregates (`GROUP BY`), or when readers benefit from sorted output; without it an
   aggregate over unordered input holds every group in memory. Note the fallback: declaring the
   option does not guarantee a sort-merge if any input partition does not certify the order (e.g.
   partitions written before the option was added); the merge then concatenates.
2. **The cost of the sort-merge.** Peak memory ≈ k inputs × one batch × row width. Below 8,192
   rows per partition, "one batch" is the whole partition. Give a worked example (e.g. 60
   one-minute partitions of 5,000 rows × 2 KB rows ≈ 600 MB held, from a few MB on disk
   compressed — the implementer recomputes the numbers so they are consistent). Explain where k
   comes from: ≤ 60 or ≤ 24 for a steady-state daemon merge (the ladder above; missed or failed
   passes leave finer partitions that the next wider pass merges directly, so k can be far
   larger). The formula applies to daemon merges only; a query over the view is not guaranteed a
   streaming sort-merge, but its partition count (set by `merge_partition_delta`) still sets how
   many files and concurrent readers it uses. State the batch size as 8,192 rows by default, configurable via the DataFusion
   settings (link `maintenance.md`). Link the `MICROMEGAS_DATAFUSION_MEMORY_BUDGET_MB` row in
   [maintenance.md](maintenance.md), which already explains readers per strategy, instead of
   repeating it.
3. **Row width.** Use the issue's wording, as updated: row width multiplies the sort-merge's peak
   memory, so wide columns (dense histograms, large payloads like `msg`) show up as merge memory.
   It is a trade-off, not a rule to minimize columns: adding columns (parsed fields, scalar JSON
   fields promoted out of `jsonb`, pre-aggregated values) can make the view much cheaper to query
   than its source. Weigh what readers save against what each merge holds.
4. **Picking the sort columns.** Lead with the merge's `GROUP BY` keys and the columns readers
   filter on, in order. Merge aggregates must need no order beyond the declared one — link to the
   existing paragraph (under `### Describing a view`) via
   `materialized-views.md#describing-a-view` or `functions-reference.md#check_view_mergeddl`
   rather than restating it. Run
   `micromegas-views plan --strict` in CI (link `views-as-code.md`) or `check_view_merge()`.
5. **Sizing `source_partition_delta` and `merge_partition_delta`.** `source_partition_delta`
   is the widest insert-time range a single extract covers: lower it for high-volume sources.
   `merge_partition_delta` sets the widest partition the daemon writes (the larger of the two
   deltas, capped by the 1-day pass): larger means fewer partitions per query (fewer files and concurrent readers) at the cost
   of a bigger daemon merge; `1 day` suits low-volume aggregates, `1 hour` a high-volume view.
6. **Extract-side cost.** Filter the range on `insert_time` (link Author obligations for the
   chained-view exception) via
   `materialized-views.md#author-obligations-not-enforced-but-easy-to-get-wrong`. Daemon views count `blocks` in `count_src_query`; on-demand views
   count the extract's table (link On-demand views). Reuse an existing valid `update_group` (strictly greater than every view it reads) rather than inventing a new one: views
   can share a group, and each distinct group adds one partition-list fetch per daemon pass.
7. **Daemon-updated vs. on-demand.** Omit `update_group` when a view is read rarely or over
   narrow ranges, so nothing is materialized for ranges nobody reads and the reader pays instead;
   keep it daemon-updated when it is read often or feeds dashboards over long ranges.
   `max_jit_src_data` bounds one on-demand partition's source read. Link
   [On-demand views](materialized-views.md#on-demand-views) for the mechanics.

### Changes to `materialized-views.md`

- Options table, `merge_sort_order` row: "Comma-separated column list the merged output is sorted
  by. Switches the merge from a sequential concatenation to a k-way sort-merge, which a
  re-aggregating merge needs; see [Designing Efficient Views](efficient-views.md)".
- One sentence near the top of the page (after the intro) pointing to the new page for cost
  guidance.

### Nav

`mkdocs/mkdocs.yml`: add `- Designing Efficient Views: admin/efficient-views.md` right after
"Materialized Views".

## Implementation Steps

1. Write `mkdocs/docs/admin/efficient-views.md` with the sections above. Re-verify each
   behavioral claim against the files cited in Current State while writing; if the code
   disagrees, follow the code.
2. Reword the `merge_sort_order` options row and add the pointer sentence in
   `mkdocs/docs/admin/materialized-views.md`.
3. Add the nav entry in `mkdocs/mkdocs.yml`.
4. Add a `* **Docs:** ...` line under Unreleased in `CHANGELOG.md` (it may cite #1528).
5. Build the docs (`cd mkdocs && python build-docs.py`); the strict docs build fails on any broken
   link or anchor, so fix those.

## Files to Modify

- `mkdocs/docs/admin/efficient-views.md` (new)
- `mkdocs/docs/admin/materialized-views.md`
- `mkdocs/mkdocs.yml`
- `CHANGELOG.md`

## Trade-offs

- **New page vs. a section in `materialized-views.md`.** That page is already 278 lines of
  reference material. A separate guide keeps reference and advice apart and is easy to link from
  the options table. Chosen: new page.
- **No "narrow your view" section.** The issue originally proposed one; it was dropped because
  adding columns often makes a view cheaper to query. Row width is covered only as a merge-memory
  factor.

## Decisions

- AFK: Applied the review fix: the streaming sort-merge and peak ≈ k × batch × row-width claims are restricted to daemon merges; query time only claims more partitions in range means more files and concurrent readers (query session keeps `repartition_file_scans` on and lacks `plan_sorted_merge`'s forced settings).
- Implementation: The batch-size setting is linked to `flight-sql.md` (which documents `datafusion.execution.batch_size`); `maintenance.md` does not mention it, so it is linked only for the memory-budget row.

## Documentation

This plan is the documentation change. Per `CLAUDE.md`, no issue numbers or plan labels appear in
the new page; #1528 (dense histograms) may be cited only in the `CHANGELOG.md` entry.

## Testing Strategy

Docs only: no code paths change, so no unit tests. The strict docs build fails on any broken link
or anchor.

## Manual Verification

1. `cd mkdocs && python build-docs.py` — the strict build fails on any broken link or anchor, so
   it must pass. Not automated beyond the build because rendering is checked by eye.
2. Open the built `admin/efficient-views/` page and confirm the nav entry and the links to
   `materialized-views.md#on-demand-views`,
   `materialized-views.md#author-obligations-not-enforced-but-easy-to-get-wrong`,
   `materialized-views.md#describing-a-view`, `views-as-code.md` and
   `functions-reference.md#check_view_mergeddl` resolve.

## Open Questions

None.
