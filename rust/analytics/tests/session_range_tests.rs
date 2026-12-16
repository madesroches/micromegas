//! Offline (no live DB) tests for `SessionRange` handling in `MaterializedView::scan` and
//! `make_session_context`, over a fake view that counts its `jit_update` calls.

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use datafusion::arrow::datatypes::{DataType, Field, Schema};
use datafusion::catalog::TableProvider;
use datafusion::logical_expr::Expr;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::prelude::SessionContext;
use micromegas_analytics::lakehouse::audience_guard::{AudienceGuard, AudienceIndex};
use micromegas_analytics::lakehouse::dataframe_time_bounds::{
    DataFrameTimeBounds, NamedColumnsTimeBounds,
};
use micromegas_analytics::lakehouse::lakehouse_context::LakehouseContext;
use micromegas_analytics::lakehouse::log_view::LogViewMaker;
use micromegas_analytics::lakehouse::materialized_view::MaterializedView;
use micromegas_analytics::lakehouse::partition::Partition;
use micromegas_analytics::lakehouse::partition_cache::{
    NullPartitionProvider, PartitionCache, QueryPartitionProvider,
};
use micromegas_analytics::lakehouse::query::{SessionRange, make_session_context};
use micromegas_analytics::lakehouse::read_scope::CallerContext;
use micromegas_analytics::lakehouse::read_scope::ReadScope;
use micromegas_analytics::lakehouse::runtime::make_runtime_env;
use micromegas_analytics::lakehouse::session_configurator::NoOpSessionConfigurator;
use micromegas_analytics::lakehouse::view::{PartitionSpec, View, ViewMetadata};
use micromegas_analytics::lakehouse::view_factory::{ViewFactory, ViewMaker};
use micromegas_analytics::lakehouse::view_partitions_table_function::ViewPartitionsTableFunction;
use micromegas_analytics::time::TimeRange;
use micromegas_ingestion::data_lake_connection::DataLakeConnection;
use micromegas_telemetry::blob_storage::BlobStorage;
use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;

async fn make_offline_lakehouse_context() -> Arc<LakehouseContext> {
    let db_pool = sqlx::PgPool::connect_lazy("postgres://user:pass@127.0.0.1:1/db")
        .expect("connect_lazy should not touch the network");
    let object_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let blob_storage = Arc::new(BlobStorage::new(
        object_store,
        object_store::path::Path::from("lakehouse"),
    ));
    let lake = Arc::new(DataLakeConnection::new(db_pool, blob_storage));
    let runtime = Arc::new(make_runtime_env().expect("make_runtime_env"));
    Arc::new(LakehouseContext::new(lake, runtime).expect("LakehouseContext::new"))
}

fn fake_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("a", DataType::Int64, false),
        Field::new("b", DataType::Int64, false),
    ]))
}

#[derive(Debug)]
struct FakeView {
    requires_range: bool,
    jit_calls: Mutex<Vec<Option<TimeRange>>>,
}

impl FakeView {
    fn new(requires_range: bool) -> Arc<Self> {
        Arc::new(Self {
            requires_range,
            jit_calls: Mutex::new(vec![]),
        })
    }

    fn calls(&self) -> Vec<Option<TimeRange>> {
        self.jit_calls.lock().expect("lock").clone()
    }
}

#[async_trait]
impl View for FakeView {
    fn get_view_set_name(&self) -> Arc<String> {
        Arc::new("fake_view".to_string())
    }

    fn get_view_instance_id(&self) -> Arc<String> {
        Arc::new("global".to_string())
    }

    async fn make_batch_partition_spec(
        &self,
        _lakehouse: Arc<LakehouseContext>,
        _existing_partitions: Arc<PartitionCache>,
        _insert_range: TimeRange,
    ) -> Result<Arc<dyn PartitionSpec>> {
        unimplemented!("not used by the scan tests")
    }

    fn get_file_schema_hash(&self) -> Vec<u8> {
        vec![1]
    }

    fn get_file_schema(&self) -> Arc<Schema> {
        fake_schema()
    }

    async fn jit_update(
        &self,
        _lakehouse: Arc<LakehouseContext>,
        query_range: Option<TimeRange>,
    ) -> Result<()> {
        self.jit_calls.lock().expect("lock").push(query_range);
        Ok(())
    }

    fn make_time_filter(&self, _begin: DateTime<Utc>, _end: DateTime<Utc>) -> Result<Vec<Expr>> {
        Ok(vec![])
    }

    fn get_time_bounds(&self) -> Arc<dyn DataFrameTimeBounds> {
        Arc::new(NamedColumnsTimeBounds::new(
            Arc::new("a".to_string()),
            Arc::new("b".to_string()),
        ))
    }

    fn get_update_group(&self) -> Option<i32> {
        if self.requires_range { None } else { Some(1) }
    }

    fn requires_query_range(&self) -> bool {
        self.requires_range
    }
}

#[derive(Debug)]
struct PanickingProvider;

impl fmt::Display for PanickingProvider {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "PanickingProvider")
    }
}

#[async_trait]
impl QueryPartitionProvider for PanickingProvider {
    async fn fetch(
        &self,
        _view_set_name: &str,
        _view_instance_id: &str,
        _query_range: Option<TimeRange>,
        _file_schema_hash: Vec<u8>,
    ) -> Result<Vec<Partition>> {
        panic!("NoPartitions must not fetch partitions");
    }

    async fn fetch_insert_range(
        &self,
        _view_set_name: &str,
        _view_instance_id: &str,
        _insert_range: TimeRange,
        _file_schema_hash: Vec<u8>,
    ) -> Result<Vec<Partition>> {
        panic!("NoPartitions must not fetch partitions");
    }
}

/// Records the query range of every fetch.
#[derive(Debug, Default)]
struct RecordingProvider {
    fetches: Mutex<Vec<Option<TimeRange>>>,
}

impl fmt::Display for RecordingProvider {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "RecordingProvider")
    }
}

#[async_trait]
impl QueryPartitionProvider for RecordingProvider {
    async fn fetch(
        &self,
        _view_set_name: &str,
        _view_instance_id: &str,
        query_range: Option<TimeRange>,
        _file_schema_hash: Vec<u8>,
    ) -> Result<Vec<Partition>> {
        self.fetches.lock().expect("lock").push(query_range);
        Ok(vec![])
    }

    async fn fetch_insert_range(
        &self,
        _view_set_name: &str,
        _view_instance_id: &str,
        insert_range: TimeRange,
        _file_schema_hash: Vec<u8>,
    ) -> Result<Vec<Partition>> {
        self.fetches.lock().expect("lock").push(Some(insert_range));
        Ok(vec![])
    }
}

async fn scan(
    lakehouse: &Arc<LakehouseContext>,
    view: Arc<FakeView>,
    provider: Arc<dyn QueryPartitionProvider>,
    range: SessionRange,
) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
    let table = MaterializedView::new(
        lakehouse.clone(),
        lakehouse.reader_factory().clone(),
        view,
        provider,
        range,
        None,
    );
    let ctx = SessionContext::new();
    let state = ctx.state();
    table.scan(&state, None, &[], None).await
}

fn a_range() -> TimeRange {
    let now = Utc::now();
    TimeRange::new(now - TimeDelta::hours(1), now)
}

#[tokio::test]
async fn unbounded_scan_of_a_range_requiring_view_errors_without_jit() {
    let lakehouse = make_offline_lakehouse_context().await;
    let view = FakeView::new(true);
    let err = scan(
        &lakehouse,
        view.clone(),
        Arc::new(NullPartitionProvider {}),
        SessionRange::Unbounded,
    )
    .await
    .expect_err("an unbounded scan of an on-demand view must fail");
    let msg = err.to_string();
    assert!(msg.contains("fake_view"), "unexpected error: {msg}");
    assert!(
        msg.contains("needs a query time range"),
        "unexpected error: {msg}"
    );
    assert!(view.calls().is_empty());
}

#[tokio::test]
async fn unbounded_scan_of_an_ordinary_view_is_unchanged() {
    let lakehouse = make_offline_lakehouse_context().await;
    let view = FakeView::new(false);
    scan(
        &lakehouse,
        view.clone(),
        Arc::new(NullPartitionProvider {}),
        SessionRange::Unbounded,
    )
    .await
    .expect("scan");
    assert_eq!(view.calls(), vec![None]);
}

#[tokio::test]
async fn no_partitions_scan_is_an_empty_plan_with_the_schema() {
    let lakehouse = make_offline_lakehouse_context().await;
    let view = FakeView::new(true);
    let plan = scan(
        &lakehouse,
        view.clone(),
        Arc::new(PanickingProvider),
        SessionRange::NoPartitions,
    )
    .await
    .expect("scan");
    assert_eq!(plan.schema(), fake_schema());
    assert!(view.calls().is_empty());
}

#[tokio::test]
async fn snapshot_scan_runs_jit_without_a_range_then_fetches() {
    let lakehouse = make_offline_lakehouse_context().await;
    let view = FakeView::new(true);
    let provider = Arc::new(RecordingProvider::default());
    scan(
        &lakehouse,
        view.clone(),
        provider.clone(),
        SessionRange::Snapshot,
    )
    .await
    .expect("scan");
    assert_eq!(view.calls(), vec![None]);
    assert_eq!(*provider.fetches.lock().expect("lock"), vec![None]);
}

#[tokio::test]
async fn query_scan_runs_jit_over_the_range() {
    let lakehouse = make_offline_lakehouse_context().await;
    let view = FakeView::new(true);
    let provider = Arc::new(RecordingProvider::default());
    let range = a_range();
    scan(
        &lakehouse,
        view.clone(),
        provider.clone(),
        SessionRange::Query(range),
    )
    .await
    .expect("scan");
    assert_eq!(view.calls(), vec![Some(range)]);
    assert_eq!(*provider.fetches.lock().expect("lock"), vec![Some(range)]);
}

#[tokio::test]
async fn only_a_query_range_installs_the_table_scan_rewrite() {
    let lakehouse = make_offline_lakehouse_context().await;
    let cases = [
        (SessionRange::Query(a_range()), true),
        (SessionRange::Unbounded, false),
        (SessionRange::Snapshot, false),
        (SessionRange::NoPartitions, false),
    ];
    for (range, expect_rewrite) in cases {
        let ctx = make_session_context(
            lakehouse.clone(),
            Arc::new(NullPartitionProvider {}),
            range,
            Arc::new(ViewFactory::new(vec![])),
            Arc::new(NoOpSessionConfigurator),
            CallerContext::maintenance(),
        )
        .await
        .expect("make_session_context");
        let has_rewrite = ctx
            .state()
            .analyzer()
            .rules
            .iter()
            .any(|rule| rule.name() == "table_scan_rewrite");
        assert_eq!(has_rewrite, expect_rewrite, "{range:?}");
    }
}

fn log_view_factory() -> Arc<ViewFactory> {
    let log_entries_view = LogViewMaker {}
        .make_view("global")
        .expect("log_entries global view");
    let mut factory = ViewFactory::new(vec![log_entries_view]);
    factory.add_view_set("log_entries".to_string(), Arc::new(LogViewMaker {}));
    Arc::new(factory)
}

fn log_partition(
    view_instance_id: &str,
    schema_hash: Vec<u8>,
    begin: DateTime<Utc>,
    end: DateTime<Utc>,
    num_rows: i64,
) -> Partition {
    Partition {
        view_metadata: ViewMetadata {
            view_set_name: Arc::new("log_entries".to_string()),
            view_instance_id: Arc::new(view_instance_id.to_string()),
            file_schema_hash: schema_hash,
        },
        insert_time_range: TimeRange::new(begin, end),
        event_time_range: Some(TimeRange::new(begin, end)),
        updated: end,
        file_path: Some("some/file.parquet".to_string()),
        file_size: 100,
        source_data_hash: num_rows.to_le_bytes().to_vec(),
        num_rows,
        sort_order: None,
        max_sort_key_time: None,
    }
}

fn log_schema_hash() -> Vec<u8> {
    LogViewMaker {}
        .make_view("global")
        .expect("log_entries global view")
        .get_file_schema_hash()
}

fn minutes(n: i64) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2024-01-01T10:00:00Z")
        .expect("parse")
        .to_utc()
        + TimeDelta::minutes(n)
}

fn cache_of(partitions: Vec<Partition>) -> PartitionCache {
    let mut cache = PartitionCache::empty(TimeRange::new(minutes(-10), minutes(100)));
    cache.partitions = partitions;
    cache
}

#[tokio::test]
async fn fetch_insert_range_overlaps_by_insert_time_and_keeps_straddlers_whole() {
    let hash = log_schema_hash();
    let cache = cache_of(vec![
        log_partition("global", hash.clone(), minutes(0), minutes(1), 10),
        log_partition("global", hash.clone(), minutes(1), minutes(2), 20),
        // straddles the range's begin
        log_partition("global", hash.clone(), minutes(2), minutes(10), 30),
        // other schema, other instance
        log_partition("global", vec![9], minutes(3), minutes(4), 40),
        log_partition("other", hash.clone(), minutes(3), minutes(4), 50),
    ]);
    let found = cache
        .fetch_insert_range(
            "log_entries",
            "global",
            TimeRange::new(minutes(1), minutes(5)),
            hash.clone(),
        )
        .await
        .expect("fetch_insert_range");
    let rows: Vec<i64> = found.iter().map(|p| p.num_rows).collect();
    assert_eq!(rows, vec![20, 30]);
    // touching at the end is not overlapping
    let found = cache
        .fetch_insert_range(
            "log_entries",
            "global",
            TimeRange::new(minutes(10), minutes(11)),
            hash,
        )
        .await
        .expect("fetch_insert_range");
    assert!(found.is_empty());
}

fn all_guard() -> Arc<AudienceGuard> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
        .expect("connect_lazy should not touch the network");
    let index = Arc::new(AudienceIndex::new(
        pool,
        10,
        std::time::Duration::from_secs(300),
        Arc::from("public"),
    ));
    Arc::new(AudienceGuard::new(ReadScope::All, false, vec![], index))
}

async fn count_over(cache: PartitionCache, sql: &str) -> i64 {
    let ctx = SessionContext::new();
    ctx.register_udtf(
        "view_partitions_for_insert_range",
        Arc::new(ViewPartitionsTableFunction::new(
            Arc::new(cache),
            log_view_factory(),
            all_guard(),
        )),
    );
    let batches = ctx
        .sql(sql)
        .await
        .expect("plan")
        .collect()
        .await
        .expect("run");
    let column = batches[0].column(0);
    column
        .as_any()
        .downcast_ref::<datafusion::arrow::array::Int64Array>()
        .expect("int64")
        .value(0)
}

#[tokio::test]
async fn view_partitions_for_insert_range_sums_rows_of_overlapping_current_partitions() {
    let hash = log_schema_hash();
    let cache = || {
        cache_of(vec![
            log_partition("global", hash.clone(), minutes(0), minutes(1), 10),
            log_partition("global", hash.clone(), minutes(1), minutes(10), 20),
            log_partition("global", vec![9], minutes(1), minutes(2), 40),
        ])
    };
    let sum = "SELECT COALESCE(SUM(num_rows), 0) AS count FROM \
        view_partitions_for_insert_range('log_entries', 'global', '{b}', '{e}')";
    let query = |b: DateTime<Utc>, e: DateTime<Utc>| {
        sum.replace("{b}", &b.to_rfc3339())
            .replace("{e}", &e.to_rfc3339())
    };
    assert_eq!(
        count_over(cache(), &query(minutes(0), minutes(1))).await,
        10
    );
    // the straddling partition counts whole in each bucket
    assert_eq!(
        count_over(cache(), &query(minutes(2), minutes(3))).await,
        20
    );
    assert_eq!(
        count_over(cache(), &query(minutes(0), minutes(3))).await,
        30
    );
    assert_eq!(
        count_over(cache(), &query(minutes(20), minutes(21))).await,
        0
    );
}

#[tokio::test]
async fn view_partitions_for_insert_range_rejects_an_unknown_view_set() {
    let ctx = SessionContext::new();
    ctx.register_udtf(
        "view_partitions_for_insert_range",
        Arc::new(ViewPartitionsTableFunction::new(
            Arc::new(cache_of(vec![])),
            log_view_factory(),
            all_guard(),
        )),
    );
    let result = ctx
        .sql(
            "SELECT * FROM view_partitions_for_insert_range(\
             'no_such_view', 'global', '2024-01-01T10:00:00Z', '2024-01-01T10:01:00Z')",
        )
        .await;
    assert!(result.is_err());
}
