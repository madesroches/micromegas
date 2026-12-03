# Accept Utf8View Ownership Columns in View Definitions Plan

**GitHub Issue**: https://github.com/madesroches/micromegas/issues/1836

## Overview

A DDL materialized view whose `extract_query` projects `CAST(process_id AS VARCHAR) AS process_id`
is rejected at `CREATE` time with
`extract_query's 'process_id' column must be Utf8 or Dictionary(_, Utf8), got Utf8View`.
DataFusion maps SQL `VARCHAR` to `Utf8View`, so the most natural string cast is always rejected.
The row-level filter already casts any non-`Utf8` ownership column to `Utf8` before comparing it,
so `Utf8View` is safe to accept. This plan accepts it for both `audience` and `process_id`.

## Current State

- `rust/analytics/src/lakehouse/view_definition.rs:196` — `is_stringy` accepts only `Utf8` and
  `Dictionary(_, Utf8)`. `check_audience_reachable` (line 203) uses it for the `audience` column,
  then for the `process_id` column. Only the `audience` error carries an `arrow_cast` hint.
- `rust/analytics/src/lakehouse/ownership_rewrite.rs` — `predicate_for` is the consumer the
  check protects:
  - Column-filter branch (`audience_column_predicate`, line 235): the column is compared bare
    when it is `Utf8`, and wrapped in `cast(.., Utf8)` otherwise, so `Utf8View` gets cast.
  - Semi-join branch (process_id only, line ~385): `cast(outer_process_id, DataType::Utf8)` is
    applied no matter what type the column has, so `Utf8View` is handled.
- Arrow supports `Utf8View -> Utf8` casts, and DataFusion's pruning rewrites
  `cast(col) op lit` over min/max statistics for view types too. So no read-path change is
  needed.
- `micromegas-views plan` (`python/micromegas/micromegas/cli/views.py`, `cmd_plan`) only diffs
  text and runs `check_view_merge()`. That UDTF builds the `SqlBatchView` (and only when
  `merge_sort_order` is set) but never calls `validate_view_definition`. So a definition that
  `CREATE` would reject still shows up as `+ create`.
- Docs: `mkdocs/docs/admin/materialized-views.md:167` says the ownership column must be "of a
  string type". That is already accurate once `Utf8View` is accepted.

## Design

1. Widen `is_stringy` to accept `DataType::Utf8View` alongside `Utf8` and `Dictionary(_, Utf8)`.
   `Dictionary(_, Utf8View)` is not added: nothing natural produces it.
2. Update both error messages to name the accepted set (`Utf8, Utf8View, or Dictionary(_, Utf8)`).
   Give the `process_id` error a projection hint like the `audience` one has, e.g.
   `project it as e.g. CAST(process_id AS VARCHAR)`.
3. Update the `check_audience_reachable` comments, and add a short *why* comment on
   `is_stringy`: `Utf8View` is allowed because every `OwnershipRewrite` branch casts a
   non-`Utf8` ownership column to `Utf8`.

There is no change to the SQL surface. Already-accepted definitions are unaffected, and more
definitions become valid. There is no change to storage or `SCHEMA_VERSION`.

## Implementation Steps

1. `rust/analytics/src/lakehouse/view_definition.rs`: widen `is_stringy`, reword both errors, add
   the `process_id` hint.
2. `rust/analytics/tests/view_definition_validation_tests.rs`: add the regression tests below.
3. `rust/analytics/tests/ownership_rewrite_public_view_set_tests.rs`: give `ProcessIdOnlyView`
   a constructor that takes the `process_id` type (or add a `Utf8View` variant registered under
   its own view-set name). Add a test that a `Utf8View` `process_id` view plans and optimizes
   with the `LeftSemi Join` and `CAST(... AS Utf8)`. This shows the semi-join predicate
   optimizes cleanly for the newly accepted type.

## Files to Modify

- `rust/analytics/src/lakehouse/view_definition.rs`
- `rust/analytics/tests/view_definition_validation_tests.rs`
- `rust/analytics/tests/ownership_rewrite_public_view_set_tests.rs`

## Trade-offs

- **Accept `Utf8View`, or cast it to `Utf8` when the definition is built.** Casting at build
  time would mean rewriting the user's extract plan, and the stored schema would differ from what
  the query projects. Accepting it needs no rewrite, because the filter already casts.
- **Only add a hint to the error.** That leaves the most natural spelling broken for no reason
  once the predicate is known to handle it.
- **Make `plan` run the full server-side validation.** This is the issue's third suggestion. It
  needs a new admin UDTF that builds the validation factory exactly as the DDL executor does
  (`view_registry.build_from_rows` with this row's own name excluded, in
  `flight_sql_service_impl.rs`). That is a new SQL function, and a larger feature than this bug.
  Fixing the type check removes this particular false `+ create`, so a general dry-run is left
  for a follow-up.

## Decisions

## Documentation

No change is required: `materialized-views.md` already says "of a string type". `CHANGELOG.md`
gets an entry through the `pr` step.

## Testing Strategy

All tests run offline, with no live DB (`make_offline_lakehouse_context`). The validation check
is pure planning, so a unit test reproduces the bug that was seen in the wild exactly.

- Regression (issue 1836): a definition projecting `CAST(process_id AS VARCHAR) AS process_id`
  (with the matching merge query) is accepted by `try_validate`.
- A definition projecting `CAST(max(audience) AS VARCHAR) AS audience` is accepted.
- The existing wrong-type tests (`1 as audience`, etc.) still reject. Assert the `process_id`
  error text now carries the hint, using an integer-typed `process_id` definition.
- Ownership rewrite: the `Utf8View` `process_id` view plans with the cast semi-join (step 3).

## Open Questions

None.
