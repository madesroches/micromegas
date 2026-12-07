# Serialize On-Demand Refreshers Before the Extract Plan

**Issue**: https://github.com/madesroches/micromegas/issues/1844
**Follow-up**: https://github.com/madesroches/micromegas/issues/1850 (the same lock for InsertTime
JIT views, per bucket)

## Overview

`update_on_demand_view` refreshes on-demand views optimistically. It probes each unit, runs the
full extract, writes the parquet file, and only then serializes with other writers at insert time.
N concurrent refreshers of a cold instance therefore cost N extracts and N object-store writes per
stale unit. The per-process `blocks` instance (`view_instance('blocks', pid)`) hits this on every
thread fan-out, and dashboards hit it whenever several queries cover the same process. This plan
takes a Postgres advisory lock per (view, instance, unit range) **before** the extract, so one
refresher extracts and the others skip the unit once it commits. It also adds a 1-second freshness
window, so the open-edge minute isn't re-extracted once per waiter just because other processes'
global `blocks` keep landing.

## Current State

- `rust/analytics/src/lakehouse/on_demand_jit.rs`
  - `update_on_demand_view` (l. 588) plans units with `settle_units` (l. 330), snapshots sources
    once with `snapshot_sources` (l. 355), then, for each unit, calls `probe_unit` (l. 400) and
    `write_stale_unit` (l. 427) when the unit is stale. Every unit is judged against the `rows`
    fetched at the start.
  - `judge_unit` (l. 131): `Covered` iff the unit has rows, every row has the current
    `file_schema_hash`, and the summed `source_data_hash` equals the probed count.
  - On a `PartitionOverlapConflict`, `resolve_conflict` (l. 508) re-settles the unit, may grow
    `snapshot_range` and call `snapshot_sources` again, re-probes, and writes once more. A second
    conflict is an error.
  - The probed count comes from the refresher's own source snapshot (`cache`), which does not
    change for the length of the refresh.
- `rust/analytics/src/lakehouse/write_partition.rs`
  - `insert_partition` (l. ~498-540) and `insert_partitions_replacing_transaction` (l. 663-685)
    open a fresh pooled transaction and take `pg_advisory_xact_lock(generate_partition_lock_key(view,
    instance, begin, end))` (l. 418). For an on-demand unit, that key is exactly the unit range:
    `WriteWhole` inserts one partition over `unit.range`, and `Replace` locks `unit.range`.
  - `Partition.updated` is set to `Utc::now()` on the writing host when the file is written
    (l. 1262), and stored in `lakehouse_partitions.updated`.
- `rust/analytics/src/lakehouse/jit_partitions.rs`: `PartitionFreshnessRow` (l. 1083) and
  `fetch_freshness_candidates` (l. 1094) do not read `updated`.
- `rust/ingestion/src/data_lake_connection.rs`: `connect_to_data_lake` (l. 335) builds the pool
  with `pool_options(policy)` (l. 249) and sqlx defaults (`max_connections = 10`,
  `acquire_timeout = 30 s`). `rust/ingestion/src/remote_data_lake.rs` `connect_to_remote_data_lake`
  (l. 46) does the same for the monolith. `LakehouseContext::from_env` (`lakehouse_context.rs:75`)
  calls `connect_to_data_lake` for both flight-sql-srv (`WritablePolicy::Prefer`) and the
  maintenance daemon (`Require`).
- Callers of `update_on_demand_view`: `ProcessBlocksView::jit_update` (`process_blocks_view.rs:209`)
  and `SqlBatchView::jit_update` (`sql_batch_view.rs:351`). Neither needs to change.
- sqlx 0.8.6 pings a connection when it returns to the pool (`sqlx-core/src/pool/connection.rs`,
  `return_to_pool`), which flushes the `ROLLBACK` that a dropped `Transaction` queued. So a
  cancelled query's transaction-scoped advisory lock is released as soon as its connection goes
  back to the pool.

## Design

### 1. A refresh lock that cannot collide with the insert lock

Advisory locks belong to the Postgres session. If the refresher holds the insert key on connection
A and the insert then takes the same key on connection B, the insert waits on its own caller
forever. So the refresh lock gets its own key space:

- In `write_partition.rs`, split `generate_partition_lock_key` into a namespaced hasher:
  `fn partition_lock_key(purpose: LockPurpose, view_set_name, view_instance_id, begin, end) -> i64`
  with `enum LockPurpose { Insert, OnDemandRefresh }`. `purpose` is hashed first. Make it `pub` so
  the tests can check that the two keys differ.

### 2. Try-lock with backoff, holding no connection while waiting

New `pub async fn acquire_refresh_lock(pool, key: i64) -> Result<RefreshLock>` in
`write_partition.rs`. It takes a ready-made key, not a unit, so #1850 can lock InsertTime JIT
buckets with the same helper. The on-demand caller passes
`partition_lock_key(LockPurpose::OnDemandRefresh, view, instance, unit.range.begin, unit.range.end)`.

```
attempt = 0
loop {
    tx = pool.begin()
    SET LOCAL idle_in_transaction_session_timeout = '30min'
    if SELECT pg_try_advisory_xact_lock(key) { return RefreshLock { tx } }
    tx.rollback()                      // gives the connection back
    sleep(refresh_lock_delay(attempt, rand::random::<f64>()))
    attempt += 1
}
```

- `pub fn refresh_lock_delay(attempt: u32, jitter: f64) -> Duration`: `min(50 ms × 2^attempt, 2 s)`
  scaled by `0.5 + 0.5 × jitter`. It is pure, so the schedule is unit-tested. Jitter keeps waiters
  on the same key, within and across replicas, from retrying in lockstep. There is no give-up
  deadline: cancelling the query ends the loop.
- Before calling `acquire_refresh_lock`, the refresher takes an owned permit from a per-process
  `Arc<Semaphore>` (`DataLakeConnection::refresh_lock_permits`, built in `connect_to_data_lake` /
  `connect_to_remote_data_lake` with `max(1, max_connections / 2)` permits, so no new knob). It
  waits for the permit holding no connection, and the permit is stored in the `RefreshLock` and
  released with it. The cap keeps a second acquire (re-settle, existence check,
  `add_file_for_cleanup`, the insert's `db_pool.begin()`) from finding the pool full of lock
  holders. `acquire_refresh_lock` takes the permit's semaphore as an argument so #1850 reuses it.
- `RefreshLock` wraps the `Transaction`. `release(self)` rolls back, since nothing is written in
  it, and logs a warning on failure, since the lock goes away with the session either way. Dropping
  it on cancellation queues the rollback that sqlx flushes on return to the pool (see Current
  State).
- `SET LOCAL` scopes the idle timeout to this transaction, so the holder's connection, idle for the
  length of the extract, survives a server-wide `idle_in_transaction_session_timeout` lower than an
  extract. Deployments need no configuration for it. The 30-minute bound still frees the key if a
  bug ever leaks the transaction.
- `rand` is a workspace dependency (`rust/Cargo.toml`). Add it to `rust/analytics/Cargo.toml`.

### 3. The freshness window and the "rewritten while waiting" rule (`on_demand_jit.rs`)

- `PartitionFreshnessRow` gains `pub updated: DateTime<Utc>`, and `fetch_freshness_candidates`
  selects it. The compiler lists every construction site that needs updating, in code and tests.
- `judge_unit` gains `fresh_after: DateTime<Utc>`. A unit whose rows all have the current schema
  is `Covered` when the counts match, **or** when its rows tile `unit.range` and every one of them
  has `updated >= fresh_after`. Tiling means that, sorted by begin, the rows are contiguous, the first
  begins at `unit.range.begin` and the last ends at `unit.range.end`. A partition's insert range
  equals its spec range, so this is checkable from the rows. Without it, a few finer partitions
  written by a concurrent shorter query (another rung, another lock key) would look covered. Callers pass `Utc::now() - FRESHNESS_WINDOW` (1 s), taken right before
  the probe. This rule is checked for every unit, with or without the lock. It ends the open-edge
  residual of the fan-out: other processes' global `blocks` partitions land about every second,
  so the count moves even when this process added nothing.
- New `pub fn rewritten_since(unit: &Unit, rows: &[PartitionFreshnessRow], seen: &[PartitionFreshnessRow], file_schema_hash) -> bool`.
  It is true when the unit's rows tile `unit.range` (as above), all of them have the current
  schema, and none of them is in `seen`, compared by `(begin_insert_time, end_insert_time, updated)`. `seen` holds the unit's
  rows at probe time. A rewrite of the unit retires every row inside it, so this means another
  writer rewrote the whole unit after this refresher probed it.

### 4. One locked write path for each stale unit

New `async fn write_unit_locked(...) -> Result<LockedOutcome>` in `on_demand_jit.rs`, used both by
the main loop and by `resolve_conflict`'s `Stale` branch:

1. `acquire_refresh_lock(pool, partition_lock_key(LockPurpose::OnDemandRefresh, …, unit.range))`.
2. Re-settle the unit under the lock: `settle_units(pool, view_meta, &[pseudo_bucket], unit.range)`,
   the same call `resolve_conflict` makes today (factor out the pseudo-bucket construction).
3. `pub fn decide_locked(unit, &grown_units, &new_rows, &seen_rows, file_schema_hash, probed_count, fresh_after) -> LockedDecision`
   with `pub enum LockedDecision { Grown, Covered, Write }` (both `pub`, since the tests live in the
   external `analytics/tests/` crate), a pure function:
   - `Grown`: the re-settled unit is not exactly `unit.range`. A concurrent writer wrote a
     differently-ranged, overlapping partition, so this lock key no longer matches.
   - `Covered`: `rewritten_since` holds, or `judge_unit` (with the probe's count and a fresh
     `fresh_after`) says `Covered`.
   - `Write`: anything else.
4. `Write` → `write_stale_unit` as today, with the lock held until the insert has committed. Then
   `release()`.
5. Outcomes: `Written`, `ConcurrentlyCovered` (recorded as `on_demand_jit{outcome="concurrent_covered"}`),
   `Grown`, or `Conflict` (a `PartitionOverlapConflict` from the insert). For `Grown` and
   `Conflict`, the lock is released before returning.

Main loop: for `Grown` and `Conflict`, call `resolve_conflict` as it does for a conflict today.
`resolve_conflict` runs its `settle_units`, optional `snapshot_sources` and re-probe **without**
holding any lock. Its `Stale` branch then
calls `write_unit_locked` on the grown unit, and a second `Grown` or `Conflict` is an error, the
same as the second conflict today.

A unit that went through `write_unit_locked` keeps its `Stale` verdict for `promotion_targets`,
as written units do today, so promotion never uses the start-of-refresh row indices of a unit that
was rewritten.

### 5. Database pool size

The holder pins one pooled connection for the whole extract, and its insert and metadata reads
need others, so the default of 10 starves under the observed peak of 7 concurrent per-process
queries per replica.

- `connect_to_data_lake` and `connect_to_remote_data_lake` gain a `max_connections: u32`
  parameter. Every call site has to choose a value, which the compiler enforces.
- A helper `db_max_connections(default: u32) -> u32` reads `MICROMEGAS_DB_MAX_CONNECTIONS`, warning
  and using `default` on a bad value, following the `MICROMEGAS_METADATA_CACHE_MB` pattern. Every
  service calls it with its own default: 32 for flight-sql-srv and the monolith, 10 for
  `telemetry-ingestion-srv` and the maintenance daemon (10 is sqlx's current default, so nothing
  changes for them). The shared `pool_options` stays unchanged.
- `LakehouseContext::from_env` gains the same parameter. flight-sql-srv
  (`flight_sql_server.rs:271`) and the daemon pass `db_max_connections(...)` with their defaults.
  The monolith, which calls `connect_to_remote_data_lake` then `LakehouseContext::from_connection`,
  passes it to `connect_to_remote_data_lake`, and its one pool serves all roles.
- The refresh-lock semaphore of section 2 is built from the same `max_connections`, and lives on
  `DataLakeConnection` next to `db_pool`, so every refresher in the process shares it.

## Implementation Steps

1. `write_partition.rs`: `LockPurpose` and `partition_lock_key`, with the existing insert call
   sites switched to `LockPurpose::Insert`. Then `refresh_lock_delay`, `RefreshLock`, and
   `acquire_refresh_lock`. Add `rand` to `analytics/Cargo.toml`.
2. `jit_partitions.rs`: add `updated` to `PartitionFreshnessRow` and its query, then fix every
   construction site.
3. `on_demand_jit.rs`: `FRESHNESS_WINDOW`, the `fresh_after` argument of `judge_unit`,
   `rewritten_since`, `decide_locked`, `write_unit_locked`. Rewire the main loop and
   `resolve_conflict`. Add the `concurrent_covered` outcome. Update `judge_unit`'s doc comment
   (l. 127-130): the count rule matches the daemon's `spec_is_up_to_date`, plus the `fresh_after`
   tiling exception.
4. Pool size: `max_connections` on `connect_to_data_lake`, `connect_to_remote_data_lake` and
   `LakehouseContext::from_env`, `db_max_connections(default)`, and every call site. Build the
   `refresh_lock_permits` semaphore from it in `DataLakeConnection`, and take a permit before
   `acquire_refresh_lock` in `write_unit_locked`, held inside `RefreshLock`.
5. Update the docs.
6. Add a `CHANGELOG.md` entry under Unreleased.

## Files to Modify

- `rust/analytics/Cargo.toml`
- `rust/analytics/src/lakehouse/write_partition.rs`
- `rust/analytics/src/lakehouse/jit_partitions.rs`
- `rust/analytics/src/lakehouse/on_demand_jit.rs`
- `rust/analytics/src/lakehouse/lakehouse_context.rs`
- `rust/ingestion/src/data_lake_connection.rs`, `rust/ingestion/src/remote_data_lake.rs`,
  `rust/ingestion/src/web_ingestion_service.rs`
- `rust/public/src/servers/flight_sql_server.rs`, `rust/monolith/src/main.rs`,
  `rust/telemetry-maintenance-srv/src/main.rs`, `rust/telemetry-ingestion-srv/src/main.rs`
  (each passes its own default to `db_max_connections`)
- Tests that build `PartitionFreshnessRow` or call `connect_to_data_lake`: `analytics/tests/*`,
  `ingestion/tests/*`, `public/tests/*`
- `mkdocs/docs/admin/materialized-views.md`, `mkdocs/docs/admin/flight-sql.md`,
  `mkdocs/docs/admin/monolith.md`, the ingestion and maintenance daemon admin docs, `CHANGELOG.md`

## Trade-offs

- **Postgres advisory lock alone vs. in-process single-flight in front of it.** About half of the
  overlapping queries observed in production land on different replicas, so a single-flight would
  need the DB lock behind it anyway. The DB lock alone covers both cases, with a single mechanism.
- **Try-lock and poll vs. blocking `pg_advisory_xact_lock`.** A blocking waiter parks a pooled
  connection for the holder's whole extract (about 35 s for a cold week), and the 30 s acquire
  timeout turns a full pool into a cascade of failures. Polling costs one round trip per attempt
  (about 22 for a 35 s hold) and resumes at most 2 s late.
- **Transaction-scoped vs. session-scoped lock.** A session lock outlives a cancelled query on a
  connection that went back to the pool. The xact lock is released by the rollback that sqlx
  flushes on release.
- **Namespaced refresh key vs. running the insert inside the lock's transaction.** Threading the
  transaction through `PartitionSpec::write`, `write_partition_from_rows` and
  `insert_partitions_replacing` would reuse one key, but it changes a trait that every view
  implements. A separate key costs one hash input.
- **Lock on the exact unit vs. on the whole instance.** An instance lock would make
  `resolve_conflict` unreachable, but it would also serialize disjoint units of the same instance,
  such as two dashboards on different weeks of the same process. The exact-unit lock keeps those
  parallel. The cost is keeping `resolve_conflict` for partial overlaps, which already exists and
  is rare.
- **Re-check under the lock vs. re-probing without the lock between polls.** The probed count
  comes from the refresher's fixed snapshot, so a re-check is only a metadata fetch, and doing it
  once under the lock is enough. Re-checking between polls would add a fetch per poll and a second
  code path. Waiters on an open-edge unit then pass through the lock one after another, each
  holding it for one metadata fetch.

## Decisions

- Add `rewritten_since` on top of the issue's 1 s window: once the backoff reaches its 2 s cap, a
  waiter can notice a commit more than 1 s late, and `Replace` leaves are stamped seconds apart, so
  the window alone would not meet "waiters skip the unit after the holder commits".
- A unit that another writer rewrote while this one waited is accepted, even if that writer's
  source snapshot was older than this refresher's. A refresh already extracts its later units from
  a snapshot that may be minutes old, and the next query catches up.
- Set the idle-in-transaction timeout with `SET LOCAL` in the lock transaction instead of
  documenting a server requirement.
- Make the pool size an env knob rather than a constant: replicas × the limit has to fit under the
  server's `max_connections`, which is 100 by default.
- One `MICROMEGAS_DB_MAX_CONNECTIONS` variable with per-binary defaults (32 for flight-sql-srv and
  the monolith, 10 for ingestion and the daemon), because a high default on ingestion would
  multiply across replicas and lose the pool cap as backpressure.
- Cap refresh-lock holders at half the pool per process so second acquires always find a free
  connection; the pool itself can't distinguish first from second acquires, and the resource that
  deadlocks is per-process.
- Clock skew between writer and reader hosts (`updated` is the writer's `Utc::now()`) is out of
  scope, assuming NTP-synced hosts: writer ahead → units look fresh for skew + 1 s; writer behind
  → the window never fires, but `rewritten_since` still lets waiters skip.
- Don't hold the refresh lock across `snapshot_sources`, so waiters don't also wait on source
  refreshes.
- Read the pool size from the `MICROMEGAS_DB_MAX_CONNECTIONS` env var, not from the
  `settings` table (`rust/public/src/settings.rs`): the pool is built before any setting can be
  read, and sqlx fixes its size at construction.
- No live-DB test: this is wasted work with correct results, not a bug witnessed in the wild
  (repo `CLAUDE.md`). Cross-session locking and cancellation are checked by hand.
- Keep the insert-time advisory lock. For on-demand refreshers it is redundant, since they insert
  exactly the range they locked. But `insert_partition` is shared with the daemon, the JIT views,
  merges and promotion, which take no refresh lock and rely on it to replace each other instead of
  failing with `PartitionOverlapConflict`.
- The pre-extract lock covers on-demand views only. InsertTime JIT views (`measures`,
  `log_entries`, …) carry most per-process traffic and duplicate their own extract the same way.
  #1850 tracks that, locking per bucket and reusing `acquire_refresh_lock`. EventTime JIT views,
  the daemon and merges are left unchanged until a measurement shows duplicate work there.
- Promotion (`promote_closed_buckets`) stays outside the refresh lock. It merges covered rows
  through the insert lock, and duplicate promotions are not what this issue measured.

## Documentation

- `mkdocs/docs/admin/materialized-views.md`, *On-demand views*:
  - The **Cost** bullet: concurrent queries over the same stale bucket, on any replica, share one
    extract. The others wait for it and skip the bucket. A bucket written less than a second ago
    counts as fresh.
  - Add a bullet on connections: each in-progress extract holds one database connection, the
    pool defaults to 32 connections per flight-sql-srv or monolith process and 10 per ingestion or
    maintenance process (`MICROMEGAS_DB_MAX_CONNECTIONS`), at most half of a process's pool can be
    held by extracts at once, and the sum over all replicas and services must fit under the
    server's `max_connections`. That budget also includes flight-sql-srv's dedicated key-store
    pools (up to 3 pools of up to 4 connections each) and the monolith's ingestion-auth pool.
- `mkdocs/docs/admin/flight-sql.md` and `mkdocs/docs/admin/monolith.md`: add
  `MICROMEGAS_DB_MAX_CONNECTIONS` (default 32) to the env-var tables. Add it (default 10) to the
  ingestion and maintenance daemon admin docs' env-var tables.
- `CHANGELOG.md`: the behavior change, the new `MICROMEGAS_DB_MAX_CONNECTIONS` env var, the new
  `on_demand_jit{outcome="concurrent_covered"}` outcome, and no SQL changes. **Minor breaking
  change:** `connect_to_data_lake`, `connect_to_remote_data_lake` and `LakehouseContext::from_env`
  take `max_connections`, `PartitionFreshnessRow` gains `updated`, and `judge_unit` takes
  `fresh_after`.

## Testing Strategy

No-DB unit tests, under `rust/analytics/tests/`:

- `on_demand_jit_tests.rs`
  - `judge_unit`: count mismatch with every row at or after `fresh_after` → `Covered`; one row
    before it → `Stale`; recent rows under an old schema → `Stale`; a unit with no rows → `Stale`;
    a count mismatch with recent rows that do not tile `unit.range` (gap, short start or end) →
    `Stale`; the existing count-match cases are unchanged.
  - `rewritten_since`: every row new → true; one row also in `seen` → false; no rows → false; a
    new row under an old schema → false; same range but different `updated` → counts as new; new rows covering only part of the unit,
    with empty `seen` → false.
  - `decide_locked`: a grown unit → `Grown`; a rewritten unit → `Covered`, even when counts
    differ and `updated` is older than the window; unchanged rows with a matching count →
    `Covered`; unchanged rows with a mismatched count → `Write`.
- `write_partition_tests.rs`
  - refresh-lock permits: a helper computing the permit count gives `max(1, n / 2)` (1 for n = 1,
    16 for n = 32).
  - `refresh_lock_delay`: 50 ms at attempt 0 with jitter 1.0, half that with jitter 0.0, doubling
    per attempt, capped at 2 s, no overflow at large attempts.
  - `partition_lock_key`: `Insert` and `OnDemandRefresh` give different keys for the same view,
    instance and range. This pins the deadlock fix.

## Manual Verification

Lock behavior across sessions, connection usage while waiting, and release on cancellation depend
on Postgres, so the repo rule keeps them out of automated tests.

1. `python3 local_test_env/ai_scripts/start_services.py`, then
   `python3 local_test_env/ai_scripts/run_generator.py` (one finite run of 5000 tasks on 8 threads).
   `start_services.py` sets `MICROMEGAS_TELEMETRY_URL` and `MICROMEGAS_FLUSH_PERIOD=5`, so the
   services send their own telemetry and global `blocks` keep landing after the generator exits.
2. Pick the generator's process, which has several threads:
   `micromegas-query "SELECT process_id FROM processes WHERE exe LIKE '%generator%' ORDER BY start_time DESC LIMIT 1" --begin 1h`.
3. Fire 8 concurrent `micromegas-query "SELECT count(*) FROM view_instance('blocks', '<pid>')" --begin 1h`
   calls from a Python script, using thread-pool workers. Expected: in `/tmp/analytics.log`, one
   `[PARTITION_WRITE_START] view=blocks/<pid>` per unit, not one per query. The
   `on_demand_jit{outcome="concurrent_covered"}` counter rises by about 7 per unit. Read it with
   `SELECT time, value, properties FROM view_instance('measures', '<flight-sql-srv pid>') WHERE name = 'on_demand_jit'`,
   filtering on the `outcome` property.
4. While step 3 runs, in `psql`: `SELECT state, count(*) FROM pg_stat_activity GROUP BY state;`.
   Expected: `idle in transaction` stays at about the number of distinct units being extracted,
   not the number of queries.
5. Open a Perfetto trace of that process, or run `process_spans` over it. Expected: the open-edge
   minute of `blocks/<pid>` is written once, not once per thread.
6. Start a cold 7-day query of `view_instance('blocks', '<other pid>')` and cancel it with
   Ctrl-C during the extract. Expected: no `idle in transaction` session remains for it in
   `pg_stat_activity` within a second (ingestion and the daemon also take advisory locks, so a
   total `pg_locks` count is not 0), and a new query on the same instance starts its extract
   immediately.

## Open Questions

None.
