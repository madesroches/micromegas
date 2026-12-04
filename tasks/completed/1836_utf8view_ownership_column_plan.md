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
- Docs: `mkdocs/docs/admin/materialized-views.md:167` says the ownership column must be "of a
  string type". That is already accurate once `Utf8View` is accepted.

## Design

1. Widen `is_stringy` to accept `DataType::Utf8View` alongside `Utf8` and `Dictionary(_, Utf8)`.
   `Dictionary(_, Utf8View)` is not added: nothing natural produces it.
2. Update both error messages to name the accepted set (`Utf8, Utf8View, or Dictionary(_, Utf8)`).
   Give the `process_id` error a projection hint like the `audience` one has, e.g.
   `project it as e.g. CAST(process_id AS VARCHAR)`.
3. Add a short *why* comment on `is_stringy`: `Utf8View` is allowed because every `OwnershipRewrite` branch casts a
   non-`Utf8` ownership column to `Utf8`.
4. Reword the comment at `ownership_rewrite.rs:237-244`. It says every audience-carrying view's
   column is `Dictionary(Int32, Utf8)`, that the bare-column arm is "kept for a future view that
   carries plain `Utf8`", and explains pruning only through the dictionary-unwrap rule. DDL views
   can carry `Utf8` and now `Utf8View`, and `Utf8View` pruning works through the general
   string-to-string cast rule in `verify_support_type_for_prune`.

There is no change to the SQL surface. Already-accepted definitions are unaffected, and more
definitions become valid. There is no change to storage or `SCHEMA_VERSION`.

## Implementation Steps

1. `rust/analytics/src/lakehouse/view_definition.rs`: widen `is_stringy`, reword both errors, add
   the `process_id` hint and the `is_stringy` why-comment (Design 1-3).
2. `rust/analytics/src/lakehouse/ownership_rewrite.rs`: reword the type comment (Design 4).
3. `rust/analytics/tests/view_definition_validation_tests.rs`: add the regression tests below.
4. `rust/analytics/tests/ownership_rewrite_public_view_set_tests.rs`: generalize `ProcessIdOnlyView`
   into a view built from a view-set name and a schema, and register one more instance in
   `make_test_view_factory` with `Field::new("audience", DataType::Utf8View, false)`.
   Add a test that the injected cast is folded into a native `audience = Utf8View(...)`
   comparison (the optimizer simplifies the one-item IN list to `=` and `unwrap_cast_in_comparison`
   removes the cast): the optimized plan has that Filter and no `LeftSemi Join`. This exercises `audience_column_predicate`, the branch that depends on the
   column type.

## Files to Modify

- `rust/analytics/src/lakehouse/view_definition.rs`
- `rust/analytics/src/lakehouse/ownership_rewrite.rs` (comment only)
- `rust/analytics/tests/view_definition_validation_tests.rs`
- `rust/analytics/tests/ownership_rewrite_public_view_set_tests.rs`

## Decisions

- Accept `Utf8View` as is (chosen over casting it to `Utf8` at build time): no rewrite of the
  user's extract plan, and the stored schema matches what the query projects, because the filter
  already casts.
- Accept `Utf8View` (chosen over only adding a hint to the error): the most natural spelling
  should not stay broken once the predicate is known to handle it.
- Fix the type check only (chosen over making `micromegas-views plan` run the full server-side
  validation): a dry-run needs a new admin UDTF building the validation factory as the DDL
  executor does, which is a larger feature than this bug; `plan` never calls
  `validate_view_definition`, so `CREATE`-time rejections are not caught by it, left for a
  follow-up.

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
- Ownership rewrite: the `Utf8View` audience view plans with the injected cast folded into a
  native `audience = Utf8View(...)` Filter and no `LeftSemi Join` (step 4).

## Open Questions

None.
