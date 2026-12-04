//! `BlockProcessor` for OTLP `ResourceMetrics` payloads → `otel_histograms` rows.
//!
//! Handles Histogram and ExponentialHistogram data points, one row each. The bucket layout is
//! sealed in the `histogram` column (see `OtelHistogram`); Sum/Gauge/Summary belong to
//! `measures` and are ignored here.

use super::attrs::attrs_to_jsonb;
use super::metrics_block_processor::nonzero_time_nanos;
use crate::lakehouse::{
    block_partition_spec::BlockProcessor, partition_source_data::PartitionSourceBlock,
    write_partition::PartitionRowSet,
};
use crate::metadata::ProcessMetadata;
use crate::payload::fetch_block_payload;
use crate::time::TimeRange;
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::DateTime;
use datafusion::arrow::array::{
    BinaryBuilder, BinaryDictionaryBuilder, PrimitiveBuilder, StringDictionaryBuilder,
};
use datafusion::arrow::datatypes::{Float64Type, Int32Type, TimestampNanosecondType, UInt64Type};
use datafusion::arrow::record_batch::RecordBatch;
use micromegas_datafusion_extensions::histogram::otel_codec::{
    ExpBuckets, MAX_EXP_SCALE, MIN_EXP_SCALE, OtelBuckets, OtelHistogram,
};
use micromegas_telemetry::blob_storage::BlobStorage;
use micromegas_tracing::prelude::*;
use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::metrics::v1::{
    DataPointFlags, ExponentialHistogramDataPoint, HistogramDataPoint, ResourceMetrics,
    exponential_histogram_data_point::Buckets, metric::Data,
};
use prost::Message;
use std::sync::Arc;

/// Converts a Histogram data point; None when `bucket_counts` and `explicit_bounds` disagree.
pub fn otel_histogram_from_point(dp: &HistogramDataPoint) -> Option<OtelHistogram> {
    let counts = if dp.bucket_counts.is_empty() && dp.explicit_bounds.is_empty() {
        vec![dp.count]
    } else if dp.bucket_counts.len() == dp.explicit_bounds.len() + 1 {
        dp.bucket_counts.clone()
    } else {
        return None;
    };
    Some(OtelHistogram {
        count: dp.count,
        sum: dp.sum,
        min: dp.min,
        max: dp.max,
        buckets: OtelBuckets::Explicit {
            bounds: dp.explicit_bounds.clone(),
            counts,
        },
    })
}

fn exp_buckets(b: Option<&Buckets>) -> ExpBuckets {
    b.map(|b| ExpBuckets {
        offset: b.offset,
        counts: b.bucket_counts.clone(),
    })
    .unwrap_or_default()
}

/// Converts an ExponentialHistogram data point; `None` if its scale is not decodable.
pub fn otel_histogram_from_exp_point(dp: &ExponentialHistogramDataPoint) -> Option<OtelHistogram> {
    if !(MIN_EXP_SCALE..=MAX_EXP_SCALE).contains(&dp.scale) {
        return None;
    }
    Some(OtelHistogram {
        count: dp.count,
        sum: dp.sum,
        min: dp.min,
        max: dp.max,
        buckets: OtelBuckets::Exponential {
            scale: dp.scale,
            zero_count: dp.zero_count,
            zero_threshold: dp.zero_threshold,
            positive: exp_buckets(dp.positive.as_ref()),
            negative: exp_buckets(dp.negative.as_ref()),
        },
    })
}

#[derive(Debug)]
pub struct OtelHistogramsBlockProcessor {}

#[async_trait]
impl BlockProcessor for OtelHistogramsBlockProcessor {
    #[span_fn]
    async fn process(
        &self,
        blob_storage: Arc<BlobStorage>,
        src_block: Arc<PartitionSourceBlock>,
    ) -> Result<Option<PartitionRowSet>> {
        let payload = fetch_block_payload(
            blob_storage,
            sqlx::types::Uuid::from_bytes(*src_block.block.process_id.as_bytes()),
            sqlx::types::Uuid::from_bytes(*src_block.block.stream_id.as_bytes()),
            sqlx::types::Uuid::from_bytes(*src_block.block.block_id.as_bytes()),
        )
        .await
        .with_context(|| "fetch_block_payload")?;

        let resource_metrics = ResourceMetrics::decode(payload.objects.as_slice())
            .with_context(|| "decoding ResourceMetrics proto")?;

        let insert_time_nanos = src_block
            .block
            .insert_time
            .timestamp_nanos_opt()
            .with_context(|| "block.insert_time → nanos")?;
        let mut builder = HistogramsRowBuilder::new(
            src_block.process.process_id.to_string(),
            src_block.block.stream_id.to_string(),
            src_block.block.block_id.to_string(),
            insert_time_nanos,
            src_block.process.clone(),
        );

        for scope_metrics in &resource_metrics.scope_metrics {
            let scope_name = scope_metrics
                .scope
                .as_ref()
                .map(|s| s.name.clone())
                .unwrap_or_default();

            for metric in &scope_metrics.metrics {
                let (name, unit) = (metric.name.as_str(), metric.unit.as_str());
                match metric.data.as_ref() {
                    Some(Data::Histogram(h)) => {
                        for dp in &h.data_points {
                            if is_no_recorded_value(dp.flags, name) {
                                continue;
                            }
                            let Some(histogram) = otel_histogram_from_point(dp) else {
                                debug!(
                                    "OTel histogram data point dropped (bucket_counts/explicit_bounds mismatch): name={name}"
                                );
                                continue;
                            };
                            builder.append(RowInputs {
                                scope_name: &scope_name,
                                metric_name: name,
                                unit,
                                aggregation_temporality: h.aggregation_temporality,
                                time_unix_nano: dp.time_unix_nano,
                                start_time_unix_nano: dp.start_time_unix_nano,
                                attributes: &dp.attributes,
                                histogram: &histogram,
                            })?;
                        }
                    }
                    Some(Data::ExponentialHistogram(h)) => {
                        for dp in &h.data_points {
                            if is_no_recorded_value(dp.flags, name) {
                                continue;
                            }
                            let Some(histogram) = otel_histogram_from_exp_point(dp) else {
                                debug!(
                                    "OTel histogram data point dropped (scale {} out of range): name={name}",
                                    dp.scale
                                );
                                continue;
                            };
                            builder.append(RowInputs {
                                scope_name: &scope_name,
                                metric_name: name,
                                unit,
                                aggregation_temporality: h.aggregation_temporality,
                                time_unix_nano: dp.time_unix_nano,
                                start_time_unix_nano: dp.start_time_unix_nano,
                                attributes: &dp.attributes,
                                histogram: &histogram,
                            })?;
                        }
                    }
                    _ => {}
                }
            }
        }

        builder.finish()
    }
}

fn is_no_recorded_value(flags: u32, metric_name: &str) -> bool {
    let skip = flags & DataPointFlags::NoRecordedValueMask as u32 != 0;
    if skip {
        debug!("OTel histogram data point dropped (NO_RECORDED_VALUE): name={metric_name}");
    }
    skip
}

struct RowInputs<'a> {
    scope_name: &'a str,
    metric_name: &'a str,
    unit: &'a str,
    aggregation_temporality: i32,
    time_unix_nano: u64,
    start_time_unix_nano: u64,
    attributes: &'a [KeyValue],
    histogram: &'a OtelHistogram,
}

/// Per-block accumulator for `otel_histograms` rows.
struct HistogramsRowBuilder {
    process_ids: StringDictionaryBuilder<Int32Type>,
    stream_ids: StringDictionaryBuilder<Int32Type>,
    block_ids: StringDictionaryBuilder<Int32Type>,
    insert_times: PrimitiveBuilder<TimestampNanosecondType>,
    exes: StringDictionaryBuilder<Int32Type>,
    usernames: StringDictionaryBuilder<Int32Type>,
    computers: StringDictionaryBuilder<Int32Type>,
    times: PrimitiveBuilder<TimestampNanosecondType>,
    start_times: PrimitiveBuilder<TimestampNanosecondType>,
    targets: StringDictionaryBuilder<Int32Type>,
    names: StringDictionaryBuilder<Int32Type>,
    units: StringDictionaryBuilder<Int32Type>,
    kinds: StringDictionaryBuilder<Int32Type>,
    temporalities: PrimitiveBuilder<Int32Type>,
    counts: PrimitiveBuilder<UInt64Type>,
    sums: PrimitiveBuilder<Float64Type>,
    mins: PrimitiveBuilder<Float64Type>,
    maxs: PrimitiveBuilder<Float64Type>,
    histograms: BinaryBuilder,
    properties: BinaryDictionaryBuilder<Int32Type>,
    process_properties: BinaryDictionaryBuilder<Int32Type>,
    audiences: StringDictionaryBuilder<Int32Type>,
    min_time: i64,
    max_time: i64,
    nb_appended: usize,
    process_id_str: String,
    stream_id_str: String,
    block_id_str: String,
    insert_time_nanos: i64,
    process: Arc<ProcessMetadata>,
}

impl HistogramsRowBuilder {
    fn new(
        process_id_str: String,
        stream_id_str: String,
        block_id_str: String,
        insert_time_nanos: i64,
        process: Arc<ProcessMetadata>,
    ) -> Self {
        Self {
            process_ids: StringDictionaryBuilder::new(),
            stream_ids: StringDictionaryBuilder::new(),
            block_ids: StringDictionaryBuilder::new(),
            insert_times: PrimitiveBuilder::new(),
            exes: StringDictionaryBuilder::new(),
            usernames: StringDictionaryBuilder::new(),
            computers: StringDictionaryBuilder::new(),
            times: PrimitiveBuilder::new(),
            start_times: PrimitiveBuilder::new(),
            targets: StringDictionaryBuilder::new(),
            names: StringDictionaryBuilder::new(),
            units: StringDictionaryBuilder::new(),
            kinds: StringDictionaryBuilder::new(),
            temporalities: PrimitiveBuilder::new(),
            counts: PrimitiveBuilder::new(),
            sums: PrimitiveBuilder::new(),
            mins: PrimitiveBuilder::new(),
            maxs: PrimitiveBuilder::new(),
            histograms: BinaryBuilder::new(),
            properties: BinaryDictionaryBuilder::new(),
            process_properties: BinaryDictionaryBuilder::new(),
            audiences: StringDictionaryBuilder::new(),
            min_time: i64::MAX,
            max_time: i64::MIN,
            nb_appended: 0,
            process_id_str,
            stream_id_str,
            block_id_str,
            insert_time_nanos,
            process,
        }
    }

    fn append(&mut self, row: RowInputs<'_>) -> Result<()> {
        let Some(time_nanos) = nonzero_time_nanos("histogram", row.metric_name, row.time_unix_nano)
        else {
            return Ok(());
        };
        self.min_time = self.min_time.min(time_nanos);
        self.max_time = self.max_time.max(time_nanos);

        self.process_ids.append(&self.process_id_str)?;
        self.stream_ids.append(&self.stream_id_str)?;
        self.block_ids.append(&self.block_id_str)?;
        self.insert_times.append_value(self.insert_time_nanos);
        self.exes.append(&self.process.exe)?;
        self.usernames.append(&self.process.username)?;
        self.computers.append(&self.process.computer)?;
        self.times.append_value(time_nanos);
        self.start_times.append_option(
            (row.start_time_unix_nano != 0).then_some(row.start_time_unix_nano as i64),
        );
        self.targets.append(row.scope_name)?;
        self.names.append(row.metric_name)?;
        self.units.append(row.unit)?;
        self.kinds.append(row.histogram.kind())?;
        self.temporalities.append_value(row.aggregation_temporality);
        self.counts.append_value(row.histogram.count);
        self.sums.append_option(row.histogram.sum);
        self.mins.append_option(row.histogram.min);
        self.maxs.append_option(row.histogram.max);
        self.histograms.append_value(row.histogram.encode());
        self.properties
            .append(attrs_to_jsonb(row.attributes, &[]))?;
        self.process_properties.append(&**self.process.properties)?;
        self.audiences.append(&*self.process.audience)?;

        self.nb_appended += 1;
        Ok(())
    }

    fn finish(mut self) -> Result<Option<PartitionRowSet>> {
        if self.nb_appended == 0 {
            return Ok(None);
        }
        let schema = Arc::new(super::histograms_table::otel_histograms_table_schema());
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(self.process_ids.finish()),
                Arc::new(self.stream_ids.finish()),
                Arc::new(self.block_ids.finish()),
                Arc::new(self.insert_times.finish().with_timezone_utc()),
                Arc::new(self.exes.finish()),
                Arc::new(self.usernames.finish()),
                Arc::new(self.computers.finish()),
                Arc::new(self.times.finish().with_timezone_utc()),
                Arc::new(self.start_times.finish().with_timezone_utc()),
                Arc::new(self.targets.finish()),
                Arc::new(self.names.finish()),
                Arc::new(self.units.finish()),
                Arc::new(self.kinds.finish()),
                Arc::new(self.temporalities.finish()),
                Arc::new(self.counts.finish()),
                Arc::new(self.sums.finish()),
                Arc::new(self.mins.finish()),
                Arc::new(self.maxs.finish()),
                Arc::new(self.histograms.finish()),
                Arc::new(self.properties.finish()),
                Arc::new(self.process_properties.finish()),
                Arc::new(self.audiences.finish()),
            ],
        )
        .with_context(|| "building OTel histograms batch")?;

        Ok(Some(PartitionRowSet::new(
            TimeRange::new(
                DateTime::from_timestamp_nanos(self.min_time),
                DateTime::from_timestamp_nanos(self.max_time),
            ),
            batch,
            None,
        )))
    }
}
