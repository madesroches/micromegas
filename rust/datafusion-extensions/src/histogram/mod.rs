/// Estimate quantiles based on a histogram
pub mod quantile;

/// Histogram data structures and aggregate function
pub mod histogram_udaf;

/// Merge a column of histograms of the same shape
pub mod sum_histograms_udaf;

/// Histogram accumulation
pub mod accumulator;

/// Get the count & sum of the values in the histogram
pub mod accessors;

/// Compute variance from running sum and sum of squares in the histogram
pub mod variance;

/// Expand a histogram struct into rows of (bin_center, count)
pub mod expand;

/// Versioned binary encoding of OTLP histogram data points
pub mod otel_codec;

/// Merge OTLP histograms (`sum_histograms` over `otel_histograms.histogram`)
pub mod otel_merge;

/// Decode an OTLP histogram blob into JSONB
pub mod otel_to_jsonb;
