# Upgrade DataFusion to 56 Plan

**GitHub Issue**: https://github.com/madesroches/micromegas/issues/1812

## Overview
Bump `datafusion` from 55.1 to 56.0, `arrow`/`arrow-flight`/`arrow-ipc`/`parquet` from 59.2 to
60.2 and `object_store` from 0.13 to 0.14, in both the main `rust/` workspace and the excluded
`rust/datafusion-wasm` tree. Then fix the API breakage and the one behavior change that reaches
production code, and verify that the SQL surface (views, UDFs/UDTFs) is unchanged. A throwaway
compile-and-test spike against the new versions was run while writing this plan, so every
breakage below was actually seen, not guessed from the changelog.

## Current State
- `rust/Cargo.toml:36-38,53,72,79` declare `arrow`/`arrow-flight`/`arrow-ipc` `59.2`,
  `datafusion = "55.1"`, `object_store = "0.13"` and `parquet = "59.2"`. The lockfile resolves
  datafusion 55.2.0, arrow 59.3.0, parquet 59.3.3, object_store 0.13.2 and sqlparser 0.62.0.
- `rust/datafusion-wasm/Cargo.toml` (its own workspace and `Cargo.lock`) pins `arrow = "59.2"` and
  `datafusion = "55.1"`. `build/check_wasm_deps.py` fails CI if a dependency name shared with the
  main workspace has a different version string.
- crates.io: `datafusion 56.0.0` requires `arrow`/`arrow-schema`/`parquet` `^60.1.0`,
  `object_store ^0.14.2` and `sqlparser ^0.63.0`. The newest releases are arrow/parquet 60.2.0 and
  object_store 0.14.3.
- **jsonb**: the workspace pins `jsonb = "0.5.5"` (locked to 0.5.6). jsonb has no arrow or
  datafusion dependency (checked for 0.5.5 and 0.6.0), so it is compatible as is and is not part
  of this bump.
- Upstream upgrade guide: `docs/source/library-user-guide/upgrading/56.0.0.md` at tag `56.0.0`
  in apache/datafusion.

### Breakage seen in the spike
1. **arrow-flight**: the `flight-sql-experimental` feature no longer exists. It is now
   `flight-sql` (`rust/Cargo.toml:37`).
2. **object_store 0.14**: `GetResult` gained a required `extensions: Extensions` field, so the
   struct literals at `rust/object-cache/src/client.rs:734,856`,
   `rust/object-cache/src/l1_store.rs:168` and `rust/object-cache/tests/range_cache_tests.rs:1169`
   no longer compile.
3. **`TableProvider::scan`**: `projection` changed from `Option<&Vec<usize>>` to
   `Option<&[usize]>`. That affects 25 signatures across `datafusion-extensions`, `analytics`,
   `public` and the analytics tests. Most are a type change only. The
   `projection.cloned()` calls at `rust/analytics/src/lakehouse/partitioned_execution_plan.rs:423,471`
   and `rust/analytics/tests/ordered_aggregation_spike_tests.rs:116` become
   `projection.map(<[usize]>::to_vec)`. `rust/analytics/tests/scan_cost_tests.rs:117` becomes
   `projection.as_deref()`, and `rust/analytics/tests/expand_histogram_tests.rs:234` needs
   `Some(&[1])` (clippy `useless_vec`).
4. **arrow-flight `batches_to_flight_data`** takes an iterator of `&RecordBatch`:
   `rust/public/tests/large_message_tests.rs:76` passes `[&batch]` instead of `vec![batch]`.
5. **Plan display**: aggregates now print `group_clustering_mode=Full` /
   `group_clustering_mode=Partial(..)` instead of `ordering_mode=Sorted` /
   `ordering_mode=PartiallySorted(..)` (upstream "Aggregate group-clustering APIs"). The plans
   are unchanged and still stream, but the string assertions in
   `rust/analytics/tests/ordered_aggregation_spike_tests.rs`,
   `rust/analytics/tests/log_stats_ordering_tests.rs` and
   `rust/analytics/tests/sql_batch_view_merge_ordering_tests.rs` fail (11 tests).
6. **Behavior change, contradictory-range folding** (upstream apache/datafusion 26132, "simplify
   contradictory ranges across AND/OR predicates"). View-definition validation
   (`rust/analytics/src/lakehouse/view_definition.rs:670-674`) plans the extract query over the
   degenerate range `TimeRange::new(now, now)`, so the extract's
   `insert_time >= '{begin}' AND insert_time < '{end}'` becomes `x >= c AND x < c`. DataFusion 56
   folds that to an empty relation, and the whole physical plan, the applied `DataFrame::sort`
   included, becomes a bare `EmptyExec` with no declared output ordering.
   `assert_ordering_satisfied` (`rust/analytics/src/lakehouse/partitioned_execution_plan.rs:272`)
   then rejects it, so validation of **every** view declaring `merge_sort_order` fails. That
   includes the seeded `log_stats` definition (`view_definition_validation_tests::seeded_log_stats_definition_passes_validation`)
   and any `CREATE MATERIALIZED VIEW ... merge_sort_order` from users. This one reaches
   production: without a fix, users could no longer create or alter sorted materialized views.
7. **cargo-deny duplicates**: new duplicate versions of `atoi` (arrow-cast), `lock_api`,
   `parking_lot`, `parking_lot_core` (datafusion 56), `nix`, `spin` (object_store 0.14),
   `zstd` and `zstd-safe` (arrow-ipc 60). `wasm-streams` is no longer duplicated, so its skip
   entry becomes `unnecessary-skip`, and `reqwest` 0.12 is now pulled in only by `oauth2`
   (object_store 0.14 is on 0.13).
8. **Stale comments**: `rust/analytics/src/lakehouse/log_stats_view.rs:30-31` (`InputOrderMode`,
   `PartiallySorted`) and `rust/analytics/src/lakehouse/sql_batch_view.rs:201` (`PartiallySorted`)
   name the renamed concepts.

Upgrade-guide items checked and found not to apply: the MSRV of 1.95 (the pinned toolchain is
newer), deprecated `supports_limit_pushdown` (not overridden here), `date_bin` rejecting
non-positive strides (every in-tree stride is positive), `map_extract`/`element_at`,
`floor`/`ceil`, `DescribeTable`, the statistics-provider deprecations and session time zones for
mixed timestamp operations (every in-tree timestamp is UTC-tagged). With the fixes above applied,
the workspace builds, clippy passes with `-D warnings`, the `analytics` test suite passes and
`datafusion-wasm` builds for `wasm32-unknown-unknown`.

## Design
A dependency bump plus mechanical API fixes. The only non-mechanical change is item 6.

**Validation range and empty extracts (item 6).** `assert_ordering_satisfied` stays as it is.
Instead, `validate_view_definition` (`view_definition.rs:579-590,674`) plans against a
non-degenerate range, `[now, now + 1s)`, for the `{begin}`/`{end}` substitution of both the
extract and count queries and for the `plan_sorted_extract` insert range. An ordinary
`insert_time >= '{begin}' AND insert_time < '{end}'` filter then no longer folds, so the sort
check sees the real plan. Validation still only plans and never executes, and the offline
validation tests pass with the wider range (checked in the spike).

Once the range is non-degenerate, an extract that the optimizer still reduces to an empty relation
is the author's own doing (contradictory filters), and the view could never materialize a row.
Validation rejects it. Right after planning `extract_df`, check the optimized logical plan for
every view, whether or not it declares `merge_sort_order`:

```rust
if let LogicalPlan::EmptyRelation(empty) = extract_df.clone().into_optimized_plan()?
    && !empty.produce_one_row
{
    anyhow::bail!(
        "'{}': extract_query always returns no rows (its filters are contradictory)",
        def.view_set_name
    );
}
```

This runs the logical optimizer only. It doesn't plan physically, so it triggers no scans.

The SQL surface is unchanged. No view schema, UDF or UDTF signature is touched. `SCHEMA_VERSION`
and `partition_format_version` stay as they are: the arrow 59→60 crossing keeps the existing
parquet footer readable. Commit 084df5535 (the DataFusion 55.1 / arrow 59 bump) is the precedent
for leaving `partition_format_version` unchanged. The `partition_metadata` tests cover the
metadata load path only; the cross-version check is the procedure in Manual Verification.

## Implementation Steps
1. **Main workspace versions** (`rust/Cargo.toml`): `arrow`, `arrow-flight`, `arrow-ipc` and
   `parquet` to `"60.2"`, `datafusion = "56.0"`, `object_store = { version = "0.14.3", ... }` and
   `arrow-flight` features `["flight-sql"]`. Run `cargo update -p datafusion -p arrow -p parquet
   -p object_store -p arrow-flight -p arrow-ipc` from `rust/`.
2. **object_store `GetResult`**: add `extensions: Default::default()` to the four literals in
   item 2.
3. **`scan` projection**: change every `projection: Option<&Vec<usize>>` to `Option<&[usize]>`,
   including helpers such as `datafusion-extensions/src/jsonb/array_elements.rs:91` `empty_exec`
   and the four `partitioned_execution_plan.rs` helper functions. Apply the call-site fixes from
   item 3.
4. **Flight test**: `public/tests/large_message_tests.rs:76` per item 4.
5. **Validation range and empty extracts**: apply the Design change in
   `rust/analytics/src/lakehouse/view_definition.rs`, and update the "A zero-width range is
   enough" comment at line 580 (zero width now folds to empty). The seeded `log_stats` validation
   test pins the original failure end to end. Add a no-DB test in
   `rust/analytics/tests/view_definition_validation_tests.rs` (same `def`/`try_validate` helpers as
   its neighbors): an otherwise valid definition whose extract adds `AND level > 5 AND level < 3`
   is rejected with the "always returns no rows" error. In
   `rust/analytics/tests/log_stats_ordering_tests.rs`,
   `log_stats_extract_query_still_plans_through_the_sort_applying_helper` substitutes
   `{begin}`/`{end}` with the same instant and fails for the same reason. Substitute its existing
   one-hour `insert_range` instead.
6. **Plan-display assertions**: in the three test files from item 5, replace
   `ordering_mode=Sorted` with `group_clustering_mode=Full` and `ordering_mode=PartiallySorted`
   with `group_clustering_mode=Partial`, including their doc comments. Also reword the bare `Sorted`/`PartiallySorted` mentions in
   comments and assertion messages (e.g. `log_stats_ordering_tests.rs:150,157`,
   `ordered_aggregation_spike_tests.rs:145,313`) as `Full`/`Partial` group clustering. Also reword the doc comment at
   `ordered_aggregation_spike_tests.rs:4` so it no longer names a DataFusion version.
7. **Stale comments**: in the files from item 8, reword `InputOrderMode`/`PartiallySorted` as the
   aggregate's group-clustering mode degrading to partial.
8. **cargo-deny** (`rust/deny.toml` `bans.skip`): add `atoi`, `lock_api`, `nix`, `parking_lot`,
   `parking_lot_core`, `spin`, `zstd` and `zstd-safe` under a comment naming arrow 60 /
   object_store 0.14 / DataFusion 56 as the source. Remove `wasm-streams`, and narrow the
   `reqwest` comment to `oauth2` alone. Re-run `cargo deny check` for both trees and adjust if the
   wasm tree reports differently. In `rust/.cargo/audit.toml`, delete the `RUSTSEC-2026-0194` and
   `RUSTSEC-2026-0195` ignores (quick-xml 0.39.4 via object_store 0.13.2) and their comment block,
   since the bump resolves quick-xml 0.42.0. In both that file and
   `rust/datafusion-wasm/.cargo/audit.toml`, also remove the `RUSTSEC-2026-0542` (humantime 2.3.0)
   ignore and the humantime wording in its comment block, since humantime leaves both lockfiles
   with object_store 0.14. Then confirm `cargo audit` passes in both trees.
9. **datafusion-wasm** (`rust/datafusion-wasm/Cargo.toml`): `arrow = "60.2"`, `datafusion =
   "56.0"`, then `cargo update -p datafusion -p arrow` in that directory. Run
   `python3 build/check_wasm_deps.py` from the repo root. Regenerate the checked-in bindings
   (`python3 build.py` in `rust/datafusion-wasm/`) and confirm `python3 build.py --check` passes.
10. **CI mirror**: `cargo fmt`, `python3 build/rust_ci.py native` and `python3 build/rust_ci.py wasm`.
11. **`log_stats` schema-hash test**: in `rust/analytics/tests/log_stats_ordering_tests.rs`, add a
    no-DB test that builds `log_stats` offline (lazy `PgPool` plus in-memory object store, as the
    existing tests do) and asserts `get_file_schema_hash()` equals the bytes recorded on `main`
    before the bump (run the same test body on `main` to record them; precedent is the hash pin
    at `sql_view_test.rs:230-231`). The pinned value follows the pending decision on the arrow 60
    `Field` Hash change. That existing pin in `rust/analytics/tests/sql_view_test.rs` (a
    test-local view, `#[ignore]` live-DB, so CI won't catch drift) follows the same decision:
    unchanged if the old bytes are preserved, updated to the new bytes if the cutover is accepted.
12. **CHANGELOG** (handled by the `pr` stage): one `**Dependencies:**` bullet under `## Unreleased`
    naming the version moves and the validation fix for sorted materialized views. It also says
    that `CREATE MATERIALIZED VIEW` now rejects an extract query whose filters are contradictory
    (it could never produce a row), and otherwise states "No SQL changes". Add a **Minor breaking change** clause: the `arrow`, `arrow_flight`, `datafusion`
    and `object_store` re-exports in `rust/public/src/lib.rs` move major versions,
    `TableProvider::scan` implementations take `Option<&[usize]>`, and `GetResult` literals need
    the new `extensions` field (object_store 0.14).

## Files to Modify
- `rust/Cargo.toml`, `rust/Cargo.lock`, `rust/deny.toml`, `rust/.cargo/audit.toml`
- `rust/datafusion-wasm/Cargo.toml`, `rust/datafusion-wasm/Cargo.lock`,
  `rust/datafusion-wasm/.cargo/audit.toml`
- `analytics-web-app/src/lib/datafusion-wasm/**` (regenerated, only if they drift)
- `rust/object-cache/src/client.rs`, `rust/object-cache/src/l1_store.rs`,
  `rust/object-cache/tests/range_cache_tests.rs`
- `rust/datafusion-extensions/src/histogram/expand.rs`,
  `rust/datafusion-extensions/src/jsonb/{array_elements,each}.rs`
- `rust/analytics/src/lakehouse/{partitioned_execution_plan, partitioned_table_provider,
  perfetto_trace_execution_plan, view_partitions_table_function, process_spans_table_function,
  parse_block_table_function, list_view_set_definitions_table_function, materialized_view,
  list_audience_grants_table_function, check_view_merge_table_function, list_view_sets_table_function,
  list_partitions_table_function, list_query_denials_table_function, log_stats_view, sql_batch_view,
  view_definition}.rs`,
  `rust/analytics/src/dfext/log_stream_table_provider.rs`
- `rust/public/src/servers/deployment_notes_table_function.rs`
- Tests: `rust/analytics/tests/{ordered_aggregation_spike_tests, limit_pushdown_tests,
  scan_cost_tests, expand_histogram_tests, log_stats_ordering_tests,
  sql_batch_view_merge_ordering_tests, view_definition_validation_tests, sql_view_test}.rs`,
  `rust/public/tests/large_message_tests.rs`
- `CHANGELOG.md`

## Documentation
No mkdocs page names DataFusion internals or the aggregate display strings. The README's
"DataFusion 55.2" mention is in the v0.32.0 release notes, which are historical and stay as they
are. CHANGELOG entry per step 12.

## Testing Strategy
- `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` (main tree).
  The existing ordered-aggregation, log_stats ordering and sorted-merge plan tests keep the
  streaming-plan guarantees pinned under the new display strings.
- Plus the tests added in steps 5 and 11 and the CI mirror in step 10.
  `seeded_log_stats_definition_passes_validation` reproduces the real breakage.
- Cross-version partition readability against a live stack: see Manual Verification.

## Manual Verification
Needs a live stack with partitions written by the pre-bump build, so it is not automated. It only checks that the old partitions are still readable.
1. On `main` (pre-bump build), start the stack: `python3 local_test_env/ai_scripts/start_services.py`.
2. Let the services run so self-telemetry is ingested and the daemon materializes `log_stats`.
3. Stop services with `python3 local_test_env/ai_scripts/stop_services.py`. It only kills the
   processes and removes `/tmp` logs; it does not touch Postgres or object storage, so do not
   wipe either.
4. Check out the bumped branch and restart with `start_services.py`.
5. Query the old partitions: `micromegas-query "SELECT * FROM blocks LIMIT 5"`,
   `micromegas-query "SELECT time, level, msg FROM log_entries LIMIT 10" --begin 24h`. Optionally
   re-run `test_blocks_query` and `python/micromegas/tests/test_ddl_materialized_view.py` as a
   new-build DDL check only.
Expected: all queries succeed with no parquet footer or metadata errors in `/tmp/analytics.log`.
`log_stats` hash stability is covered by step 11.

## Decisions
- User decision: don't accept a DDL whose extract is trivially empty. Fix item 6 by giving validation a non-degenerate range rather than exempting `EmptyExec` from `assert_ordering_satisfied`, and reject (not just warn) an extract that still optimizes to an empty relation.
- Pin arrow/parquet `60.2` and object_store `0.14.3`, the resolved versions, not the `60.1` / `0.14.2` floors.

## Open Questions
- arrow-schema 60 changed `impl Hash for Field`, so `SqlBatchView` and `export_log_view`
  `file_schema_hash` values (`sql_batch_view.rs:332`, `export_log_view.rs:208`) change under the
  bump, and partition lookup filters on the exact hash. Do we (a) accept the change and document a
  one-time cutover in the CHANGELOG (old `log_stats` and user materialized-view partitions drop out
  until admins run `retire_incompatible_partitions` and backfill with `materialize_partitions`), or
  (b) add a version-stable schema-hash helper that reproduces the arrow-59 bytes? The code can't
  settle it: there is no version-stable hasher and no precedent for a dependency-driven hash
  change. The Design paragraph's claim that existing partitions stay usable depends on the answer,
  as does step 11's pinned value.
