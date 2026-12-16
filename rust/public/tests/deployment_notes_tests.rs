//! Tests for the `deployment_notes()` table function over a plain `SessionContext`.

use datafusion::arrow::array::{Array, AsArray};
use datafusion::prelude::SessionContext;
use micromegas::servers::deployment_notes_table_function::register_deployment_notes;
use micromegas::settings::{DbOverrides, EnvFallbacks, SelfServiceSettings, SettingsSource};
use micromegas_analytics::lakehouse::read_scope::IsolationConfig;
use std::sync::Arc;

fn context_with_notes(notes: Option<&str>) -> SessionContext {
    let settings = SettingsSource::with_overrides(
        EnvFallbacks {
            isolation: Arc::new(IsolationConfig::default()),
            self_service: SelfServiceSettings::default(),
            retention_days: 90,
            parquet_row_group_flush_mb: 100,
        },
        DbOverrides {
            deployment_notes: notes.map(Arc::from),
            ..DbOverrides::default()
        },
    );
    let ctx = SessionContext::new();
    register_deployment_notes(&ctx, Arc::new(settings));
    ctx
}

#[tokio::test]
async fn returns_one_body_row_when_set() {
    let ctx = context_with_notes(Some("# Notes\nuse errors"));
    let batches = ctx
        .sql("SELECT * FROM deployment_notes()")
        .await
        .expect("plan")
        .collect()
        .await
        .expect("collect");
    assert_eq!(batches.iter().map(|b| b.num_rows()).sum::<usize>(), 1);
    assert_eq!(batches[0].schema().field(0).name(), "body");
    assert_eq!(
        batches[0].column(0).as_string::<i32>().value(0),
        "# Notes\nuse errors"
    );
    assert_eq!(batches[0].column(0).null_count(), 0);
}

#[tokio::test]
async fn returns_no_rows_when_unset() {
    let ctx = context_with_notes(None);
    let batches = ctx
        .sql("SELECT * FROM deployment_notes()")
        .await
        .expect("plan")
        .collect()
        .await
        .expect("collect");
    assert_eq!(batches.iter().map(|b| b.num_rows()).sum::<usize>(), 0);
}

#[tokio::test]
async fn an_argument_is_an_error() {
    let ctx = context_with_notes(Some("x"));
    let err = ctx
        .sql("SELECT * FROM deployment_notes(1)")
        .await
        .expect_err("arguments are rejected");
    assert!(err.to_string().contains("takes no arguments"), "{err}");
}
