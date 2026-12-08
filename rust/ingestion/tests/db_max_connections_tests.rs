use micromegas_ingestion::data_lake_connection::db_max_connections;
use serial_test::serial;

const VAR: &str = "MICROMEGAS_DB_MAX_CONNECTIONS";

/// Clears the var on drop so a failing assertion can't leak state into the next test.
struct EnvGuard;

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: tests are serialized with `#[serial]`.
        unsafe { std::env::remove_var(VAR) }
    }
}

fn with_var(value: Option<&str>) -> u32 {
    // SAFETY: tests are serialized with `#[serial]`.
    unsafe {
        match value {
            Some(v) => std::env::set_var(VAR, v),
            None => std::env::remove_var(VAR),
        }
    }
    db_max_connections(7)
}

#[test]
#[serial]
fn unset_uses_default() {
    let _guard = EnvGuard;
    assert_eq!(with_var(None), 7);
}

#[test]
#[serial]
fn valid_value_is_used() {
    let _guard = EnvGuard;
    assert_eq!(with_var(Some("42")), 42);
}

#[test]
#[serial]
fn zero_uses_default() {
    let _guard = EnvGuard;
    assert_eq!(with_var(Some("0")), 7);
}

#[test]
#[serial]
fn garbage_uses_default() {
    let _guard = EnvGuard;
    assert_eq!(with_var(Some("lots")), 7);
}
