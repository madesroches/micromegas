//! Threading tests for the authorization seam: exercises `FlightSqlServiceImpl` through the real
//! `AuthService`/tonic stack (a genuine TCP listener, a real `tonic::transport::Server`, and a
//! real Flight SQL client), rather than calling its handler methods directly, so that a
//! regression in tonic's request-extension propagation -- the mechanism this whole seam rests
//! on -- fails loudly instead of silently.
//!
//! `OwnershipRewrite` consumes the resolved `ReadScope`, but every
//! query here is a trivial `SELECT 1`/`SELECT 1 AS one` that never scans a `MaterializedView`, so
//! none of these tests observe a filtered query result either way -- they inject a recording stub
//! `ReadPolicy` -- the same seam a store-backed policy occupies elsewhere -- and assert on what
//! it was called with. `start_server`'s `ViewFactory` still registers `processes`/`streams`,
//! which `make_session_context` requires for every resolved `ReadScope::Audiences` caller
//! regardless of what the query touches.

use anyhow::{Result, anyhow};
use arrow_flight::error::FlightError;
use arrow_flight::flight_service_client::FlightServiceClient;
use arrow_flight::flight_service_server::FlightServiceServer;
use arrow_flight::sql::CommandStatementIngest;
use arrow_flight::sql::client::FlightSqlServiceClient;
use async_trait::async_trait;
use datafusion::arrow::array::AsArray;
use datafusion::arrow::array::RecordBatch;
use datafusion::arrow::datatypes::{DataType, Schema};
use futures::TryStreamExt;
use micromegas::servers::connect_info_layer::ConnectedIncoming;
use micromegas::servers::flight_sql_service_impl::FlightSqlServiceImpl;
use micromegas::servers::query_admission::{AdmissionConfig, AdmissionScheduler};
use micromegas::settings::{DbOverrides, EnvFallbacks, SelfServiceSettings, SettingsSource};
use micromegas_analytics::lakehouse::blocks_view::BlocksView;
use micromegas_analytics::lakehouse::lakehouse_context::LakehouseContext;
use micromegas_analytics::lakehouse::partition_cache::NullPartitionProvider;
use micromegas_analytics::lakehouse::processes_view::make_processes_view;
use micromegas_analytics::lakehouse::read_scope::IsolationConfig;
use micromegas_analytics::lakehouse::runtime::make_runtime_env;
use micromegas_analytics::lakehouse::session_configurator::NoOpSessionConfigurator;
use micromegas_analytics::lakehouse::streams_view::make_streams_view;
use micromegas_analytics::lakehouse::view_definition_store::PgViewDefinitionStore;
use micromegas_analytics::lakehouse::view_factory::ViewFactory;
use micromegas_analytics::lakehouse::view_registry::ViewRegistry;
use micromegas_auth::api_key::{ApiKeyAuthProvider, parse_key_ring};
use micromegas_auth::policy::{AudienceGrants, AudienceReadPolicy, ReadPolicy, ReadableAudiences};
use micromegas_auth::tower::AuthService;
use micromegas_auth::types::{
    AuthContext, AuthProvider, AuthType, ProviderUnavailable, RequestParts,
};
use micromegas_ingestion::data_lake_connection::DataLakeConnection;
use micromegas_telemetry::blob_storage::BlobStorage;
use micromegas_tracing::event::in_memory_sink::InMemorySink;
use micromegas_tracing::levels::{LevelFilter, set_max_level};
use micromegas_tracing::test_utils::{collect_logs, init_in_memory_tracing};
use serial_test::serial;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tonic::Code;
use tonic::transport::{Channel, Server};
use tower::ServiceBuilder;
use tower::layer::layer_fn;

/// An offline (no live DB, no network object store) `LakehouseContext`, matching
/// `rust/analytics/tests/lakehouse_admin_gate_test.rs`'s harness -- planning a trivial query like
/// `SELECT 1` never touches either.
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

/// Builds a `ViewFactory` registering real `processes`/`streams` global views (mirroring
/// `default_view_factory`'s construction of them, and the same pattern
/// `analytics/tests/thread_spans_ordering_db_test.rs` uses), rather than
/// `lakehouse_admin_gate_test.rs`'s `ViewFactory::new(vec![])`. `OwnershipRewrite` requires
/// `processes`/`streams` to be registered for every `ReadScope::Audiences` caller -- every test
/// in this file resolves that scope via an auth provider, so without this fixture
/// `make_session_context` would fail before any SQL is planned. `SqlBatchView::new` only
/// *plans* its transform query (`ctx.sql(...)`, never executed), so the offline, `connect_lazy`
/// lakehouse this file already uses is sufficient.
async fn make_view_factory_with_processes_and_streams(
    lakehouse: &LakehouseContext,
) -> Arc<ViewFactory> {
    let blocks_view =
        Arc::new(BlocksView::new(lakehouse.default_audience()).expect("BlocksView::new"));
    let processes_view = Arc::new(
        make_processes_view(
            lakehouse.runtime().clone(),
            lakehouse.lake().clone(),
            Arc::new(ViewFactory::new(vec![blocks_view.clone()])),
        )
        .await
        .expect("make_processes_view"),
    );
    let streams_view = Arc::new(
        make_streams_view(
            lakehouse.runtime().clone(),
            lakehouse.lake().clone(),
            Arc::new(ViewFactory::new(vec![blocks_view.clone()])),
        )
        .await
        .expect("make_streams_view"),
    );
    Arc::new(ViewFactory::new(vec![
        processes_view,
        streams_view,
        blocks_view,
    ]))
}

/// The settings every pre-existing test runs under: pinned to an empty isolation config.
fn default_settings() -> SettingsSource {
    SettingsSource::pinned(Arc::new(IsolationConfig::default()))
}

/// Poll the given address until a TCP connection succeeds or the timeout elapses.
async fn wait_for_server_ready(addr: SocketAddr, timeout: Duration) {
    let start = std::time::Instant::now();
    loop {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            return;
        }
        if start.elapsed() > timeout {
            panic!("server did not become ready within {timeout:?}");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Starts a real `FlightSqlServiceImpl` behind a real `AuthService` layer, on a real TCP
/// listener. Returns the address it is listening on.
async fn start_server(
    auth_provider: Option<Arc<dyn AuthProvider>>,
    read_policy: Arc<dyn ReadPolicy>,
    settings: SettingsSource,
    admission: Option<Arc<AdmissionScheduler>>,
) -> SocketAddr {
    let lakehouse = make_offline_lakehouse_context().await;
    let part_provider = Arc::new(NullPartitionProvider {});
    let view_factory = make_view_factory_with_processes_and_streams(&lakehouse).await;
    let session_configurator = Arc::new(NoOpSessionConfigurator);
    // A `ViewRegistry` over the fixture factory, backed by the Postgres store over this test's
    // existing `connect_lazy` pool -- this test never calls `reload()`, so the store is never
    // actually queried, and `current()` returns the fixture factory unchanged.
    let view_registry = Arc::new(ViewRegistry::new(
        view_factory,
        Arc::new(PgViewDefinitionStore::new(lakehouse.lake().db_pool.clone())),
        lakehouse.runtime().clone(),
        lakehouse.lake().clone(),
        session_configurator.clone(),
    ));
    let svc = FlightServiceServer::new(FlightSqlServiceImpl::new(
        lakehouse,
        part_provider,
        view_registry,
        session_configurator,
        read_policy,
        Arc::new(settings),
        0,
        admission,
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binding listener");
    let addr = listener.local_addr().expect("getting local addr");

    tokio::spawn(async move {
        let stream = async_stream::stream! {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => yield Ok(stream),
                    Err(e) => yield Err(e),
                }
            }
        };
        let layer = ServiceBuilder::new()
            .layer(layer_fn(move |inner| AuthService {
                inner,
                auth_provider: auth_provider.clone(),
            }))
            .into_inner();
        Server::builder()
            .layer(layer)
            .add_service(svc)
            .serve_with_incoming(stream)
            .await
            .expect("server failed");
    });

    wait_for_server_ready(addr, Duration::from_secs(2)).await;
    addr
}

/// Same server setup as [`start_server`], but wraps the listener in [`ConnectedIncoming`] so a
/// `SocketAddr` extension (peer address, per `Connected::connect_info`) is present on every
/// request -- unlike `start_server`'s own raw `TcpStream` incoming, which never attaches one.
/// Needed only for the IP-allowlist enforcement test below, which relies on
/// `resolve_client_ip`'s socket-address fallback (no `X-Forwarded-For` header involved).
async fn start_server_with_connect_info(
    auth_provider: Option<Arc<dyn AuthProvider>>,
    read_policy: Arc<dyn ReadPolicy>,
) -> SocketAddr {
    let settings = default_settings();
    let lakehouse = make_offline_lakehouse_context().await;
    let part_provider = Arc::new(NullPartitionProvider {});
    let view_factory = make_view_factory_with_processes_and_streams(&lakehouse).await;
    let session_configurator = Arc::new(NoOpSessionConfigurator);
    let view_registry = Arc::new(ViewRegistry::new(
        view_factory,
        Arc::new(PgViewDefinitionStore::new(lakehouse.lake().db_pool.clone())),
        lakehouse.runtime().clone(),
        lakehouse.lake().clone(),
        session_configurator.clone(),
    ));
    let svc = FlightServiceServer::new(FlightSqlServiceImpl::new(
        lakehouse,
        part_provider,
        view_registry,
        session_configurator,
        read_policy,
        Arc::new(settings),
        0,
        None,
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binding listener");
    let addr = listener.local_addr().expect("getting local addr");

    tokio::spawn(async move {
        let incoming = ConnectedIncoming::new(listener);
        let layer = ServiceBuilder::new()
            .layer(layer_fn(move |inner| AuthService {
                inner,
                auth_provider: auth_provider.clone(),
            }))
            .into_inner();
        Server::builder()
            .layer(layer)
            .add_service(svc)
            .serve_with_incoming(incoming)
            .await
            .expect("server failed");
    });

    wait_for_server_ready(addr, Duration::from_secs(2)).await;
    addr
}

/// A restricted `ApiKeyAuthProvider` seeded with one key, named `name`, permitted only from
/// `allowed_cidrs`.
fn restricted_api_key_provider(
    name: &str,
    key: &str,
    allowed_cidrs: &[&str],
) -> Arc<dyn AuthProvider> {
    let cidrs_json = allowed_cidrs
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let keyring = parse_key_ring(&format!(
        r#"[{{"name": "{name}", "key": "{key}", "allowed_cidrs": [{cidrs_json}]}}]"#
    ))
    .expect("parsing keyring");
    Arc::new(ApiKeyAuthProvider::new(keyring))
}

async fn connect(addr: SocketAddr) -> FlightSqlServiceClient<Channel> {
    let channel = Channel::builder(format!("http://{addr}").parse().expect("parsing uri"))
        .connect()
        .await
        .expect("connecting to server");
    FlightSqlServiceClient::new_from_inner(FlightServiceClient::new(channel))
}

/// An `ApiKeyAuthProvider` seeded with one key, named `name`. API keys carry
/// `allow_delegation: true`, which is what the hole-#2 test needs: an OIDC caller with
/// mismatched attribution is rejected before scope resolution ever runs
/// (`validate_and_resolve_user_attribution_grpc`), so only a delegating credential can reach
/// the resolver with client-claimed attribution that diverges from the authenticated identity.
fn api_key_provider(name: &str, key: &str) -> Arc<dyn AuthProvider> {
    let keyring = parse_key_ring(&format!(r#"[{{"name": "{name}", "key": "{key}"}}]"#))
        .expect("parsing keyring");
    Arc::new(ApiKeyAuthProvider::new(keyring))
}

/// Returns `Ok(status.code())` when `result` is a tonic-status-carrying `FlightError`; panics
/// on any other error shape or on success -- every test using this expects the RPC itself to
/// fail with a specific gRPC status, not merely "fail somehow".
fn expect_status_code<T: std::fmt::Debug>(result: std::result::Result<T, FlightError>) -> Code {
    match result {
        Err(FlightError::Tonic(status)) => status.code(),
        Err(other) => panic!("expected a tonic Status error, got: {other:?}"),
        Ok(value) => panic!("expected the RPC to fail, got: {value:?}"),
    }
}

/// A `ReadPolicy` that always fails -- the only way to exercise the resolver's `Err` branch,
/// since the shipped `AudienceReadPolicy` cannot fail.
#[derive(Debug)]
struct FailingReadPolicy {
    unavailable: bool,
}

#[async_trait]
impl ReadPolicy for FailingReadPolicy {
    async fn resolve(&self, _caller: &AuthContext) -> Result<ReadableAudiences> {
        if self.unavailable {
            Err(ProviderUnavailable(anyhow!("key store outage")).into())
        } else {
            Err(anyhow!("resolution denied"))
        }
    }
}

/// A `ReadPolicy` resolving every caller to `ReadableAudiences::Every`.
#[derive(Debug)]
struct EveryReadPolicy;

#[async_trait]
impl ReadPolicy for EveryReadPolicy {
    async fn resolve(&self, _caller: &AuthContext) -> Result<ReadableAudiences> {
        Ok(ReadableAudiences::Every)
    }
}

/// Records every `AuthContext` it was called with, alongside the `ReadableAudiences` it
/// returned -- a deterministic function of the caller's `subject` (not a fixed constant), so
/// that comparing the resolved scope across two calls is a meaningful assertion rather than a
/// tautology.
#[derive(Debug, Default)]
struct RecordingReadPolicy {
    calls: Mutex<Vec<(AuthContext, ReadableAudiences)>>,
}

impl RecordingReadPolicy {
    fn calls(&self) -> Vec<(AuthContext, ReadableAudiences)> {
        self.calls.lock().expect("lock").clone()
    }
}

#[async_trait]
impl ReadPolicy for RecordingReadPolicy {
    async fn resolve(&self, caller: &AuthContext) -> Result<ReadableAudiences> {
        let resolved =
            ReadableAudiences::Listed(Arc::from([format!("subject:{}", caller.subject)]));
        self.calls
            .lock()
            .expect("lock")
            .push((caller.clone(), resolved.clone()));
        Ok(resolved)
    }
}

/// An `AuthProvider` stub returning a fixed `AuthContext` carrying `memberships` -- neither
/// `ApiKeyAuthProvider` (no memberships at all) nor a real `OidcAuthProvider` (needs a live
/// JWKS) can exercise a membership-bearing caller without much heavier test infrastructure.
#[derive(Debug)]
struct GroupsAuthProvider {
    memberships: Vec<String>,
}

#[async_trait]
impl AuthProvider for GroupsAuthProvider {
    fn name(&self) -> &'static str {
        "groups"
    }

    async fn validate_request(&self, _parts: &dyn RequestParts) -> Result<AuthContext> {
        Ok(AuthContext {
            subject: "groups-caller".to_string(),
            email: Some("groups-caller@example.com".to_string()),
            issuer: "test-issuer".to_string(),
            audience: None,
            expires_at: None,
            auth_type: AuthType::Oidc,
            allow_delegation: false,
            bound_audience: None,
            read_audiences: vec![],
            analytics_key_id: None,
            memberships: self.memberships.clone().into(),
        })
    }
}

// ---------------------------------------------------------------------------
// Fail-closed resolution
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial]
async fn provider_unavailable_maps_to_status_unavailable() {
    let auth_provider = api_key_provider("test", "secret");
    let policy = Arc::new(FailingReadPolicy { unavailable: true });
    let addr = start_server(Some(auth_provider), policy, default_settings(), None).await;
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());

    let info = client
        .execute("SELECT 1".to_string(), None)
        .await
        .expect("get_flight_info_statement itself does not resolve a scope");
    let ticket = info.endpoint[0].ticket.clone().expect("ticket");

    let result = client.do_get(ticket).await;
    assert_eq!(
        expect_status_code(result),
        Code::Unavailable,
        "a ProviderUnavailable error must map to Status::unavailable, never a scope"
    );
}

/// A DB-backed settings source whose cold load cannot reach a database: the read policy resolves,
/// so the `Unavailable` can only come from the settings load on the `Some(auth_ctx)` arm.
#[tokio::test]
#[serial]
async fn settings_store_outage_maps_to_status_unavailable() {
    let auth_provider = api_key_provider("test", "secret");
    let policy = Arc::new(AudienceReadPolicy::new(AudienceGrants::empty()));
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(50))
        .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
        .expect("connect_lazy should not touch the network");
    let env = || EnvFallbacks {
        isolation: Arc::new(IsolationConfig::default()),
        self_service: SelfServiceSettings::default(),
        retention_days: 90,
        parquet_row_group_flush_mb: 100,
    };
    let settings = SettingsSource::new(env(), pool, Duration::from_secs(60));
    let addr = start_server(Some(auth_provider), policy, settings, None).await;
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());

    let info = client
        .execute("SELECT 1".to_string(), None)
        .await
        .expect("get_flight_info_statement itself does not resolve a scope");
    let ticket = info.endpoint[0].ticket.clone().expect("ticket");

    let result = client.do_get(ticket).await;
    assert_eq!(expect_status_code(result), Code::Unavailable);
}

/// Plans `EXPLAIN SELECT process_id FROM processes` and returns the plan text.
async fn explain_processes(addr: SocketAddr) -> String {
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());
    let info = client
        .execute("EXPLAIN SELECT process_id FROM processes".to_string(), None)
        .await
        .expect("execute");
    let ticket = info.endpoint[0].ticket.clone().expect("ticket");
    let stream = client.do_get(ticket).await.expect("do_get");
    let batches: Vec<RecordBatch> = stream.try_collect().await.expect("collect");
    datafusion::arrow::util::pretty::pretty_format_batches(&batches)
        .expect("format")
        .to_string()
}

/// `ReadableAudiences::Every` maps to a filtered scope, never `ReadScope::All`: the `processes`
/// plan carries an `audience IS NOT NULL` predicate.
#[tokio::test]
#[serial]
async fn every_audience_resolution_stays_filtered() {
    let empty_env = EnvFallbacks {
        isolation: Arc::new(IsolationConfig::default()),
        self_service: SelfServiceSettings::default(),
        retention_days: 90,
        parquet_row_group_flush_mb: 100,
    };
    let plan = explain_processes(
        start_server(
            Some(api_key_provider("test", "secret")),
            Arc::new(EveryReadPolicy),
            SettingsSource::with_overrides(empty_env, DbOverrides::default()),
            None,
        )
        .await,
    )
    .await;
    assert!(
        plan.contains("IS NOT NULL") && plan.contains("audience"),
        "expected an audience IS NOT NULL filter in the plan:\n{plan}"
    );
}

/// The `Some(auth_ctx)` arm must evaluate the request with the stored isolation config, not the
/// env one: a stored `processes` public view set removes the ownership filter from the plan.
#[tokio::test]
#[serial]
async fn stored_isolation_config_is_applied_to_authenticated_requests() {
    let empty_env = || EnvFallbacks {
        isolation: Arc::new(IsolationConfig::default()),
        self_service: SelfServiceSettings::default(),
        retention_days: 90,
        parquet_row_group_flush_mb: 100,
    };
    let policy = || Arc::new(AudienceReadPolicy::new(AudienceGrants::empty()));

    let filtered = explain_processes(
        start_server(
            Some(api_key_provider("test", "secret")),
            policy(),
            SettingsSource::with_overrides(empty_env(), DbOverrides::default()),
            None,
        )
        .await,
    )
    .await;
    let unfiltered = explain_processes(
        start_server(
            Some(api_key_provider("test", "secret")),
            policy(),
            SettingsSource::with_overrides(
                empty_env(),
                DbOverrides {
                    isolation: Some(Arc::new(IsolationConfig {
                        public_view_sets: vec!["processes".to_string()],
                    })),
                    ..DbOverrides::default()
                },
            ),
            None,
        )
        .await,
    )
    .await;
    assert_ne!(
        filtered, unfiltered,
        "a stored public view set must change the plan:\n{filtered}\n---\n{unfiltered}"
    );
}

#[tokio::test]
#[serial]
async fn other_policy_error_maps_to_status_permission_denied() {
    let auth_provider = api_key_provider("test", "secret");
    let policy = Arc::new(FailingReadPolicy { unavailable: false });
    let addr = start_server(Some(auth_provider), policy, default_settings(), None).await;
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());

    let info = client
        .execute("SELECT 1".to_string(), None)
        .await
        .expect("get_flight_info_statement itself does not resolve a scope");
    let ticket = info.endpoint[0].ticket.clone().expect("ticket");

    let result = client.do_get(ticket).await;
    assert_eq!(
        expect_status_code(result),
        Code::PermissionDenied,
        "a non-ProviderUnavailable error must map to Status::permission_denied, never a scope"
    );
}

/// Same failing policy on the prepared-statement path (`do_action_create_prepared_statement`),
/// closing hole #1 with the same fail-closed guarantee as `do_get`.
#[tokio::test]
#[serial]
async fn prepared_statement_path_also_fails_closed() {
    let auth_provider = api_key_provider("test", "secret");
    let policy = Arc::new(FailingReadPolicy { unavailable: true });
    let addr = start_server(Some(auth_provider), policy, default_settings(), None).await;
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());

    let result = client.prepare("SELECT 1".to_string(), None).await;
    assert_eq!(expect_status_code(result), Code::Unavailable);
}

// ---------------------------------------------------------------------------
// Hole #2: ReadScope must derive from AuthContext, never from claimed attribution
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial]
async fn read_scope_resolves_from_auth_context_not_claimed_attribution() {
    let auth_provider = api_key_provider("delegating-key", "secret");
    let policy = Arc::new(RecordingReadPolicy::default());
    let addr = start_server(
        Some(auth_provider),
        policy.clone(),
        default_settings(),
        None,
    )
    .await;
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());
    // A client-claimed attribution naming a different principal than the authenticated
    // credential. Only representable with a delegating (API-key) credential: an OIDC caller
    // with mismatched attribution is rejected with permission_denied by
    // `validate_and_resolve_user_attribution_grpc` before scope resolution ever runs.
    client.set_header("x-user-id", "attacker@example.com");
    client.set_header("x-user-email", "attacker@example.com");

    let info = client
        .execute("SELECT 1".to_string(), None)
        .await
        .expect("execute");
    let ticket = info.endpoint[0].ticket.clone().expect("ticket");
    client.do_get(ticket).await.expect("do_get");

    let calls = policy.calls();
    assert_eq!(calls.len(), 1, "expected exactly one resolve() call");
    let (auth_ctx, _) = &calls[0];
    assert_eq!(
        auth_ctx.subject, "delegating-key",
        "ReadPolicy must resolve from the authenticated AuthContext"
    );
    assert_ne!(
        auth_ctx.subject, "attacker@example.com",
        "ReadPolicy must never resolve from client-claimed attribution"
    );
}

// ---------------------------------------------------------------------------
// IP allowlist enforcement over the real gRPC/tonic stack
// ---------------------------------------------------------------------------

/// A key restricted to a CIDR range containing the test client's own loopback peer address
/// authenticates -- exercised through `ConnectedIncoming`, `AuthService`, and
/// `resolve_client_ip`'s socket-address fallback, not a canned `RequestParts`.
#[tokio::test]
#[serial]
async fn ip_allowlist_accepts_connection_from_an_in_range_peer_address() {
    let auth_provider = restricted_api_key_provider("test", "secret", &["127.0.0.0/8"]);
    let policy = Arc::new(RecordingReadPolicy::default());
    let addr = start_server_with_connect_info(Some(auth_provider), policy).await;
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());

    let info = client
        .execute("SELECT 1".to_string(), None)
        .await
        .expect("execute should succeed for an in-range peer address");
    let ticket = info.endpoint[0].ticket.clone().expect("ticket");
    client
        .do_get(ticket)
        .await
        .expect("do_get should succeed for an in-range peer address");
}

/// A key restricted to a CIDR range that does not contain the test client's loopback peer
/// address is rejected with `unauthenticated` -- the same status an outright wrong key gets.
#[tokio::test]
#[serial]
async fn ip_allowlist_rejects_connection_from_an_out_of_range_peer_address() {
    let auth_provider = restricted_api_key_provider("test", "secret", &["203.0.113.0/24"]);
    let policy = Arc::new(RecordingReadPolicy::default());
    let addr = start_server_with_connect_info(Some(auth_provider), policy).await;
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());

    // `AuthService` rejects the request before it ever reaches `FlightSqlServiceImpl`, so the
    // very first RPC (`execute`, i.e. `get_flight_info_statement`) fails -- unlike the
    // `ReadPolicy`-failure tests above, which succeed here and fail later at `do_get`.
    let result = client.execute("SELECT 1".to_string(), None).await;
    assert_eq!(
        expect_status_code(result),
        Code::Unauthenticated,
        "an out-of-range peer address must be rejected the same way an invalid key is"
    );
}

// ---------------------------------------------------------------------------
// Prepared statement vs. do_get scope equality
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial]
async fn prepared_statement_resolves_the_same_scope_as_do_get() {
    let auth_provider = api_key_provider("same-key", "secret");
    let policy = Arc::new(RecordingReadPolicy::default());
    let addr = start_server(
        Some(auth_provider),
        policy.clone(),
        default_settings(),
        None,
    )
    .await;
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());

    client
        .prepare("SELECT 1".to_string(), None)
        .await
        .expect("prepare");

    let info = client
        .execute("SELECT 1".to_string(), None)
        .await
        .expect("execute");
    let ticket = info.endpoint[0].ticket.clone().expect("ticket");
    client.do_get(ticket).await.expect("do_get");

    let calls = policy.calls();
    assert_eq!(calls.len(), 2, "expected one resolve() call per RPC path");
    let (prepared_ctx, prepared_scope) = &calls[0];
    let (do_get_ctx, do_get_scope) = &calls[1];
    assert_eq!(prepared_ctx.subject, do_get_ctx.subject);
    assert_eq!(
        prepared_scope, do_get_scope,
        "prepared-statement and do_get must resolve the same scope for the same credentials"
    );
}

// ---------------------------------------------------------------------------
// Extension survives the stack (load-bearing: tonic must propagate request extensions)
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial]
async fn auth_context_with_memberships_survives_the_real_tonic_stack() {
    let auth_provider: Arc<dyn AuthProvider> = Arc::new(GroupsAuthProvider {
        memberships: vec!["team-a".to_string(), "team-b".to_string()],
    });
    let policy = Arc::new(RecordingReadPolicy::default());
    let addr = start_server(
        Some(auth_provider),
        policy.clone(),
        default_settings(),
        None,
    )
    .await;
    let mut client = connect(addr).await;
    // GroupsAuthProvider ignores the bearer token's content, but AuthService still requires the
    // header to be present to invoke validate_request at all.
    client.set_token("irrelevant".to_string());

    let info = client
        .execute("SELECT 1".to_string(), None)
        .await
        .expect("execute");
    let ticket = info.endpoint[0].ticket.clone().expect("ticket");
    client.do_get(ticket).await.expect("do_get");

    let calls = policy.calls();
    assert_eq!(calls.len(), 1);
    let (auth_ctx, _) = &calls[0];
    assert_eq!(
        auth_ctx.memberships.as_ref(),
        ["team-a".to_string(), "team-b".to_string()],
        "the AuthContext observed by the handler, via request.extensions(), must be the one \
         AuthService inserted -- including the memberships field -- proving tonic propagated the \
         extension all the way from the tower layer to the FlightSqlServiceImpl handler"
    );
}

// ---------------------------------------------------------------------------
// No behavior change: a policy with no grant source still resolves a scope
// ---------------------------------------------------------------------------

/// A policy with no grant source (no static map, no store) resolves a scope through the real
/// `AudienceReadPolicy::default()` -- not an error, not a crash -- and a query's results are
/// unaffected: `SELECT 1 AS one` never scans a `MaterializedView`, so `OwnershipRewrite` has
/// nothing to filter here even though it is registered and active for this resolved
/// `ReadScope::Audiences` caller; `do_get` must still succeed and return the same row it would
/// without this seam at all.
#[tokio::test]
#[serial]
async fn policy_with_no_grant_source_resolves_a_scope_and_query_results_are_unaffected() {
    let auth_provider = api_key_provider("test", "secret");
    let policy: Arc<dyn ReadPolicy> = Arc::new(AudienceReadPolicy::default());
    let addr = start_server(Some(auth_provider), policy, default_settings(), None).await;
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());

    let info = client
        .execute("SELECT 1 AS one".to_string(), None)
        .await
        .expect("execute must succeed under an unconfigured (default) policy");
    let ticket = info.endpoint[0].ticket.clone().expect("ticket");
    let flight_stream = client
        .do_get(ticket)
        .await
        .expect("do_get must succeed under an unconfigured (default) policy");
    let batches: Vec<_> = flight_stream
        .try_collect()
        .await
        .expect("collecting batches");
    let total_rows: usize = batches.iter().map(|b| b.num_rows()).sum();
    assert_eq!(total_rows, 1, "SELECT 1 must still return exactly one row");
}

// ---------------------------------------------------------------------------
// bulk_ingest admin gate: non-admin callers must be rejected
// ---------------------------------------------------------------------------

/// `do_put_statement_ingest`'s `is_admin` check rejects a non-admin
/// caller before it ever reaches `bulk_ingest`, so this needs no live Postgres or object
/// store: an `ApiKeyAuthProvider` credential is always non-admin (see `api_key.rs`), and a
/// single empty (zero-row, zero-column) record batch is enough to reach the check -- the
/// gate denies before any ingestion work happens. A genuinely empty stream (no batches at
/// all) never reaches the server: `FlightDataEncoderBuilder` only emits a message once it
/// sees a schema or a first batch, so the command/descriptor would never be sent.
#[tokio::test]
#[serial]
async fn bulk_ingest_denies_non_admin_caller() {
    let auth_provider = api_key_provider("test", "secret");
    let policy = Arc::new(RecordingReadPolicy::default());
    let addr = start_server(Some(auth_provider), policy, default_settings(), None).await;
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());

    let command = CommandStatementIngest {
        table: "processes".to_string(),
        ..Default::default()
    };
    let batch = RecordBatch::new_empty(Arc::new(Schema::empty()));
    let result = client
        .execute_ingest(command, futures::stream::once(async { Ok(batch) }))
        .await;

    assert_eq!(
        expect_status_code(result),
        Code::PermissionDenied,
        "a non-admin caller must be rejected by the bulk_ingest admin gate"
    );
}

// ---------------------------------------------------------------------------
// View DDL admin gate: non-admin callers must be rejected
// ---------------------------------------------------------------------------

/// Mirrors `bulk_ingest_denies_non_admin_caller`: covers the wiring that `execute_query` actually
/// routes DDL through `authorize_view_ddl` before `make_session_context`, not just that the gate
/// function itself is correct. An `ApiKeyAuthProvider` credential is always non-admin, so
/// `authorize_view_ddl` must reject this before any DB or object-store access happens (the view
/// definition is already parsed and validated by this point).
#[tokio::test]
#[serial]
async fn view_ddl_denies_non_admin_caller() {
    let auth_provider = api_key_provider("test", "secret");
    let policy = Arc::new(RecordingReadPolicy::default());
    let addr = start_server(Some(auth_provider), policy, default_settings(), None).await;
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());

    let info = client
        .execute(
            "CREATE MATERIALIZED VIEW ddl_gate_test WITH (\
               extract_query = $$SELECT 1 as x$$, \
               count_src_query = $$SELECT 0 as count$$, \
               merge_partitions_query = $$SELECT * FROM {source}$$, \
               update_group = 9000, \
               time_column = 'x'\
             )"
            .to_string(),
            None,
        )
        .await
        .expect("get_flight_info_statement never plans or executes the statement");
    let ticket = info.endpoint[0].ticket.clone().expect("ticket");
    let result = client.do_get(ticket).await;

    assert_eq!(
        expect_status_code(result.map(|_| ())),
        Code::PermissionDenied,
        "a non-admin caller must be rejected by the view DDL admin gate"
    );
}

// ---------------------------------------------------------------------------
// Admission: a query cancelled while queued
// ---------------------------------------------------------------------------

fn collect_audit_records(sink: &InMemorySink) -> Vec<serde_json::Value> {
    collect_logs(sink)
        .into_iter()
        .filter(|log| log.msg.starts_with("{\"query_id\""))
        .filter_map(|log| serde_json::from_str(&log.msg).ok())
        .collect()
}

/// The held query must outlast the test: a `SELECT 1` would finish sending inside the HTTP/2
/// flow-control window and release its permit at once, so nothing would ever queue.
#[tokio::test]
#[serial]
async fn query_cancelled_while_queued_is_audited_and_leaks_no_budget() {
    let guard = init_in_memory_tracing();
    set_max_level(LevelFilter::Trace);

    let unit = 1 << 20;
    let scheduler = Arc::new(AdmissionScheduler::new(AdmissionConfig {
        budget: unit,
        min_cost: unit,
        identity_cap: unit,
    }));
    let addr = start_server(
        Some(api_key_provider("test", "secret")),
        Arc::new(EveryReadPolicy),
        default_settings(),
        Some(scheduler.clone()),
    )
    .await;

    let mut holder = connect(addr).await;
    holder.set_token("secret".to_string());
    let info = holder
        .execute(
            "SELECT * FROM generate_series(1, 100000000)".to_string(),
            None,
        )
        .await
        .expect("planning the held query");
    let mut held_stream = holder
        .do_get(info.endpoint[0].ticket.clone().expect("ticket"))
        .await
        .expect("admitting the held query");
    held_stream
        .try_next()
        .await
        .expect("reading the first batch")
        .expect("a first batch");

    let waiter = tokio::spawn(async move {
        let mut client = connect(addr).await;
        client.set_token("secret".to_string());
        let info = client
            .execute("SELECT 1".to_string(), None)
            .await
            .expect("planning the queued query");
        client
            .do_get(info.endpoint[0].ticket.clone().expect("ticket"))
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while scheduler.queued_count() != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the second query should queue behind the held one");
    waiter.abort();

    let incomplete = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let records: Vec<_> = collect_audit_records(&guard.sink)
                .into_iter()
                .filter(|r| r["status"] == "incomplete")
                .collect();
            if !records.is_empty() {
                return records;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the cancelled query should be audited");
    assert_eq!(incomplete.len(), 1);
    assert!(incomplete[0]["queue_wait_ms"].is_number());
    assert_eq!(scheduler.queued_count(), 0);

    drop(held_stream);
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());
    let info = client
        .execute("SELECT 1".to_string(), None)
        .await
        .expect("planning the third query");
    let mut stream = tokio::time::timeout(
        Duration::from_secs(10),
        client.do_get(info.endpoint[0].ticket.clone().expect("ticket")),
    )
    .await
    .expect("the third query must be admitted once the held stream is dropped")
    .expect("do_get");
    stream.try_next().await.expect("reading the third query");
}

#[tokio::test]
#[serial]
async fn drained_query_audit_records_output_bytes_and_messages() {
    let guard = init_in_memory_tracing();
    set_max_level(LevelFilter::Trace);

    let addr = start_server(
        Some(api_key_provider("test", "secret")),
        Arc::new(EveryReadPolicy),
        default_settings(),
        None,
    )
    .await;
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());
    let info = client
        .execute("SELECT 1".to_string(), None)
        .await
        .expect("planning");
    let mut stream = client
        .do_get(info.endpoint[0].ticket.clone().expect("ticket"))
        .await
        .expect("do_get");
    while stream.try_next().await.expect("draining").is_some() {}

    let ok = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let records: Vec<_> = collect_audit_records(&guard.sink)
                .into_iter()
                .filter(|r| r["status"] == "ok")
                .collect();
            if let Some(record) = records.into_iter().next() {
                return record;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the drained query should be audited");
    assert!(ok["output_bytes"].as_u64().expect("output_bytes") > 0);
    assert!(ok["output_messages"].as_u64().expect("output_messages") >= 2);
}

/// The exact first query the micromegas-query skill issues, against a server with stored notes.
#[tokio::test]
#[serial]
async fn deployment_notes_are_served_on_execute_and_prepare() {
    let settings = SettingsSource::with_overrides(
        EnvFallbacks {
            isolation: Arc::new(IsolationConfig::default()),
            self_service: SelfServiceSettings::default(),
            retention_days: 90,
            parquet_row_group_flush_mb: 100,
        },
        DbOverrides {
            deployment_notes: Some(Arc::from("prefer the errors view")),
            ..DbOverrides::default()
        },
    );
    let addr = start_server(
        Some(api_key_provider("test", "secret")),
        Arc::new(EveryReadPolicy),
        settings,
        None,
    )
    .await;
    let mut client = connect(addr).await;
    client.set_token("secret".to_string());

    client
        .prepare("SELECT * FROM deployment_notes()".to_string(), None)
        .await
        .expect("prepare deployment_notes()");

    let sql = "SELECT 'notes' AS kind, body AS text FROM deployment_notes() \
               UNION ALL SELECT 'view_set', view_set_name FROM list_view_sets() \
               ORDER BY kind LIMIT 101";
    let info = client
        .execute(sql.to_string(), None)
        .await
        .expect("execute");
    let ticket = info.endpoint[0].ticket.clone().expect("ticket");
    let stream = client.do_get(ticket).await.expect("do_get");
    let batches: Vec<RecordBatch> = stream.try_collect().await.expect("collect");
    let mut rows: Vec<(String, String)> = Vec::new();
    for batch in &batches {
        let kinds =
            datafusion::arrow::compute::cast(batch.column(0), &DataType::Utf8).expect("cast kind");
        let texts =
            datafusion::arrow::compute::cast(batch.column(1), &DataType::Utf8).expect("cast text");
        let kinds = kinds.as_string::<i32>();
        let texts = texts.as_string::<i32>();
        for i in 0..batch.num_rows() {
            rows.push((kinds.value(i).to_string(), texts.value(i).to_string()));
        }
    }
    assert_eq!(
        rows[0],
        ("notes".to_string(), "prefer the errors view".to_string())
    );
    assert!(rows.len() > 1);
    assert!(rows[1..].iter().all(|(kind, _)| kind == "view_set"));
}
