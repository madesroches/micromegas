# Bound Parquet Writer Buffer by Bytes Plan

**GitHub Issue**: https://github.com/madesroches/micromegas/issues/1857

## Overview

When a view writes a partition, the parquet writer buffers the in-progress row group in memory.
It flushes once `in_progress_size()` passes 100 MiB, but that check runs only *after* a whole
`RecordBatch` has been written. A batch is capped by row count (8,192 rows by default), not by
bytes, so a batch of wide rows (for example multi-MB `msg` values that a sorted merge puts next to
each other) can push GBs into the row group before the check ever runs. In one deployment this
OOM-killed the maintenance daemon during a day-level log merge. This plan splits each incoming
batch into zero-copy slices whose estimated size stays under a byte budget, and runs the flush
check after each slice. It also makes the 100 MiB flush threshold an environment-variable setting.

## Current State

`write_rows_and_track_times` (`rust/analytics/src/lakehouse/write_partition.rs:1034`) receives
`PartitionRowSet`s from a channel and, for each one:

```rust
instrument_named!(arrow_writer.write(&row_set.rows), "arrow_writer_write").await?;
if arrow_writer.in_progress_size() > 100 * 1024 * 1024 {
    instrument_named!(arrow_writer.flush(), "arrow_writer_flush").await?;
}
```

- The threshold is hardcoded.
- `write_partition_file` (`write_partition.rs:~1337`) builds `WriterProperties` with
  `set_max_row_group_row_count(Some(128 * 1024))` and no byte limit.
- Callers: `write_partition_file` (the only production caller) and
  `rust/analytics/tests/write_partition_tests.rs` (5 calls).

**parquet 59.3's built-in byte limit.** `WriterProperties::set_max_row_group_bytes` exists, and
`ArrowWriter::write` (`parquet-59.3.3/src/arrow/arrow_writer/mod.rs:381-411`) uses it to split
batches. It decides where to split from the **average row size of rows already buffered**, though:
- right after a flush nothing is buffered, so the whole incoming batch goes in unsplit;
- when large rows cluster together, an average taken from earlier small rows overestimates how
  many rows fit.

Both cases are the failure this plan fixes, so the built-in limit doesn't solve it.

**Env-var config precedent** in the analytics crate:
- `MICROMEGAS_METADATA_CACHE_MB` (`lakehouse_context.rs:100`): parse, warn and fall back to the
  default when invalid.
- `MICROMEGAS_DATAFUSION_MAX_TEMP_DIRECTORY_MB` (`runtime.rs`): a pure `parse_*` helper,
  unit-tested without touching the process environment.

## Design

### Configuration

New env var `MICROMEGAS_PARQUET_ROW_GROUP_FLUSH_MB`, default `100`. It sets the row-group size, in
estimated encoded bytes, at which the writer flushes.

In `write_partition.rs`:

```rust
pub const DEFAULT_ROW_GROUP_FLUSH_MB: usize = 100;

/// Pure parse of the raw env value; unset, unparseable, or 0 → default (warn on the
/// latter two). Testable without mutating the process env.
pub fn parse_row_group_flush_bytes(raw: Result<String, std::env::VarError>) -> usize;

/// Reads the env var once (OnceLock) and caches the result.
pub fn row_group_flush_bytes() -> usize;
```

An invalid value warns and falls back to the default, following `MICROMEGAS_METADATA_CACHE_MB`.

`write_rows_and_track_times` gains a `flush_threshold_bytes: usize` parameter. `write_partition_file`
passes `row_group_flush_bytes()`, and tests pass small values.

### Slicing

The slice budget is `max(flush_threshold_bytes / 8, 1)`: 12.5 MiB at the default. Since the flush check runs
after each slice, a row group can exceed the threshold by at most one slice (about 12.5%), plus
one row when a single row is larger than the budget.

New helpers in `write_partition.rs`, `pub` as test seams so the integration tests in `tests/` can
import them (as `parse_max_temp_directory_mb` is):

```rust
/// Estimated uncompressed bytes per row, summed over all columns.
pub fn estimate_row_sizes(batch: &RecordBatch) -> Vec<usize>;

/// Contiguous (offset, len) ranges whose estimated size stays ≤ budget;
/// a single row over the budget gets its own range. Empty batch → no ranges.
pub fn slice_ranges(row_sizes: &[usize], budget: usize) -> Vec<(usize, usize)>;
```

Per-column estimate in `estimate_row_sizes`, matched on `DataType`:
- Fixed width (`DataType::primitive_width()` is `Some(w)`): `w` per row. `Boolean`: 1.
- `FixedSizeBinary(n)`: `n` per row.
- `Utf8` / `Binary`: `offsets[i+1] - offsets[i]` from `as_string::<i32>()` / `as_binary::<i32>()`
  value offsets. `LargeUtf8` / `LargeBinary`: the same with `i64`.
- `Utf8View` / `BinaryView`: the view's length (`views()[i] as u32`) per row.
- `Dictionary(K, V)` where `V` is one of the string/binary types above: key width plus the length
  of the referenced value. This is an upper bound. Parquet dictionary-encodes small value sets,
  but it falls back to plain encoding when the dictionary page overflows, and in that case the
  per-row value is what lands in the row group. Null keys are skipped (those rows charge only the
  key width), and an empty values array charges only the key width. Do not call
  `normalized_keys()` unconditionally: it panics when `values().len() == 0`, and indexing values
  with the raw key of a null row can be out of bounds.
- Anything else (`List`, `Struct`, `Map`, other dictionary values, ...): spread the array's
  `get_array_memory_size()` evenly over its rows. This is coarse, but no built-in view puts large
  data in nested columns. If one ever does, it can get a precise arm, as `Utf8` gets here.
  `get_array_memory_size()` counts whole underlying buffers, so a sliced nested array is
  overestimated; that only produces smaller slices, costing speed, not correctness.

The slices are measured in raw Arrow bytes, but the flush check measures encoded size, which is
usually smaller after LZ4 and dictionary encoding. The bound is approximate (plain-encoded byte
arrays add ~4 bytes per value), with any overshoot still on the scale of one slice. The row group's uncompressed size is not bounded by the threshold.

### Write loop

```rust
let budget = (flush_threshold_bytes / 8).max(1);
let row_sizes = estimate_row_sizes(&row_set.rows);
for (offset, len) in slice_ranges(&row_sizes, budget) {
    let slice = row_set.rows.slice(offset, len);
    arrow_writer.write(&slice).await?;           // keep instrument_named! + context
    if arrow_writer.in_progress_size() > flush_threshold_bytes {
        arrow_writer.flush().await?;
    }
}
```

The non-null check, time-range fold, and progress logging stay once per row set, as they are
today. The `max_row_group_row_count` property is unchanged. The built-in `max_row_group_bytes`
is not set (see Trade-offs).

## Implementation Steps

1. `write_partition.rs`: add `DEFAULT_ROW_GROUP_FLUSH_MB`, `parse_row_group_flush_bytes`, and
   `row_group_flush_bytes` (with a `OnceLock`).
2. `write_partition.rs`: add `estimate_row_sizes` and `slice_ranges`.
3. `write_partition.rs`: add the `flush_threshold_bytes` parameter to `write_rows_and_track_times`
   and replace its write/flush block with the slice loop. Pass `row_group_flush_bytes()` from
   `write_partition_file`.
4. `rust/analytics/tests/write_partition_tests.rs`: update the 5 existing calls (pass
   `DEFAULT_ROW_GROUP_FLUSH_MB * 1024 * 1024`) and add the new tests below.
   The regression test needs the store to read the file back, but `make_arrow_writer_with_schema`
   creates its `Arc<InMemory>` locally. Make the helper take (or return) the store and path, or
   add a sibling helper, as `write_single_row_parquet` in
   `rust/analytics/tests/merge_scan_partitioning_tests.rs` takes the store as a parameter.
5. Docs and changelog (see Documentation).

## Files to Modify

- `rust/analytics/src/lakehouse/write_partition.rs`
- `rust/analytics/tests/write_partition_tests.rs`
- `mkdocs/docs/admin/maintenance.md`, `mkdocs/docs/admin/flight-sql.md`,
  `mkdocs/docs/admin/monolith.md`
- `mkdocs/docs/query-guide/query-audit-log.md`
- `CHANGELOG.md`

## Trade-offs

- **Built-in `set_max_row_group_bytes` instead of slicing.** Setting
  it as well as slicing would add a second flush mechanism that does nothing on top of the
  per-slice check, so it is left unset.
- **A separate env var for the slice budget.** This would add a knob with no clear use. Deriving
  the budget as a fraction of the threshold bounds the overshoot relative to the value the
  operator chose.
- **A smaller `datafusion.execution.batch_size` for merges.** This lowers the overshoot in
  proportion but never bounds it, and it slows every merge. It is out of scope, as in the issue.

## Decisions

- Default flush threshold stays 100 MB, but configurable via env var (user request).
- The env value is cached in a `OnceLock`: it is read on every partition write, and caching avoids
  repeated env lookups and repeated warnings.
- A value of 0 maps to the default, because a 0-byte threshold would flush after every slice.
- Invalid env value warns and falls back to the default (it is read lazily on the write path, so
  failing hard would break every write).
- The threshold is passed as a parameter so tests avoid env races.

## Documentation

- Add a `MICROMEGAS_PARQUET_ROW_GROUP_FLUSH_MB` row to the env-var tables in
  `mkdocs/docs/admin/maintenance.md`, `flight-sql.md` (JIT view materialization writes
  partitions), and `monolith.md`. State the default of 100, that it bounds the in-memory row-group
  buffer when a partition is written, that it is not accounted against
  `MICROMEGAS_DATAFUSION_MEMORY_BUDGET_MB`, and that lowering it trades memory for smaller row
  groups.
- `mkdocs/docs/query-guide/query-audit-log.md` (lines ~318-319): the sentence saying the
  AsyncArrowWriter row-group buffers are "bounded, since row groups are capped at 128K rows" is
  wrong about the reason. Reword it to say the buffer is bounded by
  `MICROMEGAS_PARQUET_ROW_GROUP_FLUSH_MB` plus one slice.
- `CHANGELOG.md`: add an entry under Unreleased. Include a **Minor breaking change** clause:
  `write_rows_and_track_times` takes a new `flush_threshold_bytes` argument.

## Testing Strategy

No-DB unit tests only. Everything below can be reached with constructed batches and the in-memory
object store already used in `write_partition_tests.rs`.

- `parse_row_group_flush_bytes`: unset → default; `"64"` → 64 MiB; `"0"`, `"abc"` → default.
- `estimate_row_sizes`: a `Utf8` column with rows of known lengths plus an `Int64` column gives
  exactly `len + 8` per row. A sliced input array (non-zero offset) is measured correctly. A
  dictionary column counts the referenced value length. A `List` column falls back to the even
  spread. An all-null dictionary column does not panic and charges the key width per row.
- `slice_ranges`: an empty input gives no ranges. All-small rows give contiguous ranges that cover
  every row exactly once and stay ≤ budget. A single oversized row gets its own range, with
  neighbors split around it. The total row count is preserved.
- **Regression for the issue**: call `write_rows_and_track_times` with a small threshold (e.g.
  1 MiB) and one row set of a few hundred rows, with a cluster of 8-16 distinct ~256 KiB `Utf8` values in the
  middle (well over the 1 MiB threshold in total). The test uses the existing
  `make_arrow_writer_with_schema` helper's default (uncompressed) writer properties. Close the writer and read the parquet metadata. Assert that there are multiple row
  groups and that each row group's compressed size (`rg.compressed_size()`) is ≤ threshold +
  budget + the largest row. Build the large `msg` values from distinct, incompressible bytes
  (e.g. seeded pseudo-random alphanumerics), not repeated characters, so dictionary
  encoding cannot shrink them. Under the old code the whole batch lands in one row group of
  several MiB, so this test fails without the fix.
- Row integrity: the same test reads back the file (bytes from `store.get(&path).await?.bytes()`,
  through `ParquetRecordBatchReaderBuilder`) and checks the row count and the order of
  `msg` values, so the slicing neither drops nor reorders rows.

## Open Questions

None.
