//! Merging of encoded OTel histograms, used by `sum_histograms`.
use super::otel_codec::{ExpBuckets, MIN_EXP_SCALE, OtelBuckets, OtelHistogram, decode_column};
use datafusion::arrow::array::ArrayRef;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::Accumulator;
use datafusion::scalar::ScalarValue;

/// Default maximum bucket count of the OTel SDK exponential histogram aggregation.
pub const MAX_EXP_BUCKETS: usize = 160;

const NAME: &str = "sum_histograms";

fn exec_err<T>(msg: &str) -> Result<T> {
    Err(DataFusionError::Execution(format!("{NAME}: {msg}")))
}

fn merge_opt(a: Option<f64>, b: Option<f64>, f: impl Fn(f64, f64) -> f64) -> Option<f64> {
    Some(f(a?, b?))
}

fn add_counts(a: &[u64], b: &[u64]) -> Vec<u64> {
    a.iter().zip(b).map(|(x, y)| x.saturating_add(*y)).collect()
}

fn downscale(b: &ExpBuckets, shift: u32) -> ExpBuckets {
    if shift == 0 || b.counts.is_empty() {
        return b.clone();
    }
    let shift = shift.min(31);
    let first = i64::from(b.offset) >> shift;
    let last = (i64::from(b.offset) + b.counts.len() as i64 - 1) >> shift;
    let mut counts = vec![0u64; (last - first) as usize + 1];
    for (j, c) in b.counts.iter().enumerate() {
        let index = (i64::from(b.offset) + j as i64) >> shift;
        let slot = &mut counts[(index - first) as usize];
        *slot = slot.saturating_add(*c);
    }
    ExpBuckets {
        offset: first as i32,
        counts,
    }
}

/// Both inputs must already share a scale.
fn add_buckets(a: &ExpBuckets, b: &ExpBuckets) -> ExpBuckets {
    if a.counts.is_empty() {
        return b.clone();
    }
    if b.counts.is_empty() {
        return a.clone();
    }
    let lo = a.offset.min(b.offset);
    let hi = (i64::from(a.offset) + a.counts.len() as i64)
        .max(i64::from(b.offset) + b.counts.len() as i64);
    let mut counts = vec![0u64; (hi - i64::from(lo)) as usize];
    for src in [a, b] {
        for (j, c) in src.counts.iter().enumerate() {
            let slot = &mut counts[(i64::from(src.offset) - i64::from(lo)) as usize + j];
            *slot = slot.saturating_add(*c);
        }
    }
    ExpBuckets { offset: lo, counts }
}

fn shift_between(from: i32, to: i32) -> u32 {
    (i64::from(from) - i64::from(to)).clamp(0, 31) as u32
}

/// Index range covered by `b` once downscaled by `shift`, computed without allocating.
fn shifted_range(b: &ExpBuckets, shift: u32) -> Option<(i64, i64)> {
    if b.counts.is_empty() {
        return None;
    }
    Some((
        i64::from(b.offset) >> shift,
        (i64::from(b.offset) + b.counts.len() as i64 - 1) >> shift,
    ))
}

/// Number of buckets spanned by the union of two ranges downscaled to `scale`.
fn merged_span(a: (&ExpBuckets, i32), b: (&ExpBuckets, i32), scale: i32) -> usize {
    let ranges = [a, b]
        .into_iter()
        .filter_map(|(r, from)| shifted_range(r, shift_between(from, scale)));
    let (lo, hi) = ranges.fold((i64::MAX, i64::MIN), |(lo, hi), (l, h)| {
        (lo.min(l), hi.max(h))
    });
    if lo > hi { 0 } else { (hi - lo + 1) as usize }
}

/// Moves into the zero bucket every bucket whose upper edge is within `threshold`, returning the
/// number of observations moved.
fn fold_into_zero(b: &mut ExpBuckets, scale: i32, threshold: f64) -> u64 {
    let step = (-f64::from(scale)).exp2();
    let mut folded = 0u64;
    let mut nb_folded_buckets = 0;
    for (j, c) in b.counts.iter().enumerate() {
        let upper = ((f64::from(b.offset) + j as f64 + 1.0) * step).exp2();
        if upper > threshold {
            break;
        }
        folded = folded.saturating_add(*c);
        nb_folded_buckets += 1;
    }
    b.counts.drain(..nb_folded_buckets);
    b.offset = b.offset.saturating_add(nb_folded_buckets as i32);
    folded
}

fn merge_exponential(a: &OtelHistogram, b: &OtelHistogram) -> Result<OtelBuckets> {
    let (
        OtelBuckets::Exponential {
            scale: scale_a,
            zero_count: zero_a,
            zero_threshold: threshold_a,
            positive: pos_a,
            negative: neg_a,
        },
        OtelBuckets::Exponential {
            scale: scale_b,
            zero_count: zero_b,
            zero_threshold: threshold_b,
            positive: pos_b,
            negative: neg_b,
        },
    ) = (&a.buckets, &b.buckets)
    else {
        unreachable!("caller checks both sides are exponential");
    };
    let widest_input = [pos_a, neg_a, pos_b, neg_b]
        .iter()
        .map(|r| r.counts.len())
        .max()
        .unwrap_or(0);
    let cap = MAX_EXP_BUCKETS.max(widest_input);
    // Pick the final scale before allocating: a dense merge of far-apart buckets can be huge.
    let mut scale = *scale_a.min(scale_b);
    while merged_span((pos_a, *scale_a), (pos_b, *scale_b), scale) > cap
        || merged_span((neg_a, *scale_a), (neg_b, *scale_b), scale) > cap
    {
        // Below the decodable floor the blob would be rejected on read; forged offsets can still
        // span too much there, so fail instead of allocating.
        if scale <= MIN_EXP_SCALE {
            return exec_err("merged exponential buckets exceed the bucket limit");
        }
        scale -= 1;
    }
    let shift = |from: i32| shift_between(from, scale);
    let mut positive = add_buckets(
        &downscale(pos_a, shift(*scale_a)),
        &downscale(pos_b, shift(*scale_b)),
    );
    let mut negative = add_buckets(
        &downscale(neg_a, shift(*scale_a)),
        &downscale(neg_b, shift(*scale_b)),
    );
    let threshold = threshold_a.max(*threshold_b);
    let mut zero_count = zero_a.saturating_add(*zero_b);
    zero_count = zero_count.saturating_add(fold_into_zero(&mut positive, scale, threshold));
    zero_count = zero_count.saturating_add(fold_into_zero(&mut negative, scale, threshold));
    Ok(OtelBuckets::Exponential {
        scale,
        zero_count,
        zero_threshold: threshold,
        positive,
        negative,
    })
}

/// Adds two histograms of the same kind.
pub fn merge(a: &OtelHistogram, b: &OtelHistogram) -> Result<OtelHistogram> {
    let buckets = match (&a.buckets, &b.buckets) {
        (
            OtelBuckets::Explicit {
                bounds: bounds_a,
                counts: counts_a,
            },
            OtelBuckets::Explicit {
                bounds: bounds_b,
                counts: counts_b,
            },
        ) => {
            let same_bounds = bounds_a.len() == bounds_b.len()
                && bounds_a
                    .iter()
                    .zip(bounds_b)
                    .all(|(x, y)| x.to_bits() == y.to_bits());
            if !same_bounds {
                return exec_err("cannot merge explicit histograms with different bucket bounds");
            }
            OtelBuckets::Explicit {
                bounds: bounds_a.clone(),
                counts: add_counts(counts_a, counts_b),
            }
        }
        (OtelBuckets::Exponential { .. }, OtelBuckets::Exponential { .. }) => {
            merge_exponential(a, b)?
        }
        _ => return exec_err("cannot merge explicit and exponential histograms"),
    };
    Ok(OtelHistogram {
        count: a.count.saturating_add(b.count),
        sum: merge_opt(a.sum, b.sum, |x, y| x + y),
        min: merge_opt(a.min, b.min, f64::min),
        max: merge_opt(a.max, b.max, f64::max),
        buckets,
    })
}

/// Accumulator behind `sum_histograms` over OTel histogram blobs.
#[derive(Debug, Default)]
pub struct OtelHistogramAccumulator {
    merged: Option<OtelHistogram>,
}

impl OtelHistogramAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    fn fold(&mut self, array: &ArrayRef) -> Result<()> {
        for histogram in decode_column(NAME, array)?.into_iter().flatten() {
            self.merged = Some(match self.merged.take() {
                None => histogram,
                Some(acc) => merge(&acc, &histogram)?,
            });
        }
        Ok(())
    }

    fn to_scalar(&self) -> ScalarValue {
        ScalarValue::Binary(self.merged.as_ref().map(OtelHistogram::encode))
    }
}

impl Accumulator for OtelHistogramAccumulator {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        let [array] = values else {
            return exec_err("expected exactly one argument");
        };
        self.fold(array)
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        Ok(self.to_scalar())
    }

    fn size(&self) -> usize {
        size_of_val(self)
            + self.merged.as_ref().map_or(0, |h| match &h.buckets {
                OtelBuckets::Explicit { bounds, counts } => (bounds.len() + counts.len()) * 8,
                OtelBuckets::Exponential {
                    positive, negative, ..
                } => (positive.counts.len() + negative.counts.len()) * 8,
            })
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        Ok(vec![self.to_scalar()])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        let [array] = states else {
            return exec_err("expected exactly one state column");
        };
        self.fold(array)
    }
}
