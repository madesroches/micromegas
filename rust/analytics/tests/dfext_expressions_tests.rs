use chrono::{TimeZone, Utc};
use datafusion::prelude::*;
use micromegas_analytics::dfext::expressions::exp_to_timestamp;

#[test]
fn malformed_timestamp_error_names_value_and_format() {
    let value = "2026-12-16 2026-12-17T00:00:00+00:00";
    let err = exp_to_timestamp(&lit(value)).unwrap_err().to_string();
    assert!(err.contains(&format!("'{value}'")), "{err}");
    assert!(err.contains("RFC 3339"), "{err}");
    assert!(err.contains("input contains invalid characters"), "{err}");
}

#[test]
fn truncated_timestamp_error_names_value() {
    let value = "T00:00:00+00:00";
    let err = exp_to_timestamp(&lit(value)).unwrap_err().to_string();
    assert!(err.contains(&format!("'{value}'")), "{err}");
}

#[test]
fn valid_timestamp_parses() {
    let ts = exp_to_timestamp(&lit("2026-12-16T00:00:00Z")).unwrap();
    assert_eq!(ts, Utc.with_ymd_and_hms(2026, 12, 16, 0, 0, 0).unwrap());
}
