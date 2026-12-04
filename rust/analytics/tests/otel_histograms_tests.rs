//! Tests for `OtelHistogramsBlockProcessor`: OTLP Histogram / ExponentialHistogram data points
//! become `otel_histograms` rows whose `histogram` blob round-trips through the codec.

use datafusion::arrow::array::{
    Array, BinaryArray, DictionaryArray, Float64Array, Int32Array, StringArray,
    TimestampNanosecondArray, UInt64Array,
};
use datafusion::arrow::datatypes::Int32Type;
use datafusion::arrow::record_batch::RecordBatch;
use micromegas_analytics::lakehouse::block_partition_spec::{BlockProcessor, SkipBlockProcessor};
use micromegas_analytics::lakehouse::otel::histograms_block_processor::OtelHistogramsBlockProcessor;
use micromegas_analytics::lakehouse::otel::histograms_table::otel_histograms_table_schema;
use micromegas_datafusion_extensions::histogram::otel_codec::{
    ExpBuckets, OtelBuckets, OtelHistogram,
};
use opentelemetry_proto::tonic::common::v1::InstrumentationScope;
use opentelemetry_proto::tonic::metrics::v1::{
    AggregationTemporality, DataPointFlags, ExponentialHistogram, ExponentialHistogramDataPoint,
    Gauge, Histogram, HistogramDataPoint, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics,
    exponential_histogram_data_point::Buckets, metric,
};
use prost::Message;
use std::sync::Arc;

mod test_helpers;
use test_helpers::{make_in_memory_blob_storage, make_source_block};

fn metric(name: &str, unit: &str, data: metric::Data) -> Metric {
    Metric {
        name: name.to_string(),
        description: String::new(),
        unit: unit.to_string(),
        metadata: vec![],
        data: Some(data),
    }
}

fn resource_metrics(metrics: Vec<Metric>) -> ResourceMetrics {
    ResourceMetrics {
        resource: None,
        scope_metrics: vec![ScopeMetrics {
            scope: Some(InstrumentationScope {
                name: "test-scope".to_string(),
                version: String::new(),
                attributes: vec![],
                dropped_attributes_count: 0,
            }),
            metrics,
            schema_url: String::new(),
        }],
        schema_url: String::new(),
    }
}

fn histogram_point(time: u64) -> HistogramDataPoint {
    HistogramDataPoint {
        attributes: vec![],
        start_time_unix_nano: 0,
        time_unix_nano: time,
        count: 6,
        sum: Some(21.0),
        bucket_counts: vec![1, 2, 3],
        explicit_bounds: vec![1.0, 5.0],
        exemplars: vec![],
        flags: 0,
        min: Some(0.5),
        max: Some(9.0),
    }
}

fn exp_point(time: u64) -> ExponentialHistogramDataPoint {
    ExponentialHistogramDataPoint {
        attributes: vec![],
        start_time_unix_nano: 500,
        time_unix_nano: time,
        count: 6,
        sum: None,
        scale: 2,
        zero_count: 1,
        positive: Some(Buckets {
            offset: -1,
            bucket_counts: vec![2, 3],
        }),
        negative: None,
        flags: 0,
        exemplars: vec![],
        min: None,
        max: None,
        zero_threshold: 0.25,
    }
}

fn histogram_metric(name: &str, points: Vec<HistogramDataPoint>) -> Metric {
    metric(
        name,
        "ms",
        metric::Data::Histogram(Histogram {
            data_points: points,
            aggregation_temporality: AggregationTemporality::Delta as i32,
        }),
    )
}

fn exp_metric(name: &str, points: Vec<ExponentialHistogramDataPoint>) -> Metric {
    metric(
        name,
        "s",
        metric::Data::ExponentialHistogram(ExponentialHistogram {
            data_points: points,
            aggregation_temporality: AggregationTemporality::Cumulative as i32,
        }),
    )
}

async fn process(rm: ResourceMetrics) -> Option<RecordBatch> {
    let blob_storage = make_in_memory_blob_storage();
    let src_block = make_source_block(&blob_storage, rm.encode_to_vec(), 1, "otlp/v1/metrics")
        .await
        .expect("make_source_block");
    OtelHistogramsBlockProcessor {}
        .process(blob_storage, src_block)
        .await
        .expect("process must not fail")
        .map(|row_set| row_set.rows)
}

fn dict_strings(batch: &RecordBatch, col: &str) -> Vec<String> {
    let dict = batch
        .column_by_name(col)
        .unwrap_or_else(|| panic!("{col} column"))
        .as_any()
        .downcast_ref::<DictionaryArray<Int32Type>>()
        .unwrap_or_else(|| panic!("{col} is a dictionary array"));
    let values = dict
        .values()
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("dictionary values are strings");
    dict.keys()
        .iter()
        .map(|k| values.value(k.expect("no nulls") as usize).to_string())
        .collect()
}

fn typed<'a, T: 'static>(batch: &'a RecordBatch, col: &str) -> &'a T {
    batch
        .column_by_name(col)
        .unwrap_or_else(|| panic!("{col} column"))
        .as_any()
        .downcast_ref::<T>()
        .unwrap_or_else(|| panic!("{col} has the expected array type"))
}

fn decode_blob(batch: &RecordBatch, row: usize) -> OtelHistogram {
    OtelHistogram::decode(typed::<BinaryArray>(batch, "histogram").value(row)).expect("decode")
}

#[tokio::test]
async fn histogram_and_exponential_points_become_rows_and_gauges_are_ignored() {
    let gauge = metric(
        "g",
        "",
        metric::Data::Gauge(Gauge {
            data_points: vec![NumberDataPoint {
                time_unix_nano: 1_000,
                ..Default::default()
            }],
        }),
    );
    let batch = process(resource_metrics(vec![
        histogram_metric("latency", vec![histogram_point(1_000)]),
        exp_metric("size", vec![exp_point(2_000)]),
        gauge,
    ]))
    .await
    .expect("rows");

    assert_eq!(batch.num_rows(), 2);
    assert_eq!(batch.schema().as_ref(), &otel_histograms_table_schema());
    assert_eq!(
        dict_strings(&batch, "kind"),
        ["histogram", "exponential_histogram"]
    );
    assert_eq!(dict_strings(&batch, "name"), ["latency", "size"]);
    assert_eq!(dict_strings(&batch, "unit"), ["ms", "s"]);
    assert_eq!(dict_strings(&batch, "target"), ["test-scope", "test-scope"]);
    assert_eq!(
        typed::<Int32Array>(&batch, "aggregation_temporality").values(),
        &[
            AggregationTemporality::Delta as i32,
            AggregationTemporality::Cumulative as i32
        ]
    );
    assert_eq!(typed::<UInt64Array>(&batch, "count").values(), &[6, 6]);
    let sums = typed::<Float64Array>(&batch, "sum");
    assert_eq!((sums.value(0), sums.is_null(1)), (21.0, true));
    let mins = typed::<Float64Array>(&batch, "min");
    assert_eq!((mins.value(0), mins.is_null(1)), (0.5, true));
    let maxs = typed::<Float64Array>(&batch, "max");
    assert_eq!((maxs.value(0), maxs.is_null(1)), (9.0, true));
    assert_eq!(
        typed::<TimestampNanosecondArray>(&batch, "time").values(),
        &[1_000, 2_000]
    );
    let start_times = typed::<TimestampNanosecondArray>(&batch, "start_time");
    assert!(start_times.is_null(0));
    assert_eq!(start_times.value(1), 500);

    assert_eq!(
        decode_blob(&batch, 0),
        OtelHistogram {
            count: 6,
            sum: Some(21.0),
            min: Some(0.5),
            max: Some(9.0),
            buckets: OtelBuckets::Explicit {
                bounds: vec![1.0, 5.0],
                counts: vec![1, 2, 3]
            },
        }
    );
    assert_eq!(
        decode_blob(&batch, 1),
        OtelHistogram {
            count: 6,
            sum: None,
            min: None,
            max: None,
            buckets: OtelBuckets::Exponential {
                scale: 2,
                zero_count: 1,
                zero_threshold: 0.25,
                positive: ExpBuckets {
                    offset: -1,
                    counts: vec![2, 3]
                },
                negative: ExpBuckets::default(),
            },
        }
    );
}

#[tokio::test]
async fn degenerate_points_are_normalized_or_skipped() {
    let no_buckets = HistogramDataPoint {
        bucket_counts: vec![],
        explicit_bounds: vec![],
        ..histogram_point(1_000)
    };
    let mismatched = HistogramDataPoint {
        bucket_counts: vec![1, 2],
        explicit_bounds: vec![1.0, 5.0],
        ..histogram_point(2_000)
    };
    let no_exp_buckets = ExponentialHistogramDataPoint {
        positive: None,
        negative: None,
        ..exp_point(3_000)
    };
    let batch = process(resource_metrics(vec![
        histogram_metric("a", vec![no_buckets, mismatched]),
        exp_metric("b", vec![no_exp_buckets]),
    ]))
    .await
    .expect("rows");

    assert_eq!(batch.num_rows(), 2, "the mismatched point is skipped");
    assert_eq!(
        decode_blob(&batch, 0).buckets,
        OtelBuckets::Explicit {
            bounds: vec![],
            counts: vec![6]
        }
    );
    match decode_blob(&batch, 1).buckets {
        OtelBuckets::Exponential {
            positive, negative, ..
        } => {
            assert_eq!(positive, ExpBuckets::default());
            assert_eq!(negative, ExpBuckets::default());
        }
        other => panic!("expected exponential, got {other:?}"),
    }
}

#[tokio::test]
async fn unrecorded_and_untimed_points_produce_no_rows() {
    let flagged = HistogramDataPoint {
        flags: DataPointFlags::NoRecordedValueMask as u32,
        ..histogram_point(1_000)
    };
    let exp_flagged = ExponentialHistogramDataPoint {
        flags: DataPointFlags::NoRecordedValueMask as u32,
        ..exp_point(1_000)
    };
    let batch = process(resource_metrics(vec![
        histogram_metric("a", vec![flagged, histogram_point(0)]),
        exp_metric("b", vec![exp_flagged, exp_point(0)]),
    ]))
    .await;
    assert!(batch.is_none());
}

#[tokio::test]
async fn exponential_points_with_out_of_range_scale_produce_no_rows() {
    let too_fine = ExponentialHistogramDataPoint {
        scale: 21,
        ..exp_point(1_000)
    };
    let too_coarse = ExponentialHistogramDataPoint {
        scale: -11,
        ..exp_point(1_000)
    };
    let batch = process(resource_metrics(vec![exp_metric(
        "b",
        vec![too_fine, too_coarse],
    )]))
    .await;
    assert!(batch.is_none());
}

#[tokio::test]
async fn block_without_histograms_produces_no_row_set() {
    let gauge = metric(
        "g",
        "",
        metric::Data::Gauge(Gauge {
            data_points: vec![NumberDataPoint {
                time_unix_nano: 1_000,
                ..Default::default()
            }],
        }),
    );
    assert!(process(resource_metrics(vec![gauge])).await.is_none());
}

#[tokio::test]
async fn skip_processor_ignores_native_blocks() {
    let blob_storage = make_in_memory_blob_storage();
    let src_block = make_source_block(&blob_storage, vec![1, 2, 3], 1, "micromegas-transit")
        .await
        .expect("make_source_block");
    let result = SkipBlockProcessor {}
        .process(Arc::clone(&blob_storage), src_block)
        .await
        .expect("process must not fail");
    assert!(result.is_none());
}
