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
check after each slice. It also makes the 100 MiB flush threshold a DB-backed deployment setting,
with an environment variable as its fallback.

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

New setting `parquet_row_group_flush_mb` (kind `Count`, default `100`) in the `SETTINGS` registry
(`rust/public/src/settings.rs`), with `MICROMEGAS_PARQUET_ROW_GROUP_FLUSH_MB` as its env fallback.
It sets the row-group size, in estimated encoded bytes, at which the writer flushes. Resolution
follows every other setting: stored value, then env var, then default. A resolved 0 maps to the
default.

- `public`: `DbOverrides.parquet_row_group_flush_mb: Option<u64>`,
  `EnvFallbacks.parquet_row_group_flush_mb: u64` (parsed with `resolve_u64_env`, default 100), and
  `SettingsSource::parquet_row_group_flush_mb() -> Result<u64>`.
- `analytics` (which cannot depend on `public`), following the `DataFusionConfigSource` precedent:

```rust
pub const DEFAULT_ROW_GROUP_FLUSH_MB: usize = 100;

#[async_trait]
pub trait PartitionWriteConfigSource: Send + Sync + Debug {
    async fn row_group_flush_bytes(&self) -> Result<usize>;
}

/// Default for a `LakehouseContext` nobody configured.
pub struct DefaultPartitionWriteConfig; // DEFAULT_ROW_GROUP_FLUSH_MB MiB
```

  `LakehouseContext` holds an `Arc<dyn PartitionWriteConfigSource>` (default
  `DefaultPartitionWriteConfig`), swapped by `with_partition_write_config` and read through
  `LakehouseContext::row_group_flush_bytes()`. `SettingsSource` implements the trait directly, and
  the maintenance daemon and FlightSQL server install it next to `SettingsDataFusionConfig` (the
  monolith reuses both).

The threshold is resolved once per partition write at the callers that hold a `LakehouseContext`
(`batch_update.rs`, `merge.rs`, `on_demand_jit.rs`, `jit_partitions.rs`, `thread_spans_view.rs`,
`net_spans_view.rs`) and passed down as `flush_threshold_bytes: usize` through
`PartitionSpec::write` / `write_file` → `write_partition_from_rows` / `write_partition_file` →
`write_rows_and_track_times`. A settings read failure propagates, matching `session_config`.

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

1. `write_partition.rs`: add `DEFAULT_ROW_GROUP_FLUSH_MB`, `PartitionWriteConfigSource` and
   `DefaultPartitionWriteConfig`; `LakehouseContext`: hold the source; `settings.rs`: register
   `parquet_row_group_flush_mb` and implement the trait on `SettingsSource`; install it in the
   maintenance and FlightSQL servers.
2. `write_partition.rs`: add `estimate_row_sizes` and `slice_ranges`.
3. `write_partition.rs`: add the `flush_threshold_bytes` parameter to `write_rows_and_track_times`
   and replace its write/flush block with the slice loop. Thread the threshold from
   `LakehouseContext::row_group_flush_bytes()` through `PartitionSpec::write` / `write_file`,
   `write_partition_from_rows` and `write_partition_file`.
4. `rust/analytics/tests/write_partition_tests.rs`: update the 5 existing calls (pass
   `DEFAULT_ROW_GROUP_FLUSH_MB * 1024 * 1024`) and add the new tests below.
   The regression test needs the store to read the file back, but `make_arrow_writer_with_schema`
   creates its `Arc<InMemory>` locally. Make the helper take (or return) the store and path, or
   add a sibling helper, as `write_single_row_parquet` in
   `rust/analytics/tests/merge_scan_partitioning_tests.rs` takes the store as a parameter.
5. Docs and changelog (see Documentation).

## Files to Modify

- `rust/analytics/src/lakehouse/write_partition.rs`, `lakehouse_context.rs`, `view.rs`
- Every `PartitionSpec` impl (`block_partition_spec.rs`, `sql_partition_spec.rs`,
  `metadata_partition_spec.rs`) and every writer caller (`batch_update.rs`, `merge.rs`,
  `on_demand_jit.rs`, `jit_partitions.rs`, `thread_spans_view.rs`, `net_spans_view.rs`)
- `rust/public/src/settings.rs`, `rust/public/src/servers/maintenance.rs`,
  `rust/public/src/servers/flight_sql_server.rs`
- `rust/analytics/tests/write_partition_tests.rs`, `rust/public/tests/settings_tests.rs`, and the
  tests that build `EnvFallbacks` literals or call the changed signatures
- `mkdocs/docs/admin/authorization.md`, `mkdocs/docs/admin/web-app.md`,
  `mkdocs/docs/admin/maintenance.md`, `mkdocs/docs/admin/flight-sql.md`,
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

- Default flush threshold stays 100 MB, but configurable (user request).
- Threshold is the DB-backed `parquet_row_group_flush_mb` setting with the env var as fallback (user request).
- A resolved value of 0 maps to the default, because a 0-byte threshold would flush after every slice.
- An unparseable env value warns and falls back to the default (`resolve_u64_env`, as for the other
  count settings); a settings read failure fails the write, like `session_config`.
- The threshold is passed as a parameter so tests avoid env and settings dependencies.

## Documentation

- `mkdocs/docs/admin/authorization.md`: add a `MICROMEGAS_PARQUET_ROW_GROUP_FLUSH_MB` /
  `parquet_row_group_flush_mb` row to the env-var table that lists setting keys.
- `mkdocs/docs/admin/web-app.md`: add the key to the list of settings the admin page edits.
- `mkdocs/docs/admin/maintenance.md`, `flight-sql.md` (JIT view materialization writes
  partitions), and `monolith.md`: an env-var row describing it as the fallback for the setting.
  State the default of 100, that it bounds the in-memory row-group buffer when a partition is
  written, that peak writer memory is roughly twice the value, that it is not accounted against
  `MICROMEGAS_DATAFUSION_MEMORY_BUDGET_MB`, and that lowering it trades memory for smaller row
  groups.
- `mkdocs/docs/query-guide/query-audit-log.md` (lines ~318-319): the sentence saying the
  AsyncArrowWriter row-group buffers are "bounded, since row groups are capped at 128K rows" is
  wrong about the reason. Reword it to say the buffer is bounded by the `parquet_row_group_flush_mb`
  setting plus one slice.
- `CHANGELOG.md`: add an entry under Unreleased. Include a **Minor breaking change** clause listing
  the changed Rust APIs (`PartitionSpec::write` / `write_file`, `write_partition_from_rows`,
  `write_partition_file`, `write_rows_and_track_times`, `thread_spans_view::update_partition`,
  the new `EnvFallbacks` / `DbOverrides` fields, and the new `LakehouseContext` source).

## Testing Strategy

No-DB unit tests only. Everything below can be reached with constructed batches and the in-memory
object store already used in `write_partition_tests.rs`.

- Setting (`settings_tests.rs`): the spec is registered as a `Count` with its env var and default;
  `DbOverrides` parses it; `EnvFallbacks` reads the env var and defaults to 100; stored beats env
  beats default; 0 resolves to the default; `SettingsSource` serves the threshold in bytes and
  errors when the store is unreachable.
- `LakehouseContext`: the default source yields 100 MiB, and `with_partition_write_config` swaps it.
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
