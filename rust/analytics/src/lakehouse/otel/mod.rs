/// Helpers for OTel attribute / `AnyValue` → JSONB translation
pub mod attrs;
/// `BlockObjectDecoder` implementations for OTLP logs/metrics/traces, used by `parse_block`
pub mod block_decoders;
/// Implementation of `BlockProcessor` for OTel histograms (Histogram / ExponentialHistogram → otel_histograms)
pub mod histograms_block_processor;
/// Arrow schema for the otel_histograms view
pub mod histograms_table;
/// Batch + JIT view of OTel histogram data points
pub mod histograms_view;
/// Implementation of `BlockProcessor` for OTel logs
pub mod logs_block_processor;
/// Implementation of `BlockProcessor` for OTel metrics (Sum / Gauge → measures)
pub mod metrics_block_processor;
/// Implementation of `BlockProcessor` for OTel spans
pub mod spans_block_processor;
/// Arrow schema for the otel_spans view
pub mod spans_table;
/// JIT-only per-process view of OTel spans
pub mod spans_view;
