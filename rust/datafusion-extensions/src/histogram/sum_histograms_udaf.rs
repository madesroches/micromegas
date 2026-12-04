use super::otel_codec::is_otel_blob_type;
use super::otel_merge::OtelHistogramAccumulator;
use super::{accumulator::HistogramAccumulator, histogram_udaf::make_histogram_arrow_type};
use datafusion::{
    arrow::datatypes::{DataType, Field, FieldRef},
    common::plan_err,
    error::Result,
    logical_expr::{
        Accumulator, AggregateUDF, AggregateUDFImpl, Signature, function::AccumulatorArgs,
        function::StateFieldsArgs, utils::format_state_name,
    },
};
use std::sync::Arc;

const NAME: &str = "sum_histograms";

/// Aggregate merging histograms: native histogram structs give a native histogram, OTel histogram
/// blobs give a blob.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct SumHistograms {
    signature: Signature,
}

impl SumHistograms {
    pub fn new() -> Self {
        Self {
            signature: super::otel_codec::native_or_otel_signature(&[]),
        }
    }
}

impl Default for SumHistograms {
    fn default() -> Self {
        Self::new()
    }
}

impl AggregateUDFImpl for SumHistograms {
    fn name(&self) -> &str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        match arg_types {
            [t] if is_otel_blob_type(t) => Ok(DataType::Binary),
            [_] => Ok(make_histogram_arrow_type()),
            _ => plan_err!("{NAME} takes exactly one argument"),
        }
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        if is_otel_blob_type(args.return_type()) {
            Ok(Box::new(OtelHistogramAccumulator::new()))
        } else {
            Ok(Box::new(HistogramAccumulator::new_non_configured()))
        }
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        Ok(vec![Arc::new(Field::new(
            format_state_name(args.name, "histogram"),
            args.return_type().clone(),
            true,
        ))])
    }
}

/// Creates a user-defined aggregate function to sum histograms.
pub fn sum_histograms_udaf() -> AggregateUDF {
    AggregateUDF::from(SumHistograms::new())
}
