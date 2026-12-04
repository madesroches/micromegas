use datafusion::arrow::array::{Array, ArrayRef, BinaryArray, RecordBatch};
use datafusion::arrow::compute::cast;
use datafusion::arrow::datatypes::{DataType, Field, Schema};
use datafusion::datasource::MemTable;
use datafusion::prelude::SessionContext;
use datasketches::hll::{HllSketch, HllType};
use micromegas_datafusion_extensions::histogram::otel_codec::{
    Bucket, ExpBuckets, OtelBuckets, OtelHistogram, estimate_quantile,
};
use micromegas_datafusion_extensions::histogram::otel_merge::merge;
use std::sync::Arc;

fn explicit(
    bounds: &[f64],
    counts: &[u64],
    sum: Option<f64>,
    min: Option<f64>,
    max: Option<f64>,
) -> OtelHistogram {
    OtelHistogram {
        count: counts.iter().sum(),
        sum,
        min,
        max,
        buckets: OtelBuckets::Explicit {
            bounds: bounds.to_vec(),
            counts: counts.to_vec(),
        },
    }
}

fn exponential(
    scale: i32,
    zero_count: u64,
    zero_threshold: f64,
    positive: (i32, &[u64]),
    negative: (i32, &[u64]),
) -> OtelHistogram {
    let total = zero_count + positive.1.iter().sum::<u64>() + negative.1.iter().sum::<u64>();
    OtelHistogram {
        count: total,
        sum: Some(0.0),
        min: None,
        max: None,
        buckets: OtelBuckets::Exponential {
            scale,
            zero_count,
            zero_threshold,
            positive: ExpBuckets {
                offset: positive.0,
                counts: positive.1.to_vec(),
            },
            negative: ExpBuckets {
                offset: negative.0,
                counts: negative.1.to_vec(),
            },
        },
    }
}

fn exp_parts(h: &OtelHistogram) -> (i32, u64, &ExpBuckets, &ExpBuckets) {
    match &h.buckets {
        OtelBuckets::Exponential {
            scale,
            zero_count,
            positive,
            negative,
            ..
        } => (*scale, *zero_count, positive, negative),
        other => panic!("expected exponential, got {other:?}"),
    }
}

fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "expected {expected}, got {actual}"
    );
}

fn bucket(lower: f64, upper: f64, count: u64) -> Bucket {
    Bucket {
        lower,
        upper,
        count,
        exponential: false,
    }
}

#[test]
fn codec_round_trips() {
    let cases = [
        explicit(&[1.0, 2.5], &[1, 2, 300], Some(12.5), Some(-1.0), Some(9e9)),
        explicit(&[1.0, 2.5], &[1, 2, 3], None, None, None),
        explicit(&[], &[7], Some(1.0), None, None),
        exponential(-3, 4, 0.5, (-20, &[1, 2, 3]), (5, &[9, 9])),
        exponential(8, 0, 0.0, (0, &[]), (0, &[])),
    ];
    for case in cases {
        let decoded = OtelHistogram::decode(&case.encode()).expect("decode");
        assert_eq!(decoded, case);
    }
}

#[test]
fn codec_round_trips_non_finite_floats() {
    let h = explicit(&[f64::INFINITY], &[1, 1], Some(f64::NAN), None, None);
    let decoded = OtelHistogram::decode(&h.encode()).expect("decode");
    assert!(decoded.sum.expect("sum").is_nan());
    assert_eq!(decoded.buckets, h.buckets);
}

#[test]
fn decode_rejects_foreign_and_malformed_blobs() {
    let mut sketch = HllSketch::new(14, HllType::Hll4).expect("sketch");
    sketch.update("x");
    assert!(OtelHistogram::decode(&sketch.serialize()).is_err());

    let good = explicit(&[1.0], &[1, 2], Some(3.0), None, None).encode();

    let mut bad_magic = good.clone();
    bad_magic[0] = b'X';
    assert!(OtelHistogram::decode(&bad_magic).is_err());

    let mut bad_version = good.clone();
    bad_version[4] = 2;
    assert!(OtelHistogram::decode(&bad_version).is_err());

    let mut bad_kind = good.clone();
    bad_kind[5] = 9;
    assert!(OtelHistogram::decode(&bad_kind).is_err());

    for len in 0..good.len() {
        assert!(
            OtelHistogram::decode(&good[..len]).is_err(),
            "truncated to {len}"
        );
    }

    let mut trailing = good.clone();
    trailing.push(0);
    assert!(OtelHistogram::decode(&trailing).is_err());

    // explicit blobs derive counts.len() from bounds.len(), so a mismatch shows up as a short
    // or long payload
    let mut extra_bound = good.clone();
    extra_bound[16] = 2; // n_bounds: 1 -> 2 (after 7 header bytes and the 8-byte sum)
    assert!(OtelHistogram::decode(&extra_bound).is_err());
}

#[test]
fn explicit_bucket_edges() {
    let h = explicit(&[0.0, 5.0, 10.0], &[1, 1, 1, 1], None, None, None);
    assert_eq!(
        h.bucket_list(),
        vec![
            bucket(0.0, 0.0, 1),
            bucket(0.0, 5.0, 1),
            bucket(5.0, 10.0, 1),
            bucket(10.0, 10.0, 1)
        ]
    );

    let h = explicit(
        &[0.0, 5.0, 10.0],
        &[1, 1, 1, 1],
        None,
        Some(-3.0),
        Some(40.0),
    );
    let list = h.bucket_list();
    assert_eq!((list[0].lower, list[0].upper), (-3.0, 0.0));
    assert_eq!((list[3].lower, list[3].upper), (10.0, 40.0));

    // min/max inside the bounds never produce lower > upper in an empty outer bucket
    let h = explicit(&[0.0, 5.0, 10.0], &[0, 3, 0, 0], None, Some(7.0), Some(7.0));
    let list = h.bucket_list();
    assert_eq!((list[0].lower, list[0].upper), (0.0, 0.0));
    assert_eq!((list[3].lower, list[3].upper), (10.0, 10.0));
}

#[test]
fn explicit_without_bounds_is_a_single_bucket() {
    let h = explicit(&[], &[4], Some(8.0), Some(1.0), Some(3.0));
    assert_eq!(h.bucket_list(), vec![bucket(1.0, 3.0, 4)]);
    let h = explicit(&[], &[4], Some(8.0), None, None);
    assert_eq!(h.bucket_list(), vec![bucket(2.0, 2.0, 4)]);
    let h = explicit(&[], &[4], None, None, None);
    assert_eq!(h.bucket_list(), vec![bucket(0.0, 0.0, 4)]);
}

#[test]
fn exponential_bucket_boundaries() {
    let h = exponential(0, 3, 0.0, (0, &[1, 2]), (0, &[5]));
    let list = h.bucket_list();
    assert_eq!(list.len(), 4);
    assert_close(list[0].lower, -2.0);
    assert_close(list[0].upper, -1.0);
    assert_eq!(list[0].count, 5);
    assert_eq!((list[1].lower, list[1].upper, list[1].count), (0.0, 0.0, 3));
    assert!(!list[1].exponential);
    assert_close(list[2].lower, 1.0);
    assert_close(list[2].upper, 2.0);
    assert_close(list[3].lower, 2.0);
    assert_close(list[3].upper, 4.0);
    assert!(list[3].exponential);

    let h = exponential(2, 0, 0.0, (4, &[1]), (0, &[]));
    let list = h.bucket_list();
    assert_close(list[1].lower, 2.0);
    assert_close(list[1].upper, 2.0f64.powf(1.25));
}

#[test]
fn explicit_quantiles_interpolate_and_clamp() {
    let h = explicit(
        &[10.0, 20.0, 30.0],
        &[0, 10, 10, 0],
        Some(400.0),
        Some(10.0),
        Some(30.0),
    );
    assert_close(estimate_quantile(&h, 0.5).expect("p50"), 20.0);
    assert_close(estimate_quantile(&h, 0.25).expect("p25"), 15.0);
    assert_close(estimate_quantile(&h, 0.9).expect("p90"), 28.0);

    // outer buckets use min / max as their open edges
    let h = explicit(&[10.0], &[4, 4], None, Some(2.0), Some(18.0));
    assert_close(estimate_quantile(&h, 0.25).expect("p25"), 6.0);
    assert_close(estimate_quantile(&h, 0.75).expect("p75"), 14.0);
    assert_close(estimate_quantile(&h, 1.0).expect("p100"), 18.0);
    assert_close(estimate_quantile(&h, 0.0).expect("p0"), 2.0);

    // the estimate never leaves [min, max]
    let h = explicit(&[10.0, 20.0], &[0, 4, 0], None, Some(12.0), Some(14.0));
    assert_close(estimate_quantile(&h, 0.0).expect("p0"), 12.0);
    assert_close(estimate_quantile(&h, 1.0).expect("p100"), 14.0);
}

#[test]
fn exponential_quantile_is_log_interpolated() {
    let h = exponential(0, 0, 0.0, (0, &[10]), (0, &[]));
    assert_close(estimate_quantile(&h, 0.5).expect("p50"), 2.0f64.sqrt());

    let h = exponential(0, 0, 0.0, (0, &[10]), (0, &[10]));
    // the median sits at the boundary between the negative and the positive halves
    let p25 = estimate_quantile(&h, 0.25).expect("p25");
    assert_close(p25, -2.0f64.sqrt());
    let p75 = estimate_quantile(&h, 0.75).expect("p75");
    assert_close(p75, 2.0f64.sqrt());

    let h = exponential(0, 10, 1.0, (0, &[]), (0, &[]));
    assert_close(estimate_quantile(&h, 0.5).expect("zero bucket"), 0.0);
}

#[test]
fn empty_histogram_has_no_quantile() {
    let h = explicit(&[1.0], &[0, 0], None, None, None);
    assert!(estimate_quantile(&h, 0.5).is_none());
}

#[test]
fn merge_explicit() {
    let a = explicit(&[1.0, 2.0], &[1, 2, 3], Some(10.0), Some(0.0), Some(5.0));
    let b = explicit(&[1.0, 2.0], &[4, 5, 6], Some(20.0), Some(-1.0), Some(7.0));
    let m = merge(&a, &b).expect("merge");
    assert_eq!(m.count, 21);
    assert_eq!(m.sum, Some(30.0));
    assert_eq!(m.min, Some(-1.0));
    assert_eq!(m.max, Some(7.0));
    assert_eq!(
        m.buckets,
        OtelBuckets::Explicit {
            bounds: vec![1.0, 2.0],
            counts: vec![5, 7, 9]
        }
    );
}

#[test]
fn merge_rejects_unmergeable_layouts() {
    let a = explicit(&[1.0, 2.0], &[1, 2, 3], None, None, None);
    let b = explicit(&[1.0, 2.5], &[1, 2, 3], None, None, None);
    let err = merge(&a, &b).expect_err("different bounds").to_string();
    assert!(err.contains("different bucket bounds"), "{err}");

    let e = exponential(0, 0, 0.0, (0, &[1]), (0, &[]));
    let err = merge(&a, &e).expect_err("mixed kinds").to_string();
    assert!(err.contains("explicit and exponential"), "{err}");
}

#[test]
fn merge_propagates_missing_sum_min_max() {
    let a = explicit(&[1.0], &[1, 1], Some(1.0), Some(0.0), Some(2.0));
    let b = explicit(&[1.0], &[1, 1], None, None, None);
    let m = merge(&a, &b).expect("merge");
    assert_eq!((m.sum, m.min, m.max), (None, None, None));
}

#[test]
fn merge_exponential_across_scales_downscales() {
    let a = exponential(1, 0, 0.0, (0, &[1, 2, 3, 4]), (0, &[]));
    let b = exponential(0, 0, 0.0, (0, &[10]), (0, &[]));
    let m = merge(&a, &b).expect("merge");
    let (scale, zero, positive, _) = exp_parts(&m);
    assert_eq!(scale, 0);
    assert_eq!(zero, 0);
    assert_eq!(positive.offset, 0);
    assert_eq!(positive.counts, vec![13, 7]);
    assert_eq!(m.count, 20);
}

#[test]
fn merge_exponential_downscales_negative_indices() {
    let a = exponential(1, 0, 0.0, (-3, &[1, 1, 1]), (0, &[])); // indices -3, -2, -1
    let b = exponential(0, 0, 0.0, (0, &[1]), (0, &[]));
    let m = merge(&a, &b).expect("merge");
    let (_, _, positive, _) = exp_parts(&m);
    // -3 >> 1 = -2, -2 >> 1 = -1, -1 >> 1 = -1
    assert_eq!(positive.offset, -2);
    assert_eq!(positive.counts, vec![1, 2, 1]);
}

#[test]
fn merge_exponential_folds_buckets_under_the_larger_zero_threshold() {
    let a = exponential(0, 1, 0.0, (0, &[5, 6]), (0, &[3]));
    let b = exponential(0, 2, 2.0, (0, &[]), (0, &[]));
    let m = merge(&a, &b).expect("merge");
    let (_, zero, positive, negative) = exp_parts(&m);
    // (1, 2] and [-2, -1) fall inside the threshold; (2, 4] stays
    assert_eq!(zero, 1 + 2 + 5 + 3);
    assert_eq!((positive.offset, positive.counts.clone()), (1, vec![6]));
    assert!(negative.counts.is_empty());
    assert_eq!(m.count, a.count + b.count);
}

#[test]
fn merge_exponential_caps_the_bucket_span() {
    let a = exponential(0, 0, 0.0, (0, &[1]), (0, &[]));
    let b = exponential(0, 0, 0.0, (1000, &[1]), (0, &[]));
    let m = merge(&a, &b).expect("merge");
    let (scale, _, positive, _) = exp_parts(&m);
    assert_eq!(scale, -3);
    assert_eq!(positive.counts.len(), 126);
    assert_eq!(positive.counts.iter().sum::<u64>(), 2);
}

#[test]
fn merge_keeps_the_resolution_of_wide_inputs() {
    let wide = exponential(0, 0, 0.0, (0, &[1; 300]), (0, &[]));
    let m = merge(&wide, &wide).expect("merge");
    let (scale, _, positive, _) = exp_parts(&m);
    assert_eq!(scale, 0);
    assert_eq!(positive.counts, vec![2; 300]);
}

fn make_ctx(blobs: &[Vec<u8>]) -> SessionContext {
    let ctx = SessionContext::new();
    micromegas_datafusion_extensions::register_extension_udfs(&ctx);
    let array: ArrayRef = Arc::new(BinaryArray::from_iter_values(blobs.iter()));
    let schema = Arc::new(Schema::new(vec![Field::new("h", DataType::Binary, true)]));
    let batch = RecordBatch::try_new(schema.clone(), vec![array]).expect("batch");
    ctx.register_table(
        "t",
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).expect("table")),
    )
    .expect("register");
    ctx
}

async fn query(ctx: &SessionContext, sql: &str) -> Vec<Vec<Option<String>>> {
    let batches = ctx
        .sql(sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .collect()
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows = vec![];
    for batch in batches {
        let columns: Vec<ArrayRef> = batch
            .columns()
            .iter()
            .map(|c| cast(c, &DataType::Utf8).expect("cast to Utf8"))
            .collect();
        for i in 0..batch.num_rows() {
            rows.push(
                columns
                    .iter()
                    .map(|c| {
                        let a = c
                            .as_any()
                            .downcast_ref::<datafusion::arrow::array::StringArray>()
                            .expect("string");
                        (!a.is_null(i)).then(|| a.value(i).to_string())
                    })
                    .collect(),
            );
        }
    }
    rows
}

async fn column(ctx: &SessionContext, sql: &str) -> Vec<Option<String>> {
    query(ctx, sql)
        .await
        .into_iter()
        .map(|mut r| r.remove(0))
        .collect()
}

fn s(v: &str) -> Option<String> {
    Some(v.to_string())
}

fn sample_blobs() -> (OtelHistogram, OtelHistogram, Vec<Vec<u8>>) {
    let h1 = explicit(
        &[10.0, 20.0, 30.0],
        &[0, 10, 10, 0],
        Some(400.0),
        Some(10.0),
        Some(30.0),
    );
    let h2 = explicit(
        &[10.0, 20.0, 30.0],
        &[5, 0, 0, 5],
        Some(200.0),
        Some(5.0),
        Some(40.0),
    );
    let blobs = vec![h1.encode(), h2.encode()];
    (h1, h2, blobs)
}

#[tokio::test]
async fn accessors_accept_binary_and_binary_view() {
    let (_, _, blobs) = sample_blobs();
    let ctx = make_ctx(&blobs);
    for expr in ["h", "arrow_cast(h, 'BinaryView')"] {
        assert_eq!(
            column(&ctx, &format!("SELECT count_from_histogram({expr}) FROM t")).await,
            vec![s("20"), s("10")]
        );
        assert_eq!(
            column(&ctx, &format!("SELECT sum_from_histogram({expr}) FROM t")).await,
            vec![s("400.0"), s("200.0")]
        );
        assert_eq!(
            column(
                &ctx,
                &format!("SELECT variance_from_histogram({expr}) FROM t")
            )
            .await,
            vec![None, None]
        );
        assert_eq!(
            column(
                &ctx,
                &format!("SELECT quantile_from_histogram({expr}, 0.5) FROM t")
            )
            .await,
            vec![s("20.0"), s("10.0")]
        );
    }
}

#[tokio::test]
async fn quantile_accepts_a_per_row_ratio() {
    let (_, _, blobs) = sample_blobs();
    let ctx = make_ctx(&blobs);
    let ratios = column(
        &ctx,
        "SELECT quantile_from_histogram(h, CASE WHEN count_from_histogram(h) = 20 THEN 0.25 ELSE 0.0 END) FROM t",
    )
    .await;
    assert_eq!(ratios, vec![s("15.0"), s("5.0")]);
}

#[tokio::test]
async fn sum_histograms_merges_blobs() {
    let (h1, h2, blobs) = sample_blobs();
    let ctx = make_ctx(&blobs);
    let expected = merge(&h1, &h2).expect("merge");
    for expr in ["h", "arrow_cast(h, 'BinaryView')"] {
        let batches = ctx
            .sql(&format!("SELECT sum_histograms({expr}) FROM t"))
            .await
            .expect("sql")
            .collect()
            .await
            .expect("collect");
        let array = batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<BinaryArray>()
            .expect("sum_histograms returns Binary for blob input");
        let merged = OtelHistogram::decode(array.value(0)).expect("decode");
        assert_eq!(merged, expected);
        assert_eq!(merged.count, 30);
    }
}

#[tokio::test]
async fn sum_histograms_of_nothing_is_null() {
    let (_, _, blobs) = sample_blobs();
    let ctx = make_ctx(&blobs);
    assert_eq!(
        column(&ctx, "SELECT sum_histograms(h) FROM t WHERE false").await,
        vec![None]
    );
}

#[tokio::test]
async fn sum_histograms_reports_incompatible_bounds() {
    let a = explicit(&[1.0], &[1, 1], None, None, None).encode();
    let b = explicit(&[2.0], &[1, 1], None, None, None).encode();
    let ctx = make_ctx(&[a, b]);
    let err = ctx
        .sql("SELECT sum_histograms(h) FROM t")
        .await
        .expect("plan")
        .collect()
        .await
        .expect_err("different bounds");
    assert!(err.to_string().contains("different bucket bounds"), "{err}");
}

#[tokio::test]
async fn expand_histogram_accepts_blobs() {
    let (_, _, blobs) = sample_blobs();
    let ctx = make_ctx(&blobs);
    let expected = vec![
        vec![s("10.0"), s("0")],
        vec![s("15.0"), s("10")],
        vec![s("25.0"), s("10")],
        vec![s("30.0"), s("0")],
    ];

    let subquery = query(
        &ctx,
        "SELECT bin_center, count FROM expand_histogram((SELECT h FROM t LIMIT 1))",
    )
    .await;
    assert_eq!(subquery, expected);

    let view_subquery = query(
        &ctx,
        "SELECT bin_center, count FROM expand_histogram((SELECT arrow_cast(h, 'BinaryView') FROM t LIMIT 1))",
    )
    .await;
    assert_eq!(view_subquery, expected);

    let hex: String = blobs[0].iter().map(|b| format!("{b:02x}")).collect();
    let literal = query(
        &ctx,
        &format!("SELECT bin_center, count FROM expand_histogram(X'{hex}')"),
    )
    .await;
    assert_eq!(literal, expected);
}

#[tokio::test]
async fn expand_histogram_uses_geometric_centers_for_exponential_buckets() {
    let h = exponential(0, 1, 0.0, (0, &[2]), (0, &[3]));
    let ctx = make_ctx(&[h.encode()]);
    let rows = query(
        &ctx,
        "SELECT bin_center, count FROM expand_histogram((SELECT h FROM t))",
    )
    .await;
    assert_eq!(rows.len(), 3);
    let center = |i: usize| {
        rows[i][0]
            .as_ref()
            .expect("center")
            .parse::<f64>()
            .expect("f64")
    };
    assert_close(center(0), -2.0f64.sqrt());
    assert_close(center(1), 0.0);
    assert_close(center(2), 2.0f64.sqrt());
}

#[tokio::test]
async fn expand_histogram_of_a_null_blob_is_empty() {
    let (_, _, blobs) = sample_blobs();
    let ctx = make_ctx(&blobs);
    let rows = query(
        &ctx,
        "SELECT * FROM expand_histogram((SELECT arrow_cast(NULL, 'Binary')))",
    )
    .await;
    assert!(rows.is_empty());
}

#[tokio::test]
async fn otel_histogram_to_jsonb_describes_the_buckets() {
    let (_, _, blobs) = sample_blobs();
    let exp = exponential(1, 2, 0.5, (3, &[4]), (0, &[]));
    let mut all = blobs;
    all.push(exp.encode());
    let ctx = make_ctx(&all);
    let rows = column(
        &ctx,
        "SELECT jsonb_format_json(otel_histogram_to_jsonb(h)) FROM t",
    )
    .await;
    let parse = |v: &Option<String>| -> serde_like::Value {
        serde_like::parse(v.as_deref().expect("json"))
    };
    let first = parse(&rows[0]);
    assert_eq!(first.get("kind"), "\"histogram\"");
    assert_eq!(first.get("count"), "20");
    assert_eq!(first.get("bucket_counts"), "[0,10,10,0]");
    assert_eq!(first.get("explicit_bounds"), "[10.0,20.0,30.0]");
    let third = parse(&rows[2]);
    assert_eq!(third.get("kind"), "\"exponential_histogram\"");
    assert_eq!(third.get("scale"), "1");
    assert_eq!(third.get("zero_count"), "2");
    assert_eq!(
        third.get("positive"),
        "{\"bucket_counts\":[4],\"offset\":3}"
    );
}

/// Minimal top-level key extractor for the compact JSON the UDF produces, avoiding a serde
/// dependency in this test crate.
mod serde_like {
    pub struct Value(String);

    pub fn parse(text: &str) -> Value {
        Value(text.replace(": ", ":").replace(", ", ","))
    }

    impl Value {
        pub fn get(&self, key: &str) -> String {
            let needle = format!("\"{key}\":");
            let start = self
                .0
                .find(&needle)
                .unwrap_or_else(|| panic!("{key} in {}", self.0))
                + needle.len();
            let rest = &self.0[start..];
            let mut depth = 0i32;
            let mut end = rest.len();
            for (i, c) in rest.char_indices() {
                match c {
                    '[' | '{' => depth += 1,
                    ']' | '}' => {
                        if depth == 0 {
                            end = i;
                            break;
                        }
                        depth -= 1;
                    }
                    ',' if depth == 0 => {
                        end = i;
                        break;
                    }
                    _ => {}
                }
            }
            rest[..end].to_string()
        }
    }
}

#[test]
fn merge_exponential_far_apart_high_scale_values_stays_within_cap() {
    // Single-value histograms at 1e-3 and 1e3 on scale 20
    let index = |v: f64| (v.log2() * 2f64.powi(20)).floor() as i32;
    let a = exponential(20, 0, 0.0, (index(1e-3), &[1]), (0, &[]));
    let b = exponential(20, 0, 0.0, (index(1e3), &[1]), (0, &[]));
    let m = merge(&a, &b).expect("merge");
    let (scale, _, positive, _) = exp_parts(&m);
    assert!(scale < 20);
    assert!(positive.counts.len() <= 160);
    assert_eq!(positive.counts.iter().sum::<u64>(), 2);
}

#[test]
fn merge_exponential_extreme_offsets_do_not_panic() {
    let a = exponential(0, 0, 0.0, (i32::MIN, &[1]), (i32::MAX, &[1]));
    let b = exponential(0, 0, 0.0, (i32::MAX, &[1]), (i32::MIN, &[1]));
    assert!(merge(&a, &b).is_err());
}

#[test]
fn merge_exponential_never_goes_below_decodable_scale() {
    let a = exponential(0, 0, 0.0, (-1000, &[1]), (0, &[]));
    let b = exponential(0, 0, 0.0, (1000, &[1]), (0, &[]));
    let m = merge(&a, &b).expect("merge");
    let decoded = OtelHistogram::decode(&m.encode()).expect("merged blob decodes");
    assert_eq!(decoded.count, 2);
}

#[test]
fn decode_rejects_out_of_range_exponential_scale() {
    let h = exponential(21, 0, 0.0, (0, &[1]), (0, &[]));
    assert!(OtelHistogram::decode(&h.encode()).is_err());
}
