use super::otel_codec::{ExpBuckets, OtelBuckets, OtelHistogram, decode_column};
use datafusion::arrow::array::BinaryBuilder;
use datafusion::arrow::datatypes::DataType;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{ColumnarValue, ScalarUDF, SimpleScalarUDF, Volatility};
use jsonb::{Number, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

const NAME: &str = "otel_histogram_to_jsonb";

fn float(v: f64) -> Value<'static> {
    Value::Number(Number::Float64(v))
}

fn uint(v: u64) -> Value<'static> {
    Value::Number(Number::UInt64(v))
}

fn counts(v: &[u64]) -> Value<'static> {
    Value::Array(v.iter().copied().map(uint).collect())
}

fn exp_buckets(b: &ExpBuckets) -> Value<'static> {
    let mut map = BTreeMap::new();
    map.insert(
        "offset".to_string(),
        Value::Number(Number::Int64(i64::from(b.offset))),
    );
    map.insert("bucket_counts".to_string(), counts(&b.counts));
    Value::Object(map)
}

fn to_value(h: &OtelHistogram) -> Value<'static> {
    let mut map = BTreeMap::new();
    map.insert("kind".to_string(), Value::String(Cow::Borrowed(h.kind())));
    map.insert("count".to_string(), uint(h.count));
    for (key, value) in [("sum", h.sum), ("min", h.min), ("max", h.max)] {
        if let Some(v) = value {
            map.insert(key.to_string(), float(v));
        }
    }
    match &h.buckets {
        OtelBuckets::Explicit { bounds, counts: c } => {
            map.insert(
                "explicit_bounds".to_string(),
                Value::Array(bounds.iter().copied().map(float).collect()),
            );
            map.insert("bucket_counts".to_string(), counts(c));
        }
        OtelBuckets::Exponential {
            scale,
            zero_count,
            zero_threshold,
            positive,
            negative,
        } => {
            map.insert(
                "scale".to_string(),
                Value::Number(Number::Int64(i64::from(*scale))),
            );
            map.insert("zero_count".to_string(), uint(*zero_count));
            map.insert("zero_threshold".to_string(), float(*zero_threshold));
            map.insert("positive".to_string(), exp_buckets(positive));
            map.insert("negative".to_string(), exp_buckets(negative));
        }
    }
    Value::Object(map)
}

fn otel_histogram_to_jsonb(args: &[ColumnarValue]) -> Result<ColumnarValue> {
    let arrays = ColumnarValue::values_to_arrays(args)?;
    let [array] = arrays.as_slice() else {
        return Err(DataFusionError::Execution(format!(
            "wrong number of arguments to {NAME}"
        )));
    };
    let histograms = decode_column(NAME, array)?;
    let mut builder = BinaryBuilder::with_capacity(histograms.len(), 0);
    let mut buffer = Vec::new();
    for histogram in &histograms {
        match histogram {
            None => builder.append_null(),
            Some(h) => {
                buffer.clear();
                to_value(h).write_to_vec(&mut buffer);
                builder.append_value(&buffer);
            }
        }
    }
    Ok(ColumnarValue::Array(Arc::new(builder.finish())))
}

/// Creates a scalar UDF returning the decoded content of an OTel histogram blob as JSONB.
pub fn make_otel_histogram_to_jsonb_udf() -> ScalarUDF {
    ScalarUDF::from(SimpleScalarUDF::new_with_signature(
        NAME,
        datafusion::logical_expr::Signature::one_of(
            vec![
                datafusion::logical_expr::TypeSignature::Exact(vec![DataType::Binary]),
                datafusion::logical_expr::TypeSignature::Exact(vec![DataType::BinaryView]),
            ],
            Volatility::Immutable,
        ),
        DataType::Binary,
        Arc::new(&otel_histogram_to_jsonb),
    ))
}
