# OTLP Histograms → `otel_histograms` View Plan

**GitHub Issue**: https://github.com/madesroches/micromegas/issues/1840

## Overview

OTLP `Histogram` and `ExponentialHistogram` data points are dropped at materialization today.
This plan adds an `otel_histograms` view set (global + per-process instances, like `measures`)
that stores one row per histogram data point. Scalar aggregates are plain columns, and the
bucket layout is sealed in an opaque, versioned `histogram: Binary` column. The existing native
histogram UDFs (`count_from_histogram`, `sum_from_histogram`, `quantile_from_histogram`,
`variance_from_histogram`, `expand_histogram`, `sum_histograms`) are widened to accept that
blob as well as the native struct. A new `otel_histogram_to_jsonb` UDF provides inspection. The
SQL surface change is purely additive.

## Current State

- `rust/analytics/src/lakehouse/otel/metrics_block_processor.rs:121-136` — the
  `Data::Histogram` / `Data::ExponentialHistogram` arms only `debug!("... dropped (deferred to
  v2)")`. Sum/Gauge/Summary go to `measures` through `MeasuresRowBuilder`. That builder holds
  the per-block constants (process/stream/block ids, insert time, process metadata) and the
  `min_time`/`max_time` bounds, and its `finish()` produces a `PartitionRowSet`.
  `nonzero_time_nanos` (:40) is the shared zero-timestamp skip.
- `rust/analytics/src/lakehouse/metrics_view.rs` — `MetricsView`/`MetricsViewMaker`: global
  instance batch-materialized by the daemon (`get_update_group` → `Some(2000)`), per-process
  instance JIT via `update_insert_time_jit_view(..., "metrics", metrics_processors())`, both
  reading blocks tagged `metrics`. `metrics_processors()` maps `FORMAT_TRANSIT` and
  `FORMAT_OTLP_METRICS` to processors.
- `rust/analytics/src/lakehouse/block_partition_spec.rs:119-135` — a block whose format has no
  registered processor is skipped with a **`warn!` per block**. The `metrics` stream tag covers
  both native and OTLP streams, so a view that registered only `FORMAT_OTLP_METRICS` would warn
  once for every native metrics block.
- `rust/analytics/src/lakehouse/view_factory.rs:347-411` — global views are listed in
  `global_views`, view sets are registered with `add_view_set`, and descriptions come from
  `view_descriptions/*.md`. The maintenance daemon materializes every global view that has an
  update group (`public/src/servers/maintenance.rs:516`).
- Data isolation: `ownership_rewrite.rs` picks its branch from the file schema. A view with an
  `audience` column takes the cheap column-filter branch automatically (`ownership_rewrite.rs:
  ~375`). The module doc's Branch table lists view sets by name and asks new view sets to be
  added there.
- Native histogram UDFs live in `rust/datafusion-extensions/src/histogram/`. This crate also
  compiles to wasm32 and currently has no protobuf dependency. Every UDF is built with
  `create_udf`/`create_udaf` and an exact `make_histogram_arrow_type()` signature:
  - `accessors.rs`: `count_from_histogram`, `sum_from_histogram`
  - `quantile.rs`: `quantile_from_histogram(h, Float64)`, which assumes uniform bins
  - `variance.rs`: `variance_from_histogram`
  - `sum_histograms_udaf.rs`: `sum_histograms`, using `HistogramAccumulator` from `accumulator.rs`
  - `expand.rs`: the `expand_histogram` table function, which takes a literal/subquery producing
    one histogram scalar
- Precedent for Binary-with-accessors: `hll/` (`as_binary_array`, `deserialize_sketch`).
- Test precedent: `rust/analytics/tests/otel_metrics_summary_tests.rs` drives
  `OtelMetricsBlockProcessor` through `test_helpers::{make_in_memory_blob_storage,
  make_source_block}`, with no DB.
- Docs: `mkdocs/docs/otlp/index.md:158` and `:696` say histograms are skipped.
  `mkdocs/docs/query-guide/schema-reference.md` and `functions-reference.md` cover views and
  UDFs.

## Design

### 1. Blob codec — `datafusion-extensions/src/histogram/otel_codec.rs` (new)

The decoded type is used both by the UDFs and by the analytics block processor (which already
depends on `micromegas-datafusion-extensions`):

```rust
pub enum OtelBuckets {
    Explicit { bounds: Vec<f64>, counts: Vec<u64> },          // counts.len() == bounds.len() + 1
    Exponential {
        scale: i32, zero_count: u64, zero_threshold: f64,
        positive: ExpBuckets, negative: ExpBuckets,
    },
}
pub struct ExpBuckets { pub offset: i32, pub counts: Vec<u64> }
pub struct OtelHistogram {
    pub count: u64, pub sum: Option<f64>, pub min: Option<f64>, pub max: Option<f64>,
    pub buckets: OtelBuckets,
}
impl OtelHistogram {
    pub fn encode(&self) -> Vec<u8>;
    pub fn decode(bytes: &[u8]) -> anyhow::Result<Self>;   // rejects anything not ours
    pub fn kind(&self) -> &'static str;                   // "histogram" | "exponential_histogram"
    pub fn bucket_list(&self) -> Vec<Bucket>;             // ascending (lower, upper, count)
}
```

**Wire format v1** (custom compact encoding, issue option 2 — see Trade-offs):

```
magic   b"MMOH"            4 bytes
version u8 = 1
kind    u8                  1 = explicit, 2 = exponential
present u8                  bit0 sum, bit1 min, bit2 max
count   uleb128
sum/min/max  f64 LE, only those flagged present, in that order
explicit:    n_bounds uleb128, bounds f64 LE × n, counts uleb128 × (n+1)
exponential: scale sleb128, zero_count uleb128, zero_threshold f64 LE,
             positive {offset sleb128, n uleb128, counts uleb128 × n},
             negative {same}
```

`decode` fails with a clear error on a short buffer, a bad magic, an unknown version or kind,
trailing bytes, or an explicit `counts.len() != bounds.len() + 1`. LEB128 is hand-rolled (about 20 lines) so the crate gets no
new dependency. The blob duplicates `count/sum/min/max` from the row's columns because UDF
inputs and `sum_histograms` outputs must be self-contained.

**`bucket_list()`** converts both kinds to one ascending representation shared by quantile and
expand:
- Explicit: bucket *i* is `(bounds[i-1], bounds[i]]`. The first bucket's lower edge is
  `min(min, bounds[0])` when `min` is present, else `bounds[0]`. The last bucket's upper edge is
  `max(max, bounds[n-1])` when `max` is present, else `bounds[n-1]`, so an empty outer bucket
  never yields lower > upper. With no bounds at all, it is a single bucket `[min, max]`, falling back to
  `[sum/count, sum/count]` and then to `[0, 0]`.
- Exponential: `base = 2^(2^-scale)`. Positive index *i* covers `(base^i, base^(i+1)]` and
  negative index *i* covers `[-base^(i+1), -base^i)`. Emit the negatives (most negative first),
  then the zero bucket `[-zero_threshold, zero_threshold]`, then the positives. Buckets with a
  zero count are emitted too (expand shows them; quantile skips them). Each bucket carries an
  `exponential: bool` flag so quantile knows to interpolate log-linearly.

### 2. Per-row semantics

| function | OTel blob behavior |
|---|---|
| `count_from_histogram(h)` | `count` |
| `sum_from_histogram(h)` | `sum`, or NULL when absent |
| `variance_from_histogram(h)` | NULL (OTLP has no `sum_sq`) |
| `quantile_from_histogram(h, q)` | walk the cumulative counts of `bucket_list()`; interpolate inside the target bucket, linearly for explicit and the zero bucket, log-linearly (`lower * (upper/lower)^r`, sign-aware) for exponential non-zero buckets; clamp the result to `[min, max]` when present; NULL when `count == 0` (deliberately unlike native, which returns `end`); the ratio argument is handled as in native (array or scalar `Float64`, other scalars error) |
| `expand_histogram(h)` | one `(bin_center, count)` row per `bucket_list()` entry; center = arithmetic midpoint (explicit, zero bucket), sign-aware geometric midpoint (exponential) |

`otel_histogram_to_jsonb(h) -> Binary` (new, JSONB) returns the decoded histogram for
debugging: `{kind, count, sum?, min?, max?, explicit_bounds, bucket_counts}` or `{kind, count,
sum?, min?, max?, scale, zero_count, zero_threshold, positive:{offset, bucket_counts},
negative:{offset, bucket_counts}}`. Use it with `jsonb_format_json` to read it. It builds a
`jsonb::Value::Object` directly and serializes it with `write_to_vec`, following
`arrow_properties.rs`, so NaN/±Inf values survive.

### 3. Widened UDF signatures

Rebuild the four scalar UDFs with `ScalarUDF::from(SimpleScalarUDF::new_with_signature(name,
signature, return_type, fun))`, keeping the existing free functions (their return types are
fixed). Use an `AggregateUDFImpl` only for `sum_histograms`. The signature is
`Signature::one_of([Exact(native), Exact(Binary), Exact(BinaryView)], Immutable)`.
`quantile_from_histogram` adds the `Float64` second argument to each variant. Dispatch on the
argument's `DataType` once per batch:
- the native struct goes to the existing code path, unchanged
- `Binary` / `BinaryView` go to the OTel path, which decodes each non-null row with
  `OtelHistogram::decode`

A `BinaryViewArray` arm is added to the existing `create_binary_accessor` in
`binary_column_accessor.rs` (which already handles Binary and Dictionary(Int32, Binary)); the
OTel paths decode each row through it. Return types are unchanged (`UInt64` / `Float64`).
Names, the native signatures and native results are unchanged, so existing queries keep working.

`expand_histogram` gets Binary/BinaryView handling in three places, keeping the struct paths: the
literal (`scalar_to_batch`) branch, the subquery/array path (downcast to a Binary/BinaryView
array alongside the `StructArray` downcast), and `from_scalar`. This covers
`expand_histogram((SELECT histogram FROM otel_histograms ...))`. A NULL Binary/BinaryView input
yields an empty batch, like the native null case (`expand.rs:89-91`). The `from_scalar` error
must keep containing "must be a struct", or `rust/analytics/tests/expand_histogram_tests.rs:216`
must be updated.

### 4. `sum_histograms` over blobs

`AggregateUDFImpl::return_type` returns the native histogram struct for native input
(existing `HistogramAccumulator`) and `Binary` for `Binary`/`BinaryView` input. For native
input, `state_fields` is one nullable `make_histogram_arrow_type()` field, matching today's
`create_udaf` state (built with `format_state_name`, as `MakeHll` does). For binary
input, `state_fields` is one `Binary` field, and `accumulator()` builds a new
`OtelHistogramAccumulator` (in `histogram/otel_merge.rs`) holding `Option<OtelHistogram>`.
`update_batch` and `merge_batch` both decode and fold with `merge(a, b) -> Result<OtelHistogram>`:

- **count** add; **sum** add, NULL if either is NULL; **min/max** take min/max, NULL if either is
  NULL.
- **explicit + explicit**: bounds must be bit-identical (`f64::to_bits`), then add counts
  element-wise. Otherwise return an execution error: `sum_histograms: cannot merge explicit
  histograms with different bucket bounds`.
- **exponential + exponential**:
  - Target scale = the minimum of the two scales. Downscale each side by `index >> (scale -
    target)`; an arithmetic shift is correct for negative indices.
  - Zero threshold = the larger of the two. Fold into `zero_count` every bucket whose upper
    magnitude is ≤ that threshold.
  - Add the buckets, each side's positive and negative ranges separately.
  - If the merged index span of either range exceeds `max(MAX_EXP_BUCKETS = 160, widest input
    span)` (160 is the OTel SDK default max size), keep decrementing the scale until it fits, so
    a merge never downscales below its inputs' own resolution. This keeps a merge across
    wildly different ranges from allocating millions of buckets, the same way SDKs bound them.
- **explicit + exponential**: return an execution error (`cannot merge explicit and exponential
  histograms`).
- A NULL input row is skipped. All-NULL input, or empty input, produces NULL.

### 5. View: `otel_histograms`

**Schema** (`rust/analytics/src/lakehouse/otel/histograms_table.rs`, new): the columns in the
issue's draft, in this order:

| column | type | null |
|---|---|---|
| `process_id`, `stream_id`, `block_id` | Dictionary(Int32, Utf8) | no |
| `insert_time` | Timestamp(ns, "+00:00") | no |
| `exe`, `username`, `computer` | Dictionary(Int32, Utf8) | no |
| `time` | Timestamp(ns, "+00:00") | no |
| `start_time` | Timestamp(ns, "+00:00") | yes (NULL when `start_time_unix_nano == 0`) |
| `target`, `name`, `unit`, `kind` | Dictionary(Int32, Utf8) | no |
| `aggregation_temporality` | Int32 | no |
| `count` | UInt64 | no |
| `sum`, `min`, `max` | Float64 | yes |
| `histogram` | Binary | no |
| `properties`, `process_properties` | Dictionary(Int32, Binary) | no |
| `audience` | Dictionary(Int32, Utf8) | no |

`audience` is last, matching `metrics_table_schema()`. Because `audience` is present, the
ownership rewrite's column-filter branch applies with no code change.

**Block processor** (`rust/analytics/src/lakehouse/otel/histograms_block_processor.rs`, new):
`OtelHistogramsBlockProcessor`.
- It fetches and decodes `ResourceMetrics` exactly like `OtelMetricsBlockProcessor`, iterates
  `scope_metrics`/`metrics`, and handles only `Data::Histogram` / `Data::ExponentialHistogram`.
  Other types are ignored silently; `measures` owns them.
- It skips points flagged `NO_RECORDED_VALUE` and points whose `time_unix_nano == 0`, each with
  a `debug!`. The zero-time check reuses `nonzero_time_nanos`, made `pub(super)`.
- `properties` = `attrs_to_jsonb(&dp.attributes, &[])`. `aggregation_temporality` comes from the
  metric (`Histogram.aggregation_temporality` / `ExponentialHistogram.aggregation_temporality`).
- Exemplars are not stored (see Decisions).
- Each point is converted to an `OtelHistogram` (plain functions in the processor module, `otel_histogram_from_point(&HistogramDataPoint)` and `otel_histogram_from_exp_point(&ExponentialHistogramDataPoint)`; `From` impls would break the orphan rule) and
  encoded into the `histogram` column. Mapping of edge cases (a processor `Err` would drop the
  whole block, so bad points are skipped instead):
  - empty `bucket_counts` with empty `explicit_bounds` → `counts = [count]` (the no-bounds
    single-bucket case)
  - `None` exponential `positive`/`negative` → `offset 0, counts []`
  - any other `bucket_counts.len() != explicit_bounds.len() + 1` → skip the point with `debug!`
    and `return Ok(())`, as `metrics_block_processor.rs:262-266` does
- A `HistogramsRowBuilder` mirrors `MeasuresRowBuilder` (per-block constants, time bounds,
  `finish()` → `PartitionRowSet`). It is a separate struct, not a generalized one: the column
  sets differ, and generalizing would contort both.

**View** (`rust/analytics/src/lakehouse/otel/histograms_view.rs`, new):
`OtelHistogramsView`/`OtelHistogramsViewMaker`, a copy of `MetricsView` with:
- `VIEW_SET_NAME = "otel_histograms"`, `SCHEMA_VERSION = 1`
- update group `Some(2000)` for the global instance
- a 1-hour max partition delta and the `time` time column
- stream tag `"metrics"`

Its processor map is:

```rust
FORMAT_OTLP_METRICS => OtelHistogramsBlockProcessor
FORMAT_TRANSIT      => SkipBlockProcessor   // returns Ok(None) without fetching the payload
```

`SkipBlockProcessor` (in `block_partition_spec.rs`, next to the trait).

**Registration** (`view_factory.rs`):
- add `OtelHistogramsViewMaker {}.make_view("global")?` to `global_views`
- `add_view_set("otel_histograms", ...)`
- add a description entry from `view_descriptions/otel_histograms.md` (new)

**`measures` processor**: replace the two "dropped (deferred to v2)" debug messages with
`debug!("OTel {kind} skipped in measures (materialized in otel_histograms): ...")`, and update
the module doc. Also update `otel/mod.rs` module docs. `measures`'s `SCHEMA_VERSION` is
unchanged because its output doesn't change.

### 6. Cumulative temporality

v1 stores points as received. `sum_histograms` over cumulative points sums running totals, which
is only meaningful when grouping by series and taking the latest point. The docs state this and
give the recipe: for cumulative series, select the last point per series in the window and
merge those; delta series merge directly. A differencing UDF is out of scope.

## Implementation Steps

**Phase A — codec and UDFs (`rust/datafusion-extensions`)**
1. Add `src/histogram/otel_codec.rs`: `OtelHistogram`, `OtelBuckets`, `ExpBuckets`, `Bucket`,
   LEB128 helpers, `encode`/`decode`/`kind`/`bucket_list`. Export it from `histogram/mod.rs`.
2. Add a `BinaryViewArray` arm to `create_binary_accessor` in `src/binary_column_accessor.rs`.
3. Add the OTel quantile estimator in `quantile.rs`. Build `quantile_from_histogram` with
   `ScalarUDF::from(SimpleScalarUDF::new_with_signature(...))` and the one_of signature.
4. Build `count_from_histogram`, `sum_from_histogram` (`accessors.rs`) and
   `variance_from_histogram` (`variance.rs`) the same way. Keep the `make_*_udf()` constructors
   so `lib.rs` registration is unchanged.
5. Add `src/histogram/otel_merge.rs` (`merge`, `OtelHistogramAccumulator`). Convert
   `sum_histograms_udaf.rs` to an `AggregateUDFImpl` whose return type follows its input.
6. Extend `expand.rs` with Binary/BinaryView handling in the scalar branch, the subquery/array
   path, and `from_scalar`.
7. Add `src/histogram/otel_to_jsonb.rs` with `make_otel_histogram_to_jsonb_udf()`. Register it
   in `lib.rs`.

**Phase B — view (`rust/analytics`)**
8. Add `SkipBlockProcessor` to `lakehouse/block_partition_spec.rs`.
9. Add `otel/histograms_table.rs` (schema), `otel/histograms_block_processor.rs`, and
   `otel/histograms_view.rs`. Register them in `otel/mod.rs`. Make `nonzero_time_nanos`
   `pub(super)`. Also add `otel_histograms` to the OTLP view-set doc comments at
   `lakehouse/otel/attrs.rs:10` and `lakehouse/mod.rs:87`.
10. Register the view in `lakehouse/view_factory.rs` and add
    `lakehouse/view_descriptions/otel_histograms.md`.
11. Update the debug messages and module doc in `otel/metrics_block_processor.rs`.
12. Add `otel_histograms` to the Branch table in the `ownership_rewrite.rs` module doc, in the
    column-filter row, and to the other lists of column-filter view sets in that file (the list
    near the top, the doc comment near :231, and the inline comment near :369-371).
    Also add `otel_histograms` to: the "six view sets carrying a physical `audience` column"
    comment in `audience_guard.rs:6` (becomes seven); the warn string in
    `rust/public/src/servers/maintenance.rs:294` listing views whose rows the audience-mismatch
    predicate silently drops; the view_instance view-set list in
    `metadata.rs:273`; the join lists in `view_descriptions/processes.md:4` and `blocks.md:5`.

**Phase C — docs**
13. Update the docs (see Documentation).
14. Add an Unreleased entry to `CHANGELOG.md`: the new `otel_histograms` view,
    `otel_histogram_to_jsonb`, and the histogram UDFs widened to accept the blob (additive SQL
    change).

## Files to Modify

New:
- `rust/datafusion-extensions/src/histogram/otel_codec.rs`
- `rust/datafusion-extensions/src/histogram/otel_merge.rs`
- `rust/datafusion-extensions/src/histogram/otel_to_jsonb.rs`
- `rust/datafusion-extensions/tests/otel_histogram_tests.rs`
- `rust/analytics/src/lakehouse/otel/histograms_table.rs`
- `rust/analytics/src/lakehouse/otel/histograms_block_processor.rs`
- `rust/analytics/src/lakehouse/otel/histograms_view.rs`
- `rust/analytics/src/lakehouse/view_descriptions/otel_histograms.md`
- `rust/analytics/tests/otel_histograms_tests.rs`

Modified:
- `rust/datafusion-extensions/src/histogram/{mod,accessors,quantile,variance,sum_histograms_udaf,expand}.rs`
- `rust/datafusion-extensions/src/lib.rs`
- `rust/datafusion-extensions/src/binary_column_accessor.rs`
- `rust/analytics/src/lakehouse/{block_partition_spec,view_factory,ownership_rewrite,audience_guard}.rs`
- `rust/analytics/src/metadata.rs`
- `rust/public/src/servers/maintenance.rs`
- `rust/analytics/src/lakehouse/otel/attrs.rs`
- `rust/analytics/src/lakehouse/mod.rs`
- `CHANGELOG.md`
- `rust/analytics/src/lakehouse/view_descriptions/{processes,blocks}.md`
- `mkdocs/docs/when-to-use/agent-observability.md`
- `mkdocs/docs/query-guide/index.md`
- `mkdocs/docs/admin/authorization.md`
- `doc/how_to_query/README.md`
- `rust/analytics/src/lakehouse/otel/{mod,metrics_block_processor}.rs`
- `mkdocs/docs/otlp/index.md`
- `mkdocs/docs/query-guide/schema-reference.md`
- `mkdocs/docs/query-guide/functions-reference.md`
- `rust/datafusion-extensions/README.md`
- `rust/public/src/servers/mcp/skills/micromegas-query/SKILL.md`
- `claude-plugin/skills/micromegas-query/SKILL.md` (synced via `build/sync_claude_plugin_skills.py`)

## Trade-offs

- **Custom compact encoding (option 2) rather than prost-encoded OTLP points (option 1).** The
  issue leans toward option 1. But the UDFs live in `datafusion-extensions`, which compiles to
  wasm32 and has no protobuf dependency. Option 1 would pull `opentelemetry-proto` (and through
  it `opentelemetry` / `opentelemetry_sdk`) into that crate. The custom format costs about 100
  lines of codec. It is smaller (varint counts), in line with #1528's direction, and versioned
  by its header from day one.
- **`SkipBlockProcessor` vs. a format filter in `fetch_partition_source_data`**: the filter would
  also skip reading native block metadata, but it changes a function shared by every block
  view, and the JIT path (`generate_process_jit_partitions`) as well. The no-op processor is
  local and costs one cheap task per native block.
- **Bit-identical bounds for explicit merges**: bounds come from SDK config and are produced
  identically every export, so exact equality is the right test. Tolerance-based matching would
  silently merge different layouts.
- **Erroring on unmergeable inputs vs. NULL**: an error says why; a NULL in a dashboard looks
  like missing data.

## Decisions

- Exemplars are not stored in v1. The issue scopes exposing them out, and the versioned blob
  header leaves room to add them in format v2.
- `variance_from_histogram` returns NULL for OTel blobs rather than a bucket-midpoint estimate.
- The inspection UDF is OTel-only (`otel_histogram_to_jsonb`). The optional lossy converter to
  the native struct is not built.
- AFK: `otel_histograms` stays out of the SKILL.md sizing-views list and tag-to-view map; both
  cover only on-demand `view_instance()` views, and like `measures` it has a daemon-updated
  global instance.

## Documentation

- `mkdocs/docs/otlp/index.md`:
  - in the Metrics section (:158), say Histogram/ExponentialHistogram land in `otel_histograms`
  - add a "Metrics (histograms) → `otel_histograms`" mapping subsection, with example queries
    (p95 per minute via `sum_histograms` + `quantile_from_histogram` on delta series, and the
    cumulative latest-point recipe)
  - in Troubleshooting (:718), add `otel_histograms` to the "`log_entries`/`measures`/`otel_spans`
    is empty but ingestion returned 200 OK" bullet
  - in Limitations (:696), replace the "Histograms not yet materialized" bullet with v1 limits:
    exemplars not stored, explicit histograms with different bounds can't be merged, and
    cumulative series need the latest-point recipe
- `mkdocs/docs/query-guide/schema-reference.md`: add an `otel_histograms` section with the
  column table. Also add `otel_histograms` to the Dictionary Compression list (:691-693).
- `mkdocs/docs/otlp/index.md`: also update the route table row so metrics feeds `measures` and
  `otel_histograms`.
- `mkdocs/docs/query-guide/schema-reference.md`: also add an `otel_histograms` row to the Views
  Overview table.
- `rust/datafusion-extensions/README.md`: add `otel_histogram_to_jsonb` to the histogram function
  list and note the blob input.
- `mkdocs/docs/when-to-use/agent-observability.md:23`: replace "OTLP histograms are not
  materialized" with a statement that they land in `otel_histograms`.
- `mkdocs/docs/query-guide/index.md:44-52`: add an `otel_histograms` row to the view-list table.
- `mkdocs/docs/admin/authorization.md:192-195`: add `otel_histograms` to the audience-column view
  sets.
- `mkdocs/docs/query-guide/schema-reference.md:645-651`: in the Audience section, change "all
  six views" to seven and add `otel_histograms` to its list.
- `mkdocs/docs/admin/authorization.md:160`: add `otel_histograms` to the views that inherit the
  block's stamp.
- `doc/how_to_query/README.md:582-683` and `:440-450`: note that the histogram functions also
  accept the `otel_histograms.histogram` blob, not only the native struct. This range includes
  `sum_histograms` (:668-679): Binary in gives Binary out.
- `rust/public/src/servers/mcp/skills/micromegas-query/SKILL.md`: update the histogram functions
  list, then sync `claude-plugin/skills/micromegas-query/SKILL.md` with
  `build/sync_claude_plugin_skills.py`.
- `mkdocs/docs/query-guide/functions-reference.md`: note under each histogram function that it
  accepts the `otel_histograms.histogram` column too, with its OTel-specific behavior
  (NULL sum/variance, merge rules), and document `otel_histogram_to_jsonb`.
- `view_descriptions/otel_histograms.md`: the short agent-facing description (same shape as
  `measures.md`), served by `list_view_sets()`.

## Testing Strategy

All no-DB unit tests, under each crate's `tests/` folder.

Existing tests already cover two registration properties: the audience filter, via
`real_view_factory_covers_every_registered_view_set`
(`rust/analytics/tests/ownership_rewrite_public_view_set_tests.rs`), and the view description,
via `every_default_view_set_has_a_description` (`rust/analytics/tests/catalog_tests.rs`).

`rust/datafusion-extensions/tests/otel_histogram_tests.rs`:
- Codec: round-trip for explicit (with and without sum/min/max, empty bounds) and exponential
  (negative scale, negative buckets, zero bucket) histograms. `decode` rejects an HLL sketch
  (serialize an `HllSketch::new(14, HllType::Hll4)` directly, as `tests/hll_tests.rs` does), bad magic, an unknown version, truncation,
  trailing bytes, and a counts/bounds length mismatch.
- `bucket_list`: explicit outer edges with and without min/max, including an empty first/last
  bucket with min/max inside the bounds (e.g. bounds [0,5,10], min=7); exponential bucket boundaries at
  scale 0 and scale 2.
- Quantile: explicit uniform data gives the expected interpolated p50/p90; outer buckets use
  min/max; the result is clamped to [min, max]. Exponential quantile falls in the right bucket
  and is log-interpolated. `count == 0` gives NULL.
- Merge: explicit with identical bounds adds; different bounds error; explicit + exponential
  errors. Exponential across scales gives the same result as manually downscaling then adding.
  Differing zero thresholds fold buckets. The span cap triggers extra downscaling, and `merge(a, a)` keeps the scale of an input wider
  than 160 buckets. A NULL sum
  propagates.
- SQL-level, through a `SessionContext` with `register_extension_udfs` and literal blobs in a
  `VALUES` table (Binary, plus `arrow_cast(..., 'BinaryView')`):
  - `count_`/`sum_`/`variance_`/`quantile_from_histogram` return the expected values
  - `sum_histograms` returns a `Binary` that decodes to the merge
  - `expand_histogram` rows, for both a literal blob and the subquery form
    `expand_histogram((SELECT histogram FROM ...))`
  - `otel_histogram_to_jsonb` output
  - existing native-struct queries still plan and return the same results (the existing
    histogram tests already cover this and must pass unchanged)

`rust/analytics/tests/otel_histograms_tests.rs` (following `otel_metrics_summary_tests.rs`):
- A `ResourceMetrics` holding one Histogram, one ExponentialHistogram, and a Gauge gives 2 rows.
  Check the kind/name/unit/target/count/sum/min/max/temporality/start_time (NULL when 0)
  columns, and that each `histogram` blob decodes back to the input buckets.
- A Histogram point with empty `bucket_counts` and empty bounds encodes `counts = [count]`; an
  exponential point with `None` positive/negative encodes `offset 0, counts []`; a point with
  `bucket_counts.len() != explicit_bounds.len() + 1` produces no row and the block still
  processes.
- `NO_RECORDED_VALUE` and `time_unix_nano == 0` points produce no rows. A block with only Gauge
  data produces `None`.
- `SkipBlockProcessor` returns `None` for a transit block.
- The batch schema equals `otel_histograms_table_schema()` (checked by `RecordBatch::try_new`).

## Manual Verification

End-to-end wiring: daemon materialization of the new global view.

1. `python3 local_test_env/ai_scripts/start_services.py`.
2. Send a histogram through OTLP. For example, run any OTel SDK app exporting to
   `http://127.0.0.1:9000/ingestion/otlp`, or POST a protobuf `ExportMetricsServiceRequest`
   holding one Histogram and one ExponentialHistogram to `/ingestion/otlp/v1/metrics`.
3. `micromegas-query "SELECT kind, name, count, sum, quantile_from_histogram(histogram, 0.5) FROM otel_histograms" --begin 1h`
   should return one row per point. (Wait for the daemon's minute task, or use
   `view_instance('otel_histograms', '<process_id>')` for JIT.)
4. `micromegas-query "SELECT jsonb_format_json(otel_histogram_to_jsonb(histogram)) FROM otel_histograms LIMIT 1" --begin 1h`
   should show the bucket layout.
