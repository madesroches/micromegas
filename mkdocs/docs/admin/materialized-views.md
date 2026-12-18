# Materialized Views

An admin can define a new, eagerly materialized view set at runtime with a SQL DDL statement,
instead of editing server code and redeploying. The definition is stored in Postgres; both
`flight-sql-srv` and `telemetry-maintenance-srv` pick it up on a short interval, so the
maintenance daemon starts materializing it and FlightSQL starts answering queries against it,
both without a restart. A view defined without `update_group` is [on-demand](#on-demand-views)
instead: the daemon never touches it, and queries materialize the partitions covering their own
time range.

For guidance on keeping a view cheap to maintain and query, see [Designing Efficient Views](efficient-views.md).

The unit being defined is exactly the same kind of view the built-in `log_stats` table is: a
query that extracts rows into a partition (`extract_query`), a query that checks whether the
source data has changed since the last materialization (`count_src_query`), and a query that
merges multiple partitions into the table a user actually queries (`merge_partitions_query`). In
fact, `log_stats` itself is defined this way — it ships as a row in the same table a
`CREATE MATERIALIZED VIEW` statement writes to, and an admin may inspect, replace, or drop it like
any other definition.

## Creating and dropping a view

From the web app, `CREATE` and `DROP MATERIALIZED VIEW` run only in a notebook with [admin mode](web-app.md#admin-mode) on. The [View Sets admin page](web-app.md#view-sets) creates, edits and drops definitions without writing the DDL by hand.

```sql
CREATE [OR REPLACE] MATERIALIZED VIEW <name> WITH (
  extract_query = $$
    SELECT date_bin('1 minute', time) as time_bin, target, count(*) as count,
           arrow_cast(max(audience), 'Dictionary(Int32, Utf8)') as audience
      FROM log_entries
     WHERE insert_time >= '{begin}' AND insert_time < '{end}'
     GROUP BY time_bin, target, audience
  $$,
  count_src_query = $$
    SELECT sum(nb_objects) as count FROM blocks
     WHERE insert_time >= '{begin}' AND insert_time < '{end}'
  $$,
  merge_partitions_query = $$
    SELECT time_bin, target, sum(count) as count, audience
      FROM {source} GROUP BY time_bin, target, audience
  $$,
  update_group           = 4000,
  time_column            = 'time_bin',
  source_partition_delta = '1 day',
  merge_partition_delta  = '1 day',
  merge_sort_order       = 'time_bin, target'
);

DROP MATERIALIZED VIEW [IF EXISTS] <name>;
```

Both statements require an authenticated admin — the same gate as `retire_partitions()` and the
other admin-gated functions in [Admin SQL Functions](functions-reference.md). A non-admin caller
gets a permission-denied error.

Each query is a `WITH` option rather than a statement body, so all three are dollar-quoted
(`$$...$$`) string literals — the recommended form, since these queries almost always contain
single quotes (`'{begin}'`, a string literal in a `WHERE` clause, ...) that a plain
`'...'`-quoted literal would otherwise force you to double. A single-quoted literal works too,
if you prefer it and have no embedded quotes to escape.

### Options

| Option | Required | Meaning |
|---|---|---|
| `extract_query` | Yes | Extracts one partition's worth of rows for the time range being materialized |
| `count_src_query` | Yes | Counts the underlying source rows or source partitions, to detect a stale partition. For a daemon-updated view it must count a raw, `insert_time`-bearing source table (typically `blocks`), or the partitions of one through `view_partitions_for_insert_range` — never the view's own extract source, and never another materialized view (a DDL view; the built-in views such as `log_entries` are not meant by this). An on-demand view instead counts the rows of the table its extract reads, or the partitions of that source through `view_partitions_for_insert_range`, see [On-demand views](#on-demand-views) |
| `merge_partitions_query` | Yes | Combines multiple partitions (and answers a query spanning more than one) — `{source}` is the placeholder for the partition set being merged |
| `update_group` | No | Where this view sits in the daemon's materialization order. Must be a number strictly greater than the `update_group` of every view this definition reads (a view set named only in `view_partitions_for_insert_range` is not checked, see [Author obligations](#author-obligations-not-enforced-but-easy-to-get-wrong)) — the daemon materializes in ascending group order, which orders daemon-updated views. There is no default and no automatic inference. Omit it to make the view [on-demand](#on-demand-views) |
| `time_column` | Yes, unless both of the two below are given | The event-time column bounding each partition |
| `min_time_column` / `max_time_column` | No | Override `time_column` individually, if the minimum and maximum event-time bounds come from different columns |
| `source_partition_delta` | No (default `'1 day'`) | How wide a fresh partition may be, as `'<n> <unit>'` (`second(s)`, `minute(s)`, `hour(s)`, `day(s)`). Rejected on an on-demand view, which uses `max_jit_src_data` instead |
| `merge_partition_delta` | No (defaults to `source_partition_delta`) | How wide a merged partition may be. Rejected on an on-demand view, which uses `max_jit_src_data` instead |
| `max_jit_src_data` | No (default `'1 GB'`) | On-demand views only, rejected with `update_group`. The most source data, as `'<n> <unit>'` with `B`, `KB`, `MB` or `GB` (case insensitive, base 1024), that writing one partition may read. See [On-demand views](#on-demand-views) |
| `merge_sort_order` | No | Comma-separated column list the merged output is sorted by. Switches the merge from a sequential concatenation to a k-way sort-merge, which a re-aggregating merge needs; see [Designing Efficient Views](efficient-views.md) |
| `description` | No | Markdown usage guide, served to every caller in the `description` column of [`list_view_sets()`](functions-reference.md#list_view_sets). Must not be empty |

An unrecognized option name is rejected outright rather than silently ignored.

### Describing a view

`description` tells people and AI agents what the view contains, how it relates to other views and
which filters to use. Use a tagged dollar-quoted literal such as `$md$...$md$`, so the text may
itself contain `$$`:

```sql
CREATE OR REPLACE MATERIALIZED VIEW error_counts WITH (
  description = $md$
Per-minute error counts by `exe`, pre-aggregated from `log_entries` (level <= 2).
Cheap to scan over days; prefer it to `log_entries` for trends.
$md$,
  extract_query = $$ ... $$,
  ...
);
```

A change to the description alone updates the view without rebuilding any partition. Every caller
that can run queries can read descriptions, so never put secrets in one.

With `merge_sort_order`, the merge query must not need an input order beyond the declared one:
an `ORDER BY` inside an aggregate such as `array_agg(x ORDER BY y)` adds a sort that survives in
the plan, and the merge then buffers its whole input instead of streaming. The result is still
correct, so nothing fails at `CREATE` time; run
[`check_view_merge()`](functions-reference.md#check_view_mergeddl), or `micromegas-views plan`, which
calls it, to find out.

## On-demand views

A definition without `update_group` is an on-demand view. The maintenance daemon never
materializes it. A query that reads it fills and refreshes the partitions covering the query's own
time range, so nothing is materialized for ranges nobody reads.

- **A query time range is required.** Reading an on-demand view with no time range fails with
  "`<name>` is an on-demand view and needs a query time range (pass begin/end with the query)",
  rather than answering from whatever partitions earlier queries left behind.
- **Partition sizes follow the query range, bounded by `max_jit_src_data`.** The range is cut
  into buckets of 1 minute, 5 minutes, 15 minutes, 30 minutes, 1 hour, 6 hours or 1 day,
  whichever gives roughly 24 buckets. Closed buckets are written at that size; only the newest
  edge is written as finer buckets down to one minute, and the last 90 seconds are treated as
  still open. Each bucket is checked with `count_src_query` and rewritten only when its count no
  longer matches, so a repeated query only refreshes the newest edge. A bucket made of finer
  partitions that tile it is also covered when each partition still matches its own count. Closed history is merged
  into the query's bucket size by later queries.
- **A partition never reads more than `max_jit_src_data` of source data.** The source data of a
  bucket is estimated from the sizes of the partitions the extract reads. When a stale bucket
  is over the cap it is rewritten as finer buckets, as coarse as still fit, down to 1 minute. A
  1-minute bucket is written even when it is over the cap, logged as a warning and counted as
  `on_demand_jit{outcome="over_cap"}`. The finer partitions replace the stale ones in a single
  commit, however coarse the stale ones were, so readers never see a gap. A merge of closed
  history is capped twice: the merged partition must not exceed the cap in bytes, and rebuilding
  it must not read more than the cap in source data. A merge that would go over splits into
  finer ones.
- **Cost.** The reader who asks pays: one count query per bucket, plus the extract of every stale
  one, before the query itself runs. Probes run up to 8 at a time; a count over source rows reads
  them on every query, a count over source partitions reads only metadata (next bullet). A dense
  stale range costs one probe per bucket and one write per finer partition it is rewritten as.
  Concurrent queries over the same stale bucket, on any replica, share one extract: the others
  wait for it and skip the bucket. A bucket written less than a second ago counts as fresh.
- **Connections.** Each in-progress extract holds one database connection, and so does an
  in-progress extract of a per-process view (`measures`, `log_entries`, ...); concurrent queries on
  the same process share each bucket's extract. The pool defaults to
  32 connections per `flight-sql-srv` or monolith process and 10 per ingestion or maintenance
  process (`MICROMEGAS_DB_MAX_CONNECTIONS`). A pool full of extracts makes other queries wait for
  one to finish, and the sum over all replicas and services must fit under the server's
  `max_connections`. That budget also includes the dedicated key-store pools (up to 4 dedicated
  pools of 4 connections each for `flight-sql-srv` and the monolith, plus `telemetry-ingestion-srv`'s
  auth pool).
- **`count_src_query` counts the rows (or partitions) of the tables the extract reads**, not `blocks`. For
  example, for an extract over `log_entries`:

  ```sql
  count_src_query = $$
    SELECT count(*) AS count FROM log_entries
    WHERE insert_time >= '{begin}' AND insert_time < '{end}'
  $$
  ```

  The daemon writes `blocks` before `log_entries`, so a count over `blocks` can run ahead of the
  rows and keep a short partition looking fresh for good.

  Over a dense source, counting its partitions instead reads no parquet:

  ```sql
  count_src_query = $$
    SELECT COALESCE(SUM(num_rows), 0) AS count
    FROM view_partitions_for_insert_range('log_entries', 'global', '{begin}', '{end}')
  $$
  ```

  A source partition that straddles a bucket's edge counts whole in each bucket, so the count is
  not additive across partitions. The first read after the daemon merges a source hour rewrites
  each bucket narrower than the hour once, out of the merged file; switching an existing view to
  this form rewrites each bucket once. A daemon-updated view may use it too; where a source
  partition straddles its partitions, the daemon leaves the range unmerged at
  `source_partition_delta` granularity (each pass re-counts it). The view set a partition count
  names must sit in a lower `update_group` than a daemon-updated view that counts it, and must not
  be an on-demand view (author obligations, like the existing count-source rule); validation
  checks neither.
- **Chaining.** An on-demand view may read other on-demand views; they are brought up to date
  first. A daemon-updated view cannot read an on-demand one. For a chained view, the count is
  over the raw table the upstream on-demand view extracts from (for example `log_entries`) over
  `{begin}`/`{end}`, not over the upstream view, which has no reliable `insert_time`. The extract
  must filter on the upstream view's event-time column (see
  [Author obligations](#author-obligations-not-enforced-but-easy-to-get-wrong)): the buckets are
  often finer than the upstream partitions, and partition scoping matches by overlap.
- **Late inserts.** Source rows inserted after the end of a query's range are not read by that
  query, even if their event time is inside it. A later query whose range covers their insert
  time picks them up.
- **Backfill and repair** are queries over the range; `materialize_partitions` and
  `regenerate_partitions` reject on-demand views.
- On a read-only connection, a query whose range is already fully materialized succeeds; one that
  needs a write fails with an error naming the view.

## What is checked at `CREATE` time

The three queries are planned and inspected before the definition is written anywhere, so a
mistake that would otherwise only surface on the daemon's first materialization attempt — or,
worse, never surface as an error at all — is caught immediately instead:

- The extract query must plan (this also yields the view's schema).
- The schema must carry an `audience` column or a `process_id` column, of a string type, so
  non-admin queries can be filtered by audience. Without one, the table would silently serve
  every row to every caller.
- The merge query must plan against the extract query's schema, and its output columns must
  agree with it (names, types, and order — not nullability).
- The count query must produce a single `count` column of integer type.
- The extract query must not optimize to an always-empty result (for example contradictory
  filters such as `level > 5 AND level < 3`), since the view could never materialize a row.
- The count query must reference both `{begin}` and `{end}`; the merge query must reference
  `{source}`.
- Neither the extract, merge, nor count query may call a volatile function (`now()`,
  `random()`) — its result would otherwise be frozen into a partition, or corrupt freshness
  detection, instead of being recomputed each time.
- None of the three may reference a mutating admin function (`retire_partitions`,
  `materialize_partitions`, `regenerate_partitions`, `deny_queries`) or a per-instance table
  function (`view_instance`, `process_spans`, `perfetto_trace_chunks`) — storing a call to one of
  these would re-run it on every daemon tick.
- `update_group` must be strictly greater than the group of every other view set the definition
  reads. The check is skipped for an on-demand view, and a view with an `update_group` that reads
  an on-demand view is rejected. A view set named only in `view_partitions_for_insert_range` is not resolved by
  these checks (see [Author obligations](#author-obligations-not-enforced-but-easy-to-get-wrong)).
- If `merge_sort_order` is given, it must actually apply to the extract query.
- The resolved time column(s) must exist in the extract query's schema and be nanosecond
  timestamps.
- No embedded DDL or DML (e.g. `CREATE EXTERNAL TABLE`, `COPY ... TO`) is allowed inside any of
  the three queries.

A `CREATE OR REPLACE` or a `DROP` is additionally validated against every other definition in the
deployment: if dropping or replacing a view would break a *different* view that reads it, the
statement is refused and the error names the definition it would have broken. There is no
`CASCADE` — drop the dependent first.

## What a redefinition means

A view's stored schema hash is derived purely from its inferred Arrow schema, not from the text
of its queries. So a `CREATE OR REPLACE` that changes the *output schema* self-invalidates: the
new schema hashes differently, and existing partitions (with the old hash) simply stop being
read. Query the view again — after the daemon or an explicit `materialize_partitions()` call
fills in fresh partitions (queries fill an on-demand view) — and only new-schema data comes back.

A `CREATE OR REPLACE` that changes *content* without changing the output schema (a widened
filter, a different `date_bin` interval, a different source view) does **not** self-invalidate:
the existing partitions are still schema-compatible, so the view keeps serving a mix of
old-definition and new-definition data until an admin explicitly reclaims the old partitions with
`retire_partitions(...)` (or, for the schema-changed case,
`micromegas.admin.retire_incompatible_partitions()`) and re-materializes the range with
`materialize_partitions(...)`. For an on-demand view, recovery is `retire_partitions(...)`
followed by a query over the range.

Two timing races follow from this, both accepted trade-offs of a design that reloads on an
interval rather than synchronously everywhere:

- After a `DROP`, a replica of the maintenance daemon that has not yet reloaded the new
  definition set can still write a partition for the dropped view for a short window. Recreating
  the same name shortly after a drop should be followed by an explicit `retire_partitions()` call
  to clean up any such orphan.
- After a content-only `CREATE OR REPLACE`, a lagging daemon replica can still write, into a
  range an admin just retired and rebuilt under the new definition, a partition under the *old*
  definition — and since the schema hash is unchanged, it is indistinguishable from legitimate
  new-definition data. Wait for the reload interval to elapse everywhere before retiring and
  rebuilding a range after a content-only replace.

## Author obligations (not enforced, but easy to get wrong)

A few properties can't be checked from a query's structure alone, so they are left as documented
conventions instead:

- The extract query need not filter on `{begin}`/`{end}` at all (a materialized partition is
  already scoped by the range being extracted), but because that scoping matches by *overlap*, a
  wider partition may be scanned in full — so an extract query that does not filter on the range
  explicitly must be idempotent under seeing extra rows (e.g. a `GROUP BY` using `max`/
  `first_value` rather than `count(*)`, which would double-count).
- Any range filter belongs on `insert_time` (when to materialize), not on the event-time column
  (what the row is about) — except when reading another materialized view, where the source has
  no reliable `insert_time` of its own and the event-time column is filtered instead. In that
  case, a row that lands late in the upstream view's own partitions, after the downstream view
  has already covered that time range, is not picked up until the downstream range is
  re-materialized.
- A view set named in `view_partitions_for_insert_range` must sit in a lower `update_group` than
  a daemon-updated view that counts it; the `CREATE`-time check does not resolve it.
- A view set named in `view_partitions_for_insert_range` must never be an on-demand view: it is
  not refreshed before the count, and its partitions are reshaped per query, so the counting
  view would keep being rewritten.
- The merge query's aggregates must be composable over already-aggregated rows — `sum(count)`,
  never `count(*)`; carry `sum` and `count` separately and divide at read time rather than
  averaging an average.
- Querying `<name>` runs `merge_partitions_query` over the partitions the query range selects; the
  unmerged partitions are readable as `__<name>__partitions`. A view whose merge query
  re-aggregates by its grain returns one row per grain key even before the daemon merges
  partitions.
- Every row's audience/process_id column must be non-`NULL` — a `NULL` is filtered out for every
  non-admin caller silently, with no error.

## Introspection

- `list_view_sets()` includes every DDL-defined view set alongside the built-in ones, since it
  simply walks whatever is currently loaded.
- [`list_view_set_definitions()`](functions-reference.md#list_view_set_definitions) lists every row in
  Postgres directly, including one that failed to load — so it is the way to see a definition
  `list_view_sets()` doesn't know about — plus the built-in view sets (`source = 'builtin'`), with
  their `update_group`.
- [View Sets as Code](views-as-code.md) manages a directory of `.sql` files against this table
  with a `plan`/`apply`/`pull`/`list`/`show` workflow, instead of hand-writing DDL statements.

## Related settings

See the `MICROMEGAS_VIEW_DEFINITION_REFRESH_SECONDS` and `MICROMEGAS_STATIC_TABLES_URL` entries
in [Maintenance Daemon](maintenance.md) and [FlightSQL](flight-sql.md) for the reload interval and
the static-tables resolution both roles share.
