#![doc = include_str!("../README.md")]
/// Unified binary column accessor for Arrow arrays
pub mod binary_column_accessor;
/// Binning UDFs (bin_center)
pub mod binning;
/// Color UDFs (rgba, lerp_color, color_scale)
pub mod color;
/// Compute histograms from SQL
pub mod histogram;
/// HyperLogLog sketches for mergeable distinct counts
pub mod hll;
/// JSONB support
pub mod jsonb;
/// Scalar math UDFs (lerp, unlerp)
pub mod math;
/// Property UDFs
pub mod properties;

use std::sync::Arc;

use binning::bin_center::make_bin_center_udf;
use color::{
    color_scale::make_color_scale_udf, lerp_color::make_lerp_color_udf, rgba::make_rgba_udf,
};
use datafusion::logical_expr::ScalarUDF;
use datafusion::prelude::SessionContext;
use histogram::{
    accessors::{make_count_from_histogram_udf, make_sum_from_histogram_udf},
    expand::ExpandHistogramTableFunction,
    histogram_udaf::make_histo_udaf,
    otel_to_jsonb::make_otel_histogram_to_jsonb_udf,
    quantile::make_quantile_from_histogram_udf,
    sum_histograms_udaf::sum_histograms_udaf,
    variance::make_variance_from_histogram_udf,
};
use hll::{
    cardinality::make_hll_cardinality_udf, make_hll_udaf::make_hll_udaf,
    merge_hll_udaf::merge_hll_udaf,
};
use jsonb::{
    array_elements::JsonbArrayElementsTableFunction,
    array_length::make_jsonb_array_length_udf,
    cast::{make_jsonb_as_f64_udf, make_jsonb_as_i64_udf, make_jsonb_as_string_udf},
    each::JsonbEachTableFunction,
    format_json::make_jsonb_format_json_udf,
    get::make_jsonb_get_udf,
    keys::make_jsonb_object_keys_udf,
    list_udfs::{make_jsonb_elements_udf, make_jsonb_entries_udf, make_jsonb_path_elements_udf},
    parse::make_jsonb_parse_udf,
    path_query::{make_jsonb_path_query_first_udf, make_jsonb_path_query_udf},
};
use math::{lerp::make_lerp_udf, unlerp::make_unlerp_udf};
use properties::{
    properties_udf::{PropertiesLength, PropertiesToArray},
    property_get::PropertyGet,
};

/// Register all extension UDFs on a SessionContext.
pub fn register_extension_udfs(ctx: &SessionContext) {
    ctx.register_udaf(make_histo_udaf());
    ctx.register_udaf(sum_histograms_udaf());
    ctx.register_udf(make_quantile_from_histogram_udf());
    ctx.register_udf(make_variance_from_histogram_udf());
    ctx.register_udf(make_count_from_histogram_udf());
    ctx.register_udf(make_sum_from_histogram_udf());
    ctx.register_udf(make_otel_histogram_to_jsonb_udf());
    ctx.register_udtf(
        "expand_histogram",
        Arc::new(ExpandHistogramTableFunction::new()),
    );

    ctx.register_udaf(make_hll_udaf());
    ctx.register_udaf(merge_hll_udaf());
    ctx.register_udf(make_hll_cardinality_udf());

    ctx.register_udf(make_jsonb_parse_udf());
    ctx.register_udf(make_jsonb_format_json_udf());
    ctx.register_udf(make_jsonb_get_udf());
    ctx.register_udf(make_jsonb_as_string_udf());
    ctx.register_udf(make_jsonb_as_f64_udf());
    ctx.register_udf(make_jsonb_as_i64_udf());
    ctx.register_udf(make_jsonb_array_length_udf());
    ctx.register_udf(make_jsonb_object_keys_udf());
    ctx.register_udf(make_jsonb_path_query_first_udf());
    ctx.register_udf(make_jsonb_path_query_udf());
    ctx.register_udf(make_jsonb_entries_udf());
    ctx.register_udf(make_jsonb_elements_udf());
    ctx.register_udf(make_jsonb_path_elements_udf());
    ctx.register_udtf(
        "jsonb_array_elements",
        Arc::new(JsonbArrayElementsTableFunction::new()),
    );
    ctx.register_udtf("jsonb_each", Arc::new(JsonbEachTableFunction::new()));

    ctx.register_udf(ScalarUDF::from(PropertyGet::new()));
    ctx.register_udf(ScalarUDF::from(PropertiesToArray::new()));
    ctx.register_udf(ScalarUDF::from(PropertiesLength::new()));

    ctx.register_udf(make_rgba_udf());
    ctx.register_udf(make_lerp_color_udf());
    ctx.register_udf(make_color_scale_udf());

    ctx.register_udf(make_lerp_udf());
    ctx.register_udf(make_unlerp_udf());

    ctx.register_udf(make_bin_center_udf());
}
