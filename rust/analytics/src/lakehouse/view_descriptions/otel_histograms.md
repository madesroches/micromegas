One row per OpenTelemetry Histogram or ExponentialHistogram data point received over OTLP. Available as a global table and per process through `view_instance('otel_histograms', '<process_id>')`.

- Native (non-OTLP) metrics never appear here; they are in `measures`.
- `count`, `sum`, `min` and `max` are plain columns (`sum`, `min` and `max` are NULL when the producer omits them). `kind` is `histogram` or `exponential_histogram`.
- The bucket layout is in the opaque `histogram` column. Pass it to `count_from_histogram`, `sum_from_histogram`, `quantile_from_histogram`, `expand_histogram` and `sum_histograms`; use `jsonb_format_json(otel_histogram_to_jsonb(histogram))` to inspect it. `variance_from_histogram` returns NULL for it.
- `aggregation_temporality` is 1 for delta and 2 for cumulative. Delta points can be merged directly with `sum_histograms`; for cumulative series merge only the latest point per series.
- `sum_histograms` fails when merging explicit histograms with different bucket bounds, or an explicit with an exponential histogram: group by `name` (and the bucket layout) first.
- Filter on `name` first and bound the query with a time range. `properties` and `process_properties` are JSONB; read them with `property_get(properties, 'key')`.
- Joins: `process_id` to `processes`, `stream_id` to `streams`, `block_id` to `blocks`.

```sql
SELECT date_bin('1 minute', time) AS minute,
       quantile_from_histogram(sum_histograms(histogram), 0.95) AS p95
FROM otel_histograms
WHERE name = 'http.server.request.duration' AND aggregation_temporality = 1
GROUP BY minute
ORDER BY minute
LIMIT 100;
```
