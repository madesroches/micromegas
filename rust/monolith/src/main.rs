//! Single-process deployment of all Micromegas roles.
//!
//! Runs ingestion, FlightSQL, maintenance, and web in one tokio runtime
//! sharing a single data-lake connection, cache, and SIGTERM fanout.
//!
//! Env variables (in addition to role-specific vars):
//!  - `MICROMEGAS_SQL_CONNECTION_STRING`      — shared data-lake Postgres
//!  - `MICROMEGAS_OBJECT_STORE_URI`           — shared object store
//!  - `MICROMEGAS_APP_SQL_CONNECTION_STRING`  — web-app Postgres
//!  - `MICROMEGAS_WEB_CORS_ORIGIN`            — required by web role
//!  - `MICROMEGAS_BASE_PATH`                  — required by web role (e.g. `/`)
//!  - `MICROMEGAS_MONOLITH_ROLES`             — comma-separated role list (default `all`)
//!  - `MICROMEGAS_OBJECT_CACHE_URL`           — optional external object-cache server; the monolith always runs its own in-process L1 `RangeCache`, and additionally routes reads and write-time warming through this L2 server if set (with the API key below)
//!  - `MICROMEGAS_OBJECT_CACHE_API_KEY`       — optional; required alongside the URL above, else the cache is bypassed

#[cfg(not(target_os = "windows"))]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
micromegas::declare_jemalloc_conf!();

use analytics_web_srv::app_db;
use analytics_web_srv::web_server::{WebCliArgs, WebServerConfig, run_web_server};
use anyhow::{Context, Result};
use clap::Parser;
use micromegas::analytics::lakehouse::lakehouse_context::LakehouseContext;
use micromegas::analytics::lakehouse::static_tables_configurator::StaticTablesConfigurator;
use micromegas::analytics::lakehouse::view_definition_store::PgViewDefinitionStore;
use micromegas::analytics::lakehouse::view_factory::default_view_factory;
use micromegas::analytics::lakehouse::view_registry::ViewRegistry;
use micromegas::auth::db_api_key::{ApiKeyTable, dedicated_key_store_pool};
use micromegas::auth::db_audience_grants::{DbAudienceGrantsConfig, DbAudienceGrantsSource};
use micromegas::auth::default_provider::ProviderBuilder;
use micromegas::auth::policy::{AudienceReadPolicy, ReadPolicy};
use micromegas::config::local_connect_addr;
use micromegas::ingestion::data_lake_config::DataLakeConfig;
use micromegas::ingestion::data_lake_connection::{db_max_connections, read_write_pool_options};
use micromegas::ingestion::remote_data_lake::connect_to_remote_data_lake;
use micromegas::ingestion::sql_migration::warn_if_data_lake_schema_stale;
use micromegas::micromegas_main;
use micromegas::servers::flight_sql_server::FlightSqlServer;
use micromegas::servers::ingestion::serve_ingestion;
use micromegas::servers::maintenance::daemon;
use micromegas::servers::shutdown::{ShutdownFanout, wait_for_sigterm};
use micromegas::settings::{EnvFallbacks, SettingsSource, settings_cache_ttl};
use micromegas::tracing::prelude::*;
use std::collections::HashSet;
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;

// ---------------------------------------------------------------------------
// Role parsing
// ---------------------------------------------------------------------------

const ROLE_INGESTION: &str = "ingestion";
const ROLE_FLIGHTSQL: &str = "flightsql";
const ROLE_MAINTENANCE: &str = "maintenance";
const ROLE_WEB: &str = "web";
const ALL_ROLES: &[&str] = &[ROLE_INGESTION, ROLE_FLIGHTSQL, ROLE_MAINTENANCE, ROLE_WEB];

struct Roles {
    ingestion: bool,
    flightsql: bool,
    maintenance: bool,
    web: bool,
}

impl Roles {
    fn parse(spec: &str) -> Result<Self> {
        let normalized = spec.trim().to_lowercase();
        let set: HashSet<&str> = if normalized == "all" {
            ALL_ROLES.iter().copied().collect()
        } else {
            normalized
                .split(',')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect::<HashSet<_>>()
                .into_iter()
                .map(|s| {
                    if ALL_ROLES.contains(&s) {
                        Ok(s)
                    } else {
                        anyhow::bail!("Unknown role '{s}'. Valid roles: {}", ALL_ROLES.join(", "))
                    }
                })
                .collect::<Result<HashSet<_>>>()?
        };

        if set.is_empty() {
            anyhow::bail!("At least one role must be specified");
        }

        Ok(Self {
            ingestion: set.contains(ROLE_INGESTION),
            flightsql: set.contains(ROLE_FLIGHTSQL),
            maintenance: set.contains(ROLE_MAINTENANCE),
            web: set.contains(ROLE_WEB),
        })
    }

    fn needs_lakehouse(&self) -> bool {
        self.ingestion || self.flightsql || self.maintenance
    }
}

impl fmt::Display for Roles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut active = vec![];
        if self.ingestion {
            active.push(ROLE_INGESTION);
        }
        if self.flightsql {
            active.push(ROLE_FLIGHTSQL);
        }
        if self.maintenance {
            active.push(ROLE_MAINTENANCE);
        }
        if self.web {
            active.push(ROLE_WEB);
        }
        write!(f, "{}", active.join(", "))
    }
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Parser, Debug)]
#[clap(name = "Micromegas Monolith")]
#[clap(
    about = "Single-process deployment of all Micromegas roles",
    version,
    author
)]
struct Cli {
    /// Roles to enable: comma-separated list of ingestion,flightsql,maintenance,web or "all"
    #[clap(long, env = "MICROMEGAS_MONOLITH_ROLES", default_value = "all")]
    roles: String,

    #[command(flatten)]
    ingestion: micromegas::config::IngestionListenArgs,

    #[command(flatten)]
    flightsql: micromegas::config::FlightSqlListenArgs,

    #[command(flatten)]
    web: micromegas::config::WebListenArgs,

    /// Frontend build directory (web role)
    #[clap(long, default_value = "/app/frontend")]
    frontend_dir: String,

    /// Disable authentication for all roles (development only)
    #[clap(long)]
    disable_auth: bool,

    /// Disable authentication for the ingestion role only (useful when web uses OIDC)
    #[clap(long)]
    disable_ingestion_auth: bool,

    /// Opt out of auto-seeding the local FlightSQL data source in the web app DB
    #[clap(long)]
    no_seed_data_source: bool,

    /// Deprecated: store the `retention_days` setting in the database instead. Fallback for it (maintenance role) when no value is stored: raw payloads and
    /// partitions older than this many days are deleted. Per-stream-tag overrides can change it.
    #[clap(
        long,
        env = "MICROMEGAS_RETENTION_DAYS",
        value_parser = clap::value_parser!(u32).range(1..=micromegas::analytics::delete::MAX_RETENTION_DAYS as i64)
    )]
    retention_days: Option<u32>,

    #[command(flatten)]
    common: micromegas::config::CommonServerArgs,
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[micromegas_main(interop_max_level = "info", max_level_override = "debug")]
async fn main() -> Result<()> {
    let args = Cli::parse();
    let roles = Roles::parse(&args.roles)?;
    let grace = args.common.grace();

    info!("Starting micromegas-monolith with roles: {roles}");

    // Build shared data lake for lake-backed roles
    let lakehouse: Option<Arc<LakehouseContext>> = if roles.needs_lakehouse() {
        let cfg = DataLakeConfig::from_env()?;
        info!("Connecting to data lake (migrate_db + migrate_lakehouse)");
        let lake = connect_to_remote_data_lake(
            &cfg.sql_connection_string,
            &cfg.object_store_uri,
            db_max_connections(32),
        )
        .await
        .with_context(|| "connecting to data lake")?;
        let lh = LakehouseContext::from_connection(Arc::new(lake))
            .await
            .with_context(|| "building LakehouseContext")?;
        Some(lh)
    } else {
        None
    };

    // Taken while `lakehouse` is still borrowed, before the role join_set spawns
    // below — each dedicated key-store pool is built from this shared lake pool's
    // pool options, not a clone of the lake pool itself (see
    // `db_api_key::dedicated_key_store_pool`).
    let lake_pool = lakehouse.as_ref().map(|lh| lh.lake().db_pool.clone());

    // Role-scoped auth providers (ingestion = machine-to-machine, analytics = human/tooling)
    let ingestion_auth = if roles.ingestion && !args.disable_auth && !args.disable_ingestion_auth {
        let pool = lake_pool
            .clone()
            .expect("lakehouse must be Some when ingestion role is enabled");
        let key_store_pool = dedicated_key_store_pool(&pool);
        match ProviderBuilder::new("MICROMEGAS_INGESTION")
            .with_db_key_store(key_store_pool, ApiKeyTable::Ingestion)
            .build()
            .await?
        {
            Some(p) => Some(p),
            None => {
                anyhow::bail!(
                    "Ingestion auth required but no providers configured. \
                     Set MICROMEGAS_INGESTION_OIDC_CONFIG, MICROMEGAS_OIDC_CONFIG, populate the \
                     ingestion_api_keys DB table, or --disable-auth"
                );
            }
        }
    } else {
        None
    };

    let analytics_auth = if roles.flightsql && !args.disable_auth {
        let pool = lake_pool
            .clone()
            .expect("lakehouse must be Some when flightsql role is enabled");
        let key_store_pool = dedicated_key_store_pool(&pool);
        let group_store_pool = dedicated_key_store_pool(&pool);
        match ProviderBuilder::new("MICROMEGAS_ANALYTICS")
            .with_db_key_store(key_store_pool, ApiKeyTable::Analytics)
            .with_group_store(group_store_pool)
            .build()
            .await?
        {
            Some(p) => Some(p),
            None => {
                anyhow::bail!(
                    "Analytics auth required but no providers configured. \
                     Set MICROMEGAS_ANALYTICS_OIDC_CONFIG, MICROMEGAS_OIDC_CONFIG, populate the \
                     analytics_api_keys DB table, or --disable-auth. \
                     To also disable analytics auth, pass `--disable-auth` instead of `--disable-ingestion-auth`."
                );
            }
        }
    } else {
        None
    };

    // The DB-store snapshot below is the whole read-axis source: a real caller's resolved scope
    // is `{public}` once the seeded `('public', 'read', '*')` row (schema v9) has migrated in --
    // `public` has no built-in read grant of its own -- filtered by `OwnershipRewrite` directly
    // on the physical `audience` column: a credential with no bound audience is stamped with the
    // resolved `MICROMEGAS_DEFAULT_AUDIENCE` (default `public`) explicitly at write time; only a
    // legacy row registered before its ingestion binary reached schema v8 still resolves that on
    // read -- admin replication hard-fails on a missing `audience` column, so there is no
    // separate query-time unstamped fallback to configure here either way.
    let analytics_read_policy = if roles.flightsql && !args.disable_auth {
        // One shared snapshot cache for this process, built from its own dedicated pool via
        // the same `dedicated_key_store_pool` convention `analytics_auth` above already uses.
        // The cache TTL is the flat, unprefixed `MICROMEGAS_AUTH_CACHE_TTL_SECONDS`; the
        // `"MICROMEGAS_ANALYTICS"` prefix below is passed only for call-site symmetry --
        // `from_env_with_prefix` never actually consults it.
        let pool = lake_pool
            .clone()
            .expect("lakehouse must be Some when flightsql role is enabled");
        // `connect_to_remote_data_lake` above already migrated this same pool to
        // `LATEST_DATA_LAKE_SCHEMA_VERSION` before this point is ever reached, so this never
        // actually fires here -- kept for parity with the other site that builds this same
        // store (`FlightSqlServer`'s `use_default_auth`/injected-provider branches), which does
        // not get that guarantee.
        warn_if_data_lake_schema_stale(&pool).await;
        let audience_grants_pool = dedicated_key_store_pool(&pool);
        let audience_grants_config =
            DbAudienceGrantsConfig::from_env_with_prefix("MICROMEGAS_ANALYTICS");
        let audience_grants_store = Arc::new(DbAudienceGrantsSource::new(
            audience_grants_pool,
            Duration::from_secs(audience_grants_config.cache_ttl_secs),
        ));
        Some(
            Arc::new(AudienceReadPolicy::default().with_store(audience_grants_store))
                as Arc<dyn ReadPolicy>,
        )
    } else {
        None
    };

    // One SIGTERM drives all roles
    let fanout = ShutdownFanout::new(wait_for_sigterm());

    let mut join_set: JoinSet<Result<()>> = JoinSet::new();

    // ── Ingestion ──────────────────────────────────────────────────────────
    if roles.ingestion {
        let lake = lakehouse
            .as_ref()
            .expect("lakehouse must be Some when ingestion role is enabled")
            .lake()
            .as_ref()
            .clone();
        let shutdown = fanout.subscribe();
        let listen_addr = args.ingestion.ingestion_listen_addr;
        let grace_c = grace;
        let auth = ingestion_auth;
        join_set.spawn(
            async move { serve_ingestion(listen_addr, lake, auth, shutdown, grace_c).await },
        );
    }

    // ── FlightSQL ──────────────────────────────────────────────────────────
    if roles.flightsql {
        let lh = lakehouse
            .as_ref()
            .expect("lakehouse must be Some when flightsql role is enabled")
            .clone();
        let shutdown = fanout.subscribe();
        let grace_c = grace;
        let listen_addr = args.flightsql.flightsql_listen_addr;
        let auth = analytics_auth;
        let read_policy = analytics_read_policy;
        join_set.spawn(async move {
            let mut builder = FlightSqlServer::builder()
                .with_lakehouse(lh)
                .with_listen_addr(listen_addr)
                .with_shutdown(shutdown)
                .with_shutdown_grace(grace_c);
            if let Some(provider) = auth {
                builder = builder.with_auth_provider(provider);
            }
            if let Some(policy) = read_policy {
                builder = builder.with_read_policy(policy);
            }
            builder.build_and_serve().await
        });
    }

    // ── Maintenance ────────────────────────────────────────────────────────
    if roles.maintenance {
        let lh = lakehouse
            .as_ref()
            .expect("lakehouse must be Some when maintenance role is enabled")
            .clone();
        let shutdown = fanout.subscribe();
        let grace_c = grace;
        let settings = Arc::new(SettingsSource::new(
            EnvFallbacks::from_env()?.with_deprecated_retention_days(args.retention_days),
            lh.lake().db_pool.clone(),
            settings_cache_ttl(),
        ));
        // The FlightSQL server already warns when it runs with auth; warning again here would
        // repeat every line.
        let warn_on_shadowed_env = !(roles.flightsql && !args.disable_auth);
        join_set.spawn(async move {
            if warn_on_shadowed_env {
                settings.warn_on_shadowed_env().await;
            }
            let base_view_factory = default_view_factory(
                lh.runtime().clone(),
                lh.lake().clone(),
                lh.default_audience(),
            )
            .await?;
            // Resolves the same `MICROMEGAS_STATIC_TABLES_URL` the FlightSQL builder uses,
            // instead of a no-op configurator: a DDL-defined view reading a static table must
            // build the same way in both services.
            let session_configurator = StaticTablesConfigurator::from_env(
                "MICROMEGAS_STATIC_TABLES_URL",
                lh.runtime().clone(),
            )
            .await?;
            let view_registry = Arc::new(ViewRegistry::new(
                Arc::new(base_view_factory),
                Arc::new(PgViewDefinitionStore::new(lh.lake().db_pool.clone())),
                lh.runtime().clone(),
                lh.lake().clone(),
                session_configurator,
            ));
            daemon(lh, view_registry, settings, shutdown, grace_c).await
        });
    }

    // ── Web ────────────────────────────────────────────────────────────────
    if roles.web {
        let web_config = WebServerConfig::from_cli_and_env(WebCliArgs {
            listen_addr: args.web.resolve()?,
            frontend_dir: args.frontend_dir.clone(),
            disable_auth: args.disable_auth,
        })?;

        // Auto-seed the local FlightSQL data source when web + flightsql are both enabled
        if roles.flightsql
            && !args.no_seed_data_source
            && let Err(e) = seed_local_data_source(
                &web_config.app_db_string,
                args.flightsql.flightsql_listen_addr,
            )
            .await
        {
            warn!("Failed to seed local FlightSQL data source: {e}");
        }

        let shutdown = fanout.subscribe();
        let grace_c = grace;

        join_set.spawn(async move { run_web_server(web_config, shutdown, grace_c).await });
    }

    // Wait for all roles; fail-fast on first error
    while let Some(result) = join_set.join_next().await {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                error!("Role failed: {e:#}");
                join_set.abort_all();
                return Err(e);
            }
            Err(join_err) => {
                error!("Role task panicked: {join_err}");
                join_set.abort_all();
                anyhow::bail!("Role task panicked: {join_err}");
            }
        }
    }

    info!("All roles shut down cleanly");
    Ok(())
}

// ---------------------------------------------------------------------------
// Default data-source seeding
// ---------------------------------------------------------------------------

/// Idempotent first-run seed: insert a "local" FlightSQL data source pointing
/// at the in-process loopback listener when the app DB has no data sources.
async fn seed_local_data_source(app_db_string: &str, flightsql_addr: SocketAddr) -> Result<()> {
    let url = format!("http://{}", local_connect_addr(flightsql_addr));
    let pool = read_write_pool_options()
        .connect(app_db_string)
        .await
        .with_context(|| "seed_local_data_source: connecting to app DB")?;
    // Ensure the schema exists before querying (idempotent)
    app_db::execute_migration(pool.clone()).await?;

    let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM data_sources")
        .fetch_one(&pool)
        .await?;

    if count == 0 {
        sqlx::query(
            "INSERT INTO data_sources (name, config, is_default, created_by, updated_by) \
             VALUES ('local', $1, TRUE, 'monolith', 'monolith')",
        )
        .bind(serde_json::json!({"url": url}))
        .execute(&pool)
        .await?;
        info!("Seeded local FlightSQL data source pointing at {url}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }
}
