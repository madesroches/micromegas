//! Compact, versioned binary encoding of OTLP histogram data points.
use super::histogram_udaf::make_histogram_arrow_type;
use crate::binary_column_accessor::create_binary_accessor;
use anyhow::{Result, bail, ensure};
use datafusion::arrow::array::ArrayRef;
use datafusion::arrow::datatypes::DataType;
use datafusion::error::DataFusionError;
use datafusion::logical_expr::{Signature, TypeSignature, Volatility};

const MAGIC: &[u8; 4] = b"MMOH";
const VERSION: u8 = 1;
const KIND_EXPLICIT: u8 = 1;
const KIND_EXPONENTIAL: u8 = 2;
const HAS_SUM: u8 = 1;
const HAS_MIN: u8 = 2;
const HAS_MAX: u8 = 4;

/// Populated buckets of one sign of an exponential histogram: `counts[i]` is the bucket at index
/// `offset + i`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExpBuckets {
    pub offset: i32,
    pub counts: Vec<u64>,
}

/// Bucket layout of a histogram.
#[derive(Debug, Clone, PartialEq)]
pub enum OtelBuckets {
    /// `counts.len() == bounds.len() + 1`
    Explicit { bounds: Vec<f64>, counts: Vec<u64> },
    Exponential {
        scale: i32,
        zero_count: u64,
        zero_threshold: f64,
        positive: ExpBuckets,
        negative: ExpBuckets,
    },
}

/// One bucket of a histogram, in a layout-independent form.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bucket {
    pub lower: f64,
    pub upper: f64,
    pub count: u64,
    /// true for non-zero buckets of an exponential histogram, which interpolate log-linearly
    pub exponential: bool,
}

/// A decoded OTLP histogram data point.
#[derive(Debug, Clone, PartialEq)]
pub struct OtelHistogram {
    pub count: u64,
    pub sum: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub buckets: OtelBuckets,
}

fn put_uleb(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn put_sleb(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && byte & 0x40 == 0) || (v == -1 && byte & 0x40 != 0);
        if done {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn put_f64(out: &mut Vec<u8>, v: f64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_exp_buckets(out: &mut Vec<u8>, b: &ExpBuckets) {
    put_sleb(out, i64::from(b.offset));
    put_uleb(out, b.counts.len() as u64);
    for c in &b.counts {
        put_uleb(out, *c);
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        ensure!(
            self.bytes.len() - self.pos >= n,
            "truncated OTel histogram blob"
        );
        let s = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn f64(&mut self) -> Result<f64> {
        let b = self.take(8)?;
        Ok(f64::from_le_bytes(b.try_into().expect("8 bytes")))
    }

    fn uleb(&mut self) -> Result<u64> {
        let mut result = 0u64;
        let mut shift = 0u32;
        loop {
            let byte = self.u8()?;
            ensure!(shift < 64, "varint too long in OTel histogram blob");
            result |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
        }
    }

    fn sleb(&mut self) -> Result<i64> {
        let mut result = 0i64;
        let mut shift = 0u32;
        loop {
            let byte = self.u8()?;
            ensure!(shift < 64, "varint too long in OTel histogram blob");
            result |= i64::from(byte & 0x7f) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                if shift < 64 && byte & 0x40 != 0 {
                    result |= -1i64 << shift;
                }
                return Ok(result);
            }
        }
    }

    // A length must be coverable by the remaining bytes (every element takes at least one byte),
    // which stops a corrupt blob from requesting a huge allocation.
    fn len(&mut self, min_bytes_per_item: usize) -> Result<usize> {
        let n = self.uleb()?;
        let remaining = (self.bytes.len() - self.pos) as u64;
        ensure!(
            n.saturating_mul(min_bytes_per_item as u64) <= remaining,
            "truncated OTel histogram blob"
        );
        Ok(n as usize)
    }

    fn exp_buckets(&mut self) -> Result<ExpBuckets> {
        let offset = i32::try_from(self.sleb()?)?;
        let n = self.len(1)?;
        let mut counts = Vec::with_capacity(n);
        for _ in 0..n {
            counts.push(self.uleb()?);
        }
        Ok(ExpBuckets { offset, counts })
    }
}

/// Valid range of the OTLP exponential histogram scale.
pub const MIN_EXP_SCALE: i32 = -10;
pub const MAX_EXP_SCALE: i32 = 20;

fn exp_bounds(scale: i32, index: i64) -> f64 {
    (index as f64 * (-f64::from(scale)).exp2()).exp2()
}

impl OtelHistogram {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.push(match self.buckets {
            OtelBuckets::Explicit { .. } => KIND_EXPLICIT,
            OtelBuckets::Exponential { .. } => KIND_EXPONENTIAL,
        });
        let mut present = 0u8;
        if self.sum.is_some() {
            present |= HAS_SUM;
        }
        if self.min.is_some() {
            present |= HAS_MIN;
        }
        if self.max.is_some() {
            present |= HAS_MAX;
        }
        out.push(present);
        put_uleb(&mut out, self.count);
        for v in [self.sum, self.min, self.max].into_iter().flatten() {
            put_f64(&mut out, v);
        }
        match &self.buckets {
            OtelBuckets::Explicit { bounds, counts } => {
                put_uleb(&mut out, bounds.len() as u64);
                for b in bounds {
                    put_f64(&mut out, *b);
                }
                for c in counts {
                    put_uleb(&mut out, *c);
                }
            }
            OtelBuckets::Exponential {
                scale,
                zero_count,
                zero_threshold,
                positive,
                negative,
            } => {
                put_sleb(&mut out, i64::from(*scale));
                put_uleb(&mut out, *zero_count);
                put_f64(&mut out, *zero_threshold);
                put_exp_buckets(&mut out, positive);
                put_exp_buckets(&mut out, negative);
            }
        }
        out
    }

    /// Rejects anything that was not produced by [`OtelHistogram::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader { bytes, pos: 0 };
        ensure!(
            r.take(4).is_ok_and(|m| m == MAGIC),
            "not an OTel histogram blob (bad magic)"
        );
        let version = r.u8()?;
        ensure!(
            version == VERSION,
            "unsupported OTel histogram blob version {version}"
        );
        let kind = r.u8()?;
        let present = r.u8()?;
        let count = r.uleb()?;
        let mut opt = |flag: u8| -> Result<Option<f64>> {
            if present & flag != 0 {
                Ok(Some(r.f64()?))
            } else {
                Ok(None)
            }
        };
        let sum = opt(HAS_SUM)?;
        let min = opt(HAS_MIN)?;
        let max = opt(HAS_MAX)?;
        let buckets = match kind {
            KIND_EXPLICIT => {
                let n = r.len(8)?;
                let mut bounds = Vec::with_capacity(n);
                for _ in 0..n {
                    bounds.push(r.f64()?);
                }
                let mut counts = Vec::with_capacity(n + 1);
                for _ in 0..=n {
                    counts.push(r.uleb()?);
                }
                OtelBuckets::Explicit { bounds, counts }
            }
            KIND_EXPONENTIAL => {
                let scale = i32::try_from(r.sleb()?)?;
                ensure!(
                    (MIN_EXP_SCALE..=MAX_EXP_SCALE).contains(&scale),
                    "OTel exponential histogram scale {scale} out of range"
                );
                let zero_count = r.uleb()?;
                let zero_threshold = r.f64()?;
                let positive = r.exp_buckets()?;
                let negative = r.exp_buckets()?;
                OtelBuckets::Exponential {
                    scale,
                    zero_count,
                    zero_threshold,
                    positive,
                    negative,
                }
            }
            other => bail!("unknown OTel histogram kind {other}"),
        };
        ensure!(
            r.pos == bytes.len(),
            "trailing bytes in OTel histogram blob"
        );
        Ok(Self {
            count,
            sum,
            min,
            max,
            buckets,
        })
    }

    pub fn kind(&self) -> &'static str {
        match self.buckets {
            OtelBuckets::Explicit { .. } => "histogram",
            OtelBuckets::Exponential { .. } => "exponential_histogram",
        }
    }

    /// Buckets in ascending order, including empty ones.
    pub fn bucket_list(&self) -> Vec<Bucket> {
        match &self.buckets {
            OtelBuckets::Explicit { bounds, counts } => {
                let n = bounds.len();
                if n == 0 {
                    let mean = match self.sum {
                        Some(sum) if self.count > 0 => Some(sum / self.count as f64),
                        _ => None,
                    };
                    return vec![Bucket {
                        lower: self.min.or(mean).unwrap_or(0.0),
                        upper: self.max.or(mean).unwrap_or(0.0),
                        count: counts.first().copied().unwrap_or(0),
                        exponential: false,
                    }];
                }
                counts
                    .iter()
                    .enumerate()
                    .map(|(i, count)| {
                        let lower = if i == 0 {
                            self.min.map_or(bounds[0], |m| m.min(bounds[0]))
                        } else {
                            bounds[i - 1]
                        };
                        let upper = if i == n {
                            self.max.map_or(bounds[n - 1], |m| m.max(bounds[n - 1]))
                        } else {
                            bounds[i]
                        };
                        Bucket {
                            lower,
                            upper,
                            count: *count,
                            exponential: false,
                        }
                    })
                    .collect()
            }
            OtelBuckets::Exponential {
                scale,
                zero_count,
                zero_threshold,
                positive,
                negative,
            } => {
                let mut out = Vec::with_capacity(positive.counts.len() + negative.counts.len() + 1);
                for (j, count) in negative.counts.iter().enumerate().rev() {
                    let index = i64::from(negative.offset) + j as i64;
                    out.push(Bucket {
                        lower: -exp_bounds(*scale, index + 1),
                        upper: -exp_bounds(*scale, index),
                        count: *count,
                        exponential: true,
                    });
                }
                out.push(Bucket {
                    lower: -zero_threshold,
                    upper: *zero_threshold,
                    count: *zero_count,
                    exponential: false,
                });
                for (j, count) in positive.counts.iter().enumerate() {
                    let index = i64::from(positive.offset) + j as i64;
                    out.push(Bucket {
                        lower: exp_bounds(*scale, index),
                        upper: exp_bounds(*scale, index + 1),
                        count: *count,
                        exponential: true,
                    });
                }
                out
            }
        }
    }
}

/// Estimates the value at `ratio` (0..=1) of the distribution. None when the histogram is empty.
pub fn estimate_quantile(h: &OtelHistogram, ratio: f64) -> Option<f64> {
    let buckets = h.bucket_list();
    let total: u64 = buckets.iter().map(|b| b.count).sum();
    if h.count == 0 || total == 0 {
        return None;
    }
    let rank = ratio.clamp(0.0, 1.0) * total as f64;
    let mut cumulative = 0u64;
    let mut estimate = None;
    for b in buckets.iter().filter(|b| b.count > 0) {
        let before = cumulative as f64;
        cumulative += b.count;
        let r = ((rank - before) / b.count as f64).clamp(0.0, 1.0);
        estimate = Some(interpolate(b, r));
        if cumulative as f64 >= rank {
            break;
        }
    }
    estimate.map(|v| match (h.min, h.max) {
        (Some(min), Some(max)) if min <= max => v.clamp(min, max),
        (Some(min), None) => v.max(min),
        (None, Some(max)) => v.min(max),
        _ => v,
    })
}

fn interpolate(b: &Bucket, r: f64) -> f64 {
    if b.exponential && b.lower != 0.0 && b.upper != 0.0 {
        b.lower * (b.upper / b.lower).powf(r)
    } else {
        b.lower + r * (b.upper - b.lower)
    }
}

/// Representative value of a bucket for plotting: the arithmetic midpoint, or the sign-aware
/// geometric midpoint for non-zero exponential buckets.
pub fn bucket_center(b: &Bucket) -> f64 {
    if b.exponential && b.lower != 0.0 && b.upper != 0.0 {
        (b.lower * b.upper).sqrt().copysign(b.lower)
    } else {
        (b.lower + b.upper) / 2.0
    }
}

/// True for the column types an encoded OTel histogram can arrive in.
pub fn is_otel_blob_type(data_type: &DataType) -> bool {
    matches!(data_type, DataType::Binary | DataType::BinaryView)
}

/// Signature accepting the native histogram struct or an OTel histogram blob, followed by
/// `extra_args`.
pub fn native_or_otel_signature(extra_args: &[DataType]) -> Signature {
    let variant = |first: DataType| {
        let mut types = vec![first];
        types.extend_from_slice(extra_args);
        TypeSignature::Exact(types)
    };
    Signature::one_of(
        vec![
            variant(make_histogram_arrow_type()),
            variant(DataType::Binary),
            variant(DataType::BinaryView),
        ],
        Volatility::Immutable,
    )
}

/// Decodes every row of a Binary/BinaryView column; NULL rows stay `None`.
pub fn decode_column(
    func_name: &str,
    array: &ArrayRef,
) -> Result<Vec<Option<OtelHistogram>>, DataFusionError> {
    let accessor = create_binary_accessor(array)
        .map_err(|e| DataFusionError::Execution(format!("{func_name}: {e}")))?;
    (0..accessor.len())
        .map(|i| {
            if accessor.is_null(i) {
                return Ok(None);
            }
            OtelHistogram::decode(accessor.value(i))
                .map(Some)
                .map_err(|e| DataFusionError::Execution(format!("{func_name}: {e}")))
        })
        .collect()
}
