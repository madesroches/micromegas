# Designing Efficient Views

This page covers what makes a [materialized view](materialized-views.md) cheap to maintain and to
query: the merge strategy, the memory a merge holds, the sort columns, the partition deltas, and
the cost of the extract. The option reference stays in [Materialized Views](materialized-views.md);
this page gives the reasons behind the choices.

## Choosing the merge strategy

Without `merge_sort_order`, a merge is a **concatenation**: every input partition goes into one
file group, read by one sequential reader, and the output is the inputs back to back. With
`merge_sort_order`, it is a **sort-merge**: one ordered reader per input partition, combined by a
k-way merge.

- For a pass-through merge (`SELECT * FROM {source}`), concatenation is the cheap choice, even over
  many GB. It uses one reader and does not hold the inputs in memory.
- Declare `merge_sort_order` when the merge re-aggregates (`GROUP BY`). Over unordered input, an
  aggregate holds every group in memory; over the sort-merged input it streams.
- Declare it also when readers benefit from sorted output.

Declaring the option does not guarantee a sort-merge. It applies only when every input partition
certifies the sort order; otherwise the merge falls back to concatenation. Partitions written
before the option was added are one example.

## The cost of the sort-merge

In a daemon merge, peak memory is roughly the number of input partitions (k) times one batch times
the row width. Each of the k streams holds at least one decoded batch, and a partition with fewer
rows than a batch is held whole. The default batch size is 8,192 rows (see the
`datafusion.execution.batch_size` setting in [FlightSQL Server](flight-sql.md)).

For example, 60 one-minute partitions of 5,000 rows each, at 2 KB per row, hold about
60 x 5,000 x 2 KB = 600 MB, although they may take only a few MB on disk once compressed.

k depends on the daemon's merge ladder. Passes run at 1 second, 1 minute, 1 hour and 1 day widths.
A pass wider than `source_partition_delta` (extract) or `merge_partition_delta` (merge) works on
sub-ranges of that delta instead. In steady state a merge has k of at most 60 (seconds into a
minute, minutes into an hour) or at most 24 (hours into a day). A missed or failed pass leaves
finer partitions that the next wider pass merges directly, so k can be far larger, up to 3,600
one-second partitions in an hour pass.

The formula describes daemon merges. A query over the view runs the merge query in the normal
query session, which is not guaranteed a streaming sort-merge even with `merge_sort_order`. Its
partition count, set by `merge_partition_delta`, still decides how many files it reads and how many
readers run concurrently.

The `MICROMEGAS_DATAFUSION_MEMORY_BUDGET_MB` row in [Maintenance Daemon](maintenance.md) explains
how many readers each strategy opens.

## Row width

Row width multiplies the sort-merge's peak memory, so wide columns (dense histograms, large
payloads such as `msg`) show up as merge memory.

This is a trade-off, not a rule to minimize columns. Adding columns (parsed fields, scalar JSON
fields promoted out of `jsonb`, pre-aggregated values) can make a view much cheaper to query than
its source. Weigh what readers save against what each merge holds.

## Picking the sort columns

Start with the merge's `GROUP BY` keys, then the columns readers filter on, in that order.

The merge aggregates must not need an order beyond the declared one; see
[Describing a view](materialized-views.md#describing-a-view). Run `micromegas-views plan --strict`
in CI (see [View Sets as Code](views-as-code.md)) or
[`check_view_merge()`](functions-reference.md#check_view_mergeddl) to catch it.

## Sizing the partition deltas

`source_partition_delta` is the widest insert-time range a single extract covers. Lower it for
high-volume sources.

`merge_partition_delta` sets the widest partition the daemon writes (the larger of the two deltas,
capped by the 1-day pass). A larger value means fewer partitions per query, so fewer files and
concurrent readers, at the cost of a bigger daemon merge. `1 day` suits a low-volume aggregate,
`1 hour` a high-volume view.

## Extract-side cost

Filter the range on `insert_time`, except when reading another materialized view; see
[Author obligations](materialized-views.md#author-obligations-not-enforced-but-easy-to-get-wrong).

A daemon-updated view counts `blocks` in `count_src_query`; an on-demand view counts the table its
extract reads (see [On-demand views](materialized-views.md#on-demand-views)). Either may count
source partitions instead of rows through `view_partitions_for_insert_range`. For an on-demand
view over a dense source (`measures`, `log_entries`), prefer it: the count reads only partition
metadata, where a row count reads the `insert_time` column of every row in the bucket.

Reuse an existing valid `update_group` (strictly greater than that of every view it reads) rather
than inventing a new one. Views can share a group, and each distinct group adds one partition-list
query to every daemon pass.

## Daemon-updated or on-demand

Omit `update_group` when a view is read rarely or over narrow ranges. Nothing is materialized for
ranges nobody reads, and the reader pays instead. Keep the view daemon-updated when it is read
often or feeds dashboards over long ranges. `max_jit_src_data` bounds the source read for one
on-demand partition. See [On-demand views](materialized-views.md#on-demand-views) for the
mechanics.
