use super::histogram_udaf::HistogramArray;
use super::otel_codec::{decode_column, is_otel_blob_type, native_or_otel_signature};
use datafusion::{
    arrow::{
        array::{Float64Builder, UInt64Builder},
        datatypes::DataType,
    },
    error::DataFusionError,
    logical_expr::{ColumnarValue, ScalarUDF, SimpleScalarUDF},
};
use std::sync::Arc;

fn sum_from_histogram(values: &[ColumnarValue]) -> Result<ColumnarValue, DataFusionError> {
    if values.len() != 1 {
        return Err(DataFusionError::Execution(
            "wrong number of arguments to sum_from_histogram".into(),
        ));
    }

    if is_otel_blob_type(&values[0].data_type()) {
        let arrays = ColumnarValue::values_to_arrays(values)?;
        let histograms = decode_column("sum_from_histogram", &arrays[0])?;
        let mut result_builder = Float64Builder::with_capacity(histograms.len());
        result_builder.extend(histograms.iter().map(|h| h.as_ref().and_then(|h| h.sum)));
        return Ok(ColumnarValue::Array(Arc::new(result_builder.finish())));
    }

    let histo_array: HistogramArray = (&values[0]).try_into()?;
    let mut result_builder = Float64Builder::with_capacity(histo_array.len());
    for index_histo in 0..histo_array.len() {
        if histo_array.is_null_at(index_histo) {
            result_builder.append_null();
            continue;
        }
        result_builder.append_value(histo_array.get_sum(index_histo)?);
    }

    Ok(ColumnarValue::Array(Arc::new(result_builder.finish())))
}

/// Creates a user-defined function to extract the sum from a histogram.
///
/// Accepts the native histogram struct or an `otel_histograms.histogram` blob.
pub fn make_sum_from_histogram_udf() -> ScalarUDF {
    ScalarUDF::from(SimpleScalarUDF::new_with_signature(
        "sum_from_histogram",
        native_or_otel_signature(&[]),
        DataType::Float64,
        Arc::new(&sum_from_histogram),
    ))
}

fn count_from_histogram(values: &[ColumnarValue]) -> Result<ColumnarValue, DataFusionError> {
    if values.len() != 1 {
        return Err(DataFusionError::Execution(
            "wrong number of arguments to count_from_histogram".into(),
        ));
    }

    if is_otel_blob_type(&values[0].data_type()) {
        let arrays = ColumnarValue::values_to_arrays(values)?;
        let histograms = decode_column("count_from_histogram", &arrays[0])?;
        let mut result_builder = UInt64Builder::with_capacity(histograms.len());
        result_builder.extend(histograms.iter().map(|h| h.as_ref().map(|h| h.count)));
        return Ok(ColumnarValue::Array(Arc::new(result_builder.finish())));
    }

    let histo_array: HistogramArray = (&values[0]).try_into()?;
    let mut result_builder = UInt64Builder::with_capacity(histo_array.len());
    for index_histo in 0..histo_array.len() {
        if histo_array.is_null_at(index_histo) {
            result_builder.append_null();
            continue;
        }
        result_builder.append_value(histo_array.get_count(index_histo)?);
    }

    Ok(ColumnarValue::Array(Arc::new(result_builder.finish())))
}

/// Creates a user-defined function to extract the count from a histogram.
///
/// Accepts the native histogram struct or an `otel_histograms.histogram` blob.
pub fn make_count_from_histogram_udf() -> ScalarUDF {
    ScalarUDF::from(SimpleScalarUDF::new_with_signature(
        "count_from_histogram",
        native_or_otel_signature(&[]),
        DataType::UInt64,
        Arc::new(&count_from_histogram),
    ))
}
