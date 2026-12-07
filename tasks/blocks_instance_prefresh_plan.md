# Pre-Refresh the Process Blocks Instance Before Thread Fan-Out Plan

**Related**: https://github.com/madesroches/micromegas/issues/1822 (follow-up),
https://github.com/madesroches/micromegas/issues/1844 (general fix, out of scope)

## Overview

Perfetto trace generation and `process_spans` refresh one `thread_spans` instance per thread, in
parallel. Each of those refreshes first brings the process's shared `blocks` instance
(`view_instance('blocks', process_id)`) up to date. On a cold instance, every parallel refresher
finds the same units stale and runs the full extract over global `blocks`, from the aligned query
begin to now. On a process with many threads, that is one global scan and one parquet write per
unit per thread, where a single refresh would do. This plan refreshes the shared instance once,
before the fan-out, so the per-thread refreshes find it covered and only probe metadata. The
general problem, that on-demand writers serialize only after the extract, is tracked in #1844.

## Current State

- `perfetto_trace_execution_plan.rs`
  - `generate_streaming_perfetto_trace` (l. 296-360) builds the session over `time_range`, lists
    the threads, then calls `generate_thread_spans_with_writer` (l. 417).
  - That function runs one `view_instance('thread_spans', stream_id)` query per thread inside
    `spawn_with_context`, with `.buffered(available_parallelism)` (l. 438-455).
  - Its doc comment (l. 404-410) refers to a "JIT locking per-(view_set_name, view_instance_id)"
    that has no implementation. It also says that on an overlap, the losing writer re-probes and
    drops its write. That only happens when ranges partially overlap: writers with identical
    ranges both extract, and the second retires the first under `RetireMatch::Containment`.
- `process_spans_table_function.rs` (l. 335-375) fans out the same way over
  `SELECT * FROM view_instance('thread_spans', '{stream_id}')`. Its session range is
  `self.query_range: SessionRange`.
- `thread_spans_view.rs`
  - `ThreadSpansView::jit_update` (l. 356-430) builds `ProcessBlocksView::new(process.process_id)`
    and a `JitPartitionConfig` with `BucketSizing::Fixed(TimeDelta::hours(1))` (l. 394-398).
  - It then calls `generate_stream_jit_partitions`.
- `jit_partitions.rs`
  - `generate_stream_jit_partitions` (l. 829) calls `instance_partitions(&lakehouse, blocks,
    query_time_range, slice)` (l. 681-710).
  - `instance_partitions` truncates `query_range.begin` to the slice, calls
    `blocks.jit_update(Some([begin, query_range.end]))`, then fetches the instance partitions over
    `[begin, max(end, now)]`.
  - It returns `(TimeRange, PartitionCache)`, and both callers discard the range.
- `on_demand_jit.rs` `update_on_demand_view`: probing a unit only reads metadata. Writing a stale
  unit runs the extract and writes the parquet file before `insert_partition` takes its advisory
  lock (`write_partition.rs:498-538`).

## Design

### 1. Split the instance refresh out of `instance_partitions` (`jit_partitions.rs`)

- New `pub async fn refresh_process_blocks(lakehouse: &Arc<LakehouseContext>, blocks: &ProcessBlocksView, query_range: &TimeRange, rung: TimeDelta) -> Result<TimeRange>`.
  - It truncates `query_range.begin` to `rung`, calls `blocks.jit_update`, and returns
    `[begin, max(query_range.end, now)]`.
  - This is the alignment and `jit_update` call that `instance_partitions` makes today, moved
    as-is.
- `instance_partitions` calls `refresh_process_blocks`, then fetches and filters over the returned
  range. It returns only the `PartitionCache`, and its two callers drop the `(_, …)`
  destructuring.

The pre-refresh and the per-thread refresh then compute the instance range with the same code.

### 2. One thread-spans entry point (`thread_spans_view.rs`)

- Move the config literal into `fn thread_spans_jit_config() -> JitPartitionConfig` and use it in
  `jit_update`.
- New `pub async fn refresh_thread_spans_blocks(lakehouse: &Arc<LakehouseContext>, process_id: Uuid, query_range: &TimeRange) -> Result<()>`.
  - It reads the `BucketSizing::Fixed(slice)` of `thread_spans_jit_config()`, so the slice is
    stated once.
  - It calls `refresh_process_blocks(lakehouse, &ProcessBlocksView::new(process_id), query_range,
    slice)`.

### 3. Call it before each fan-out

- **`generate_streaming_perfetto_trace`:**
  - When thread spans are requested and `threads` is non-empty, call
    `refresh_thread_spans_blocks(&lakehouse, process_uuid, &time_range)` before
    `generate_thread_spans_with_writer`.
  - `PerfettoTraceExecutionPlan` already holds `process_uuid: Uuid`. Add a `process_uuid: Uuid`
    parameter to `generate_perfetto_trace_stream` and `generate_streaming_perfetto_trace`, and pass
    `self.process_uuid` from `execute`.
  - `lakehouse` is currently moved into `make_session_context`, so clone it first.
- **`process_spans` `execute`:**
  - Same call in the `SpanTypes::Thread | Both` branch, after `get_process_thread_list` and only
    when `threads` is non-empty.
  - Capture `self.process_uuid` before the `try_stream!`, and clone `lakehouse` before it is moved
    into `make_session_context`, as for perfetto.
  - Use `query_range.query_range()`. When it is `None` (an unbounded session), skip the call:
    `ThreadSpansView::jit_update` already rejects a missing range.
- Errors propagate. Each per-thread refresh would hit the same failure anyway. In `process_spans`,
  map the error with `DataFusionError::Internal(format!(...))` like the neighbouring calls inside
  `try_stream!`.

### 4. Doc comment

Rewrite the `generate_thread_spans_with_writer` doc comment. It should say that each thread has its
own `thread_spans` instance, and that the shared `blocks` instance is refreshed once by the caller
before the fan-out so the per-thread refreshes only probe it. Drop the claims about JIT locking and
about the loser dropping its write.

```
generate_streaming_perfetto_trace / process_spans
   ├─ get_process_thread_list
   ├─ refresh_thread_spans_blocks(pid, range)   ← once: cold extract happens here
   └─ fan-out: view_instance('thread_spans', stream_id) × N
         └─ refresh_process_blocks(...)          ← same range: probes find units covered
```

## Implementation Steps

1. `jit_partitions.rs`: add `refresh_process_blocks`, reduce `instance_partitions` to
   refresh-then-fetch returning `PartitionCache`, and update both callers.
2. `thread_spans_view.rs`: add `thread_spans_jit_config` and `refresh_thread_spans_blocks`, and use
   the config in `jit_update`.
3. `perfetto_trace_execution_plan.rs`: clone `lakehouse`, thread `process_uuid` through
   `generate_perfetto_trace_stream` and `generate_streaming_perfetto_trace`, pre-refresh before
   `generate_thread_spans_with_writer`, and rewrite its doc comment.
4. `process_spans_table_function.rs`: clone `lakehouse` and capture `self.process_uuid` before the
   `try_stream!`, then pre-refresh in the thread branch, mapping the error to `DataFusionError`.
5. `CHANGELOG.md`: extend the #1822 Unreleased entry with one clause: the thread fan-outs in
   Perfetto traces and `process_spans` refresh the shared `blocks` instance once.
6. `cargo fmt`, `cargo clippy --workspace -- -D warnings`, `cargo test -p micromegas-analytics`.

## Files to Modify

- `rust/analytics/src/lakehouse/jit_partitions.rs`
- `rust/analytics/src/lakehouse/thread_spans_view.rs`
- `rust/analytics/src/lakehouse/perfetto_trace_execution_plan.rs`
- `rust/analytics/src/lakehouse/process_spans_table_function.rs`
- `CHANGELOG.md`

## Trade-offs

- **Pre-refresh in Rust vs. a SQL warm-up query** (`SELECT … FROM view_instance('blocks', pid)
  LIMIT 0` on the session). The SQL route calls `jit_update` with the session's unaligned range.
  That leaves the slice-aligned head uncovered and can pick a different rung, so the per-thread
  refreshes would still duplicate work. Calling the shared range helper guarantees the ranges
  match.
- **Pre-refresh at the fan-out sites vs. a lock in `update_on_demand_view`.** A lock taken before
  the extract fixes every concurrent caller, including joins and simultaneous dashboards. But it is
  a design change with its own questions (lock scope, holding a connection during the extract,
  replicas), tracked in #1844. The pre-refresh removes the regression #1822 introduced, a few
  lines at the two fan-outs it introduced it at.
- **Residual duplication.** The per-thread refreshers all re-extract the open-edge minute
  concurrently. Its probe counts the global `blocks` of every process, and under live ingestion
  the daemon lands a new global partition about every second, so the minute is stale again by the
  time the threads probe it. This happens on every fan-out, not only when the minute rolls over.
  It costs one minute of global `blocks` per thread, not the cold range, and is left to #1844.

## Documentation

No user-facing docs change: SQL behavior and results are identical. The only doc change is the
code comment in step 3.

## Testing Strategy

- No new automated test.
  - The change alters when work happens, not what is written. Existing `thread_spans` and
    perfetto tests keep guarding the output.
  - The range equivalence is structural: both paths call `refresh_process_blocks` with the slice
    from `thread_spans_jit_config()`, so there is no second computation to drift.
  - Observing that N parallel refreshers extract once would take live services. The only failure
    mode is wasted work, with no wrong data, and the manual check below makes it visible.
- `cargo test -p micromegas-analytics` (including `thread_spans_ordering_db_test` where a DB is
  available) passes unchanged.

## Manual Verification

Not automated: counting extracts across concurrent refreshers needs running services and real
ingestion.

1. Run `python3 local_test_env/ai_scripts/start_services.py`. Run a test app that emits thread
   spans from several threads for a few minutes, and wait for the daemon to materialize global
   `blocks`.
2. On a process never queried before, fetch the trace with the Python client (with
   `micromegas-query`, `perfetto_trace_chunks` fails to plan under any projection, `count(*)`
   included):
   `micromegas.connect('grpc://localhost:50051').query("SELECT * FROM perfetto_trace_chunks('<pid>', 'thread', NOW() - INTERVAL '30 minutes', NOW())")`.
3. Expected: in `/tmp/analytics.log`, each closed-minute `[PARTITION_WRITE_COMMIT]
   view=blocks/<pid>` time range appears once, before any `thread_spans` commit. The open-edge
   minute appears up to once per thread (see Residual duplication). Without the pre-refresh, the
   closed minutes also repeat up to once per thread.
4. Repeat with `SELECT count(*) FROM process_spans('<pid>', 'thread')` and `--begin 30m` on another
   fresh process. The expectation is the same.

## Open Questions

None.
