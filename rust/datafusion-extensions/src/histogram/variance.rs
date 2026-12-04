use super::histogram_udaf::HistogramArray;
use super::otel_codec::{decode_column, is_otel_blob_type, native_or_otel_signature};
use datafusion::{
    arrow::{array::Float64Builder, datatypes::DataType},
    error::DataFusionError,
    logical_expr::{ColumnarValue, ScalarUDF, SimpleScalarUDF},
};
use std::sync::Arc;

fn compute_variance(n: f64, sum: f64, sum_sq: f64) -> f64 {
    let mean = sum / n;
    ((sum_sq / n) - (mean * mean)) * (n / (n - 1.0))
}

fn variance_from_histogram(values: &[ColumnarValue]) -> Result<ColumnarValue, DataFusionError> {
    if values.len() != 1 {
        return Err(DataFusionError::Execution(
            "wrong number of arguments to variance_from_histogram".into(),
        ));
    }

    // OTLP histograms carry no sum of squares, so there is nothing to estimate a variance from.
    if is_otel_blob_type(&values[0].data_type()) {
        let arrays = ColumnarValue::values_to_arrays(values)?;
        let histograms = decode_column("variance_from_histogram", &arrays[0])?;
        let mut result_builder = Float64Builder::with_capacity(histograms.len());
        result_builder.append_nulls(histograms.len());
        return Ok(ColumnarValue::Array(Arc::new(result_builder.finish())));
    }

    let histo_array: HistogramArray = (&values[0]).try_into()?;
    let mut result_builder = Float64Builder::with_capacity(histo_array.len());
    for index_histo in 0..histo_array.len() {
        if histo_array.is_null_at(index_histo) {
            result_builder.append_null();
            continue;
        }
        result_builder.append_value(compute_variance(
            histo_array.get_count(index_histo)? as f64,
            histo_array.get_sum(index_histo)?,
            histo_array.get_sum_sq(index_histo)?,
        ));
    }

    Ok(ColumnarValue::Array(Arc::new(result_builder.finish())))
}
/// Creates a user-defined function to compute the variance from a histogram.
///
/// Accepts the native histogram struct, or an `otel_histograms.histogram` blob (always NULL).
pub fn make_variance_from_histogram_udf() -> ScalarUDF {
    ScalarUDF::from(SimpleScalarUDF::new_with_signature(
        "variance_from_histogram",
        native_or_otel_signature(&[]),
        DataType::Float64,
        Arc::new(&variance_from_histogram),
    ))
}
