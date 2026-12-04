use datafusion::{
    arrow::{
        array::{Array, Float64Array, Float64Builder, UInt64Array},
        datatypes::DataType,
    },
    error::DataFusionError,
    logical_expr::{ColumnarValue, ScalarUDF, SimpleScalarUDF},
    scalar::ScalarValue,
};
use std::sync::Arc;

use super::histogram_udaf::HistogramArray;
use super::otel_codec::{
    decode_column, estimate_quantile as estimate_otel_quantile, is_otel_blob_type,
    native_or_otel_signature,
};

fn estimate_quantile(
    ratio: f64,
    start: f64,
    end: f64,
    count_values: u64,
    bins: &UInt64Array,
) -> f64 {
    let quant_count = count_values as f64 * ratio;
    let mut count = 0;
    for ibin in 0..bins.len() {
        let this_bucket_count = bins.value(ibin);
        count += this_bucket_count;
        if count as f64 >= quant_count && this_bucket_count > 0 {
            let pop_bucket_start = (count - bins.value(ibin)) as f64;
            let pop_bucket_end = count as f64;
            let bucket_ratio =
                (quant_count - pop_bucket_start) / (pop_bucket_end - pop_bucket_start);
            let histo_width = end - start;
            let bucket_width = histo_width / bins.len() as f64;
            let begin_bucket = start + ibin as f64 * bucket_width;
            let end_bucket = start + (ibin as f64 + 1.0) * bucket_width;
            let estimate = (1.0 - bucket_ratio) * begin_bucket + bucket_ratio * end_bucket;
            return estimate;
        }
    }
    end
}

fn otel_quantile_from_histogram(
    values: &[ColumnarValue],
) -> Result<ColumnarValue, DataFusionError> {
    if let ColumnarValue::Scalar(scalar_value) = &values[1]
        && !matches!(scalar_value, ScalarValue::Float64(Some(_)))
    {
        return Err(DataFusionError::Execution(format!(
            "bad ratio {scalar_value:?} in quantile_from_histogram"
        )));
    }
    let arrays = ColumnarValue::values_to_arrays(values)?;
    let histograms = decode_column("quantile_from_histogram", &arrays[0])?;
    let ratios = arrays[1]
        .as_any()
        .downcast_ref::<Float64Array>()
        .ok_or_else(|| DataFusionError::Internal("downcasting to Float64Array".into()))?;
    let mut result_builder = Float64Builder::with_capacity(histograms.len());
    for (i, histogram) in histograms.iter().enumerate() {
        let estimate = if ratios.is_null(i) {
            None
        } else {
            histogram
                .as_ref()
                .and_then(|h| estimate_otel_quantile(h, ratios.value(i)))
        };
        result_builder.append_option(estimate);
    }
    Ok(ColumnarValue::Array(Arc::new(result_builder.finish())))
}

fn quantile_from_histogram(values: &[ColumnarValue]) -> Result<ColumnarValue, DataFusionError> {
    if values.len() != 2 {
        return Err(DataFusionError::Execution(
            "wrong number of arguments to quantile_from_histogram".into(),
        ));
    }

    if is_otel_blob_type(&values[0].data_type()) {
        return otel_quantile_from_histogram(values);
    }

    let histo_array: HistogramArray = (&values[0]).try_into()?;
    let mut result_builder = Float64Builder::with_capacity(histo_array.len());
    for index_histo in 0..histo_array.len() {
        if histo_array.is_null_at(index_histo) {
            result_builder.append_null();
            continue;
        }
        let ratio = match &values[1] {
            ColumnarValue::Array(array) => array
                .as_any()
                .downcast_ref::<Float64Array>()
                .ok_or_else(|| DataFusionError::Internal("downcasting to Float64Array".into()))?
                .value(index_histo),
            ColumnarValue::Scalar(scalar_value) => {
                if let ScalarValue::Float64(Some(ratio)) = scalar_value {
                    *ratio
                } else {
                    return Err(DataFusionError::Execution(format!(
                        "bad ratio {scalar_value:?} in quantile_from_histogram"
                    )));
                }
            }
        };

        let bins = histo_array.get_bins(index_histo)?;
        result_builder.append_value(estimate_quantile(
            ratio,
            histo_array.get_start(index_histo)?,
            histo_array.get_end(index_histo)?,
            histo_array.get_count(index_histo)?,
            &bins,
        ));
    }

    Ok(ColumnarValue::Array(Arc::new(result_builder.finish())))
}

/// Creates a user-defined function to estimate quantiles from a histogram.
///
/// Accepts the native histogram struct or an `otel_histograms.histogram` blob.
pub fn make_quantile_from_histogram_udf() -> ScalarUDF {
    ScalarUDF::from(SimpleScalarUDF::new_with_signature(
        "quantile_from_histogram",
        native_or_otel_signature(&[DataType::Float64]),
        DataType::Float64,
        Arc::new(&quantile_from_histogram),
    ))
}
