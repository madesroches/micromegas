use super::audience_guard::{
    AudienceIndex, DEFAULT_AUDIENCE_CACHE_ENTRIES, DEFAULT_AUDIENCE_CACHE_TTL,
};
use super::datafusion_config::{DataFusionConfigSource, NoDataFusionOverrides};
use super::metadata_cache::MetadataCache;
use super::migration::migrate_lakehouse;
use super::query_deny_list::QueryDenyList;
use super::reader_factory::ReaderFactory;
use super::runtime::make_runtime_env;
use super::write_partition::{DefaultPartitionWriteConfig, PartitionWriteConfigSource};
use crate::audience::default_audience_from_env;
use anyhow::Context;
use anyhow::Result;
use datafusion::execution::runtime_env::RuntimeEnv;
use datafusion::prelude::SessionConfig;
use micromegas_ingestion::data_lake_config::DataLakeConfig;
use micromegas_ingestion::data_lake_connection::{
    DataLakeConnection, WritablePolicy, connect_to_data_lake,
};
use micromegas_tracing::prelude::*;
use std::sync::Arc;

/// Default metadata cache size in MB
const DEFAULT_METADATA_CACHE_SIZE_MB: u64 = 50;

/// Bundles all runtime resources needed for lakehouse query execution.
///
/// This struct holds the data lake connection, metadata cache, and DataFusion runtime,
/// providing a single context object that can be passed through the query path. Parquet
/// byte-range caching is handled by the in-process L1 cache wrapped around the reader
/// factory's object store (see `object_cache::l1_wrap`), not by this struct.
#[derive(Clone)]
pub struct LakehouseContext {
    lake: Arc<DataLakeConnection>,
    metadata_cache: Arc<MetadataCache>,
    runtime: Arc<RuntimeEnv>,
    reader_factory: Arc<ReaderFactory>,
    /// The call-level guard -- resolves *any telemetry id -> its
    /// owning process's audience* from Postgres, size- and TTL-bounded. Fixed shape, no
    /// operational knob (see [`DEFAULT_AUDIENCE_CACHE_ENTRIES`]'s doc comment for why).
    audience_index: Arc<AudienceIndex>,
    /// Admin-managed query deny list. The refresh task that
    /// keeps its snapshot warm is spawned only by the FlightSQL server builder -- every other
    /// holder of a `LakehouseContext` (maintenance daemon, tests) keeps an empty snapshot and
    /// `check` never denies anything.
    query_denials: Arc<QueryDenyList>,
    /// The audience a never-stamped process is read as (`MICROMEGAS_DEFAULT_AUDIENCE`).
    /// Resolved once here and handed to all three sites that read an audience out of Postgres --
    /// `BlocksView`'s `data_sql`, `metadata::find_process`, and [`AudienceIndex`]'s
    /// `owner_query_sql` -- so one process can never resolve two different defaults depending on
    /// which path reached it. It lives here rather than on `IsolationConfig` because the
    /// maintenance daemon needs it and never builds one of those.
    default_audience: Arc<str>,
    /// Where every session built from this context gets its DataFusion config overrides.
    /// Per-service (query vs. maintenance), so it lives on the context each service holds.
    datafusion_config: Arc<dyn DataFusionConfigSource>,
    partition_write_config: Arc<dyn PartitionWriteConfigSource>,
}

impl LakehouseContext {
    /// Builds a lakehouse context from an already-connected `DataLakeConnection`.
    ///
    /// Runs `migrate_lakehouse` on the supplied connection (idempotent) and
    /// creates the DataFusion runtime.  The caller is responsible for running
    /// `migrate_db` (ingestion schema) before this if both migrations are needed
    /// — the monolith does this via `connect_to_remote_data_lake`.
    pub async fn from_connection(lake: Arc<DataLakeConnection>) -> Result<Arc<Self>> {
        migrate_lakehouse(lake.db_pool.clone())
            .await
            .with_context(|| "migrate_lakehouse")?;
        let runtime = Arc::new(make_runtime_env()?);
        Ok(Arc::new(Self::new(lake, runtime)?))
    }

    /// Reads MICROMEGAS_SQL_CONNECTION_STRING and MICROMEGAS_OBJECT_STORE_URI,
    /// connects to the data lake under `policy` with a database pool of at most
    /// `max_connections`, runs lakehouse migrations, and creates the runtime environment.
    pub async fn from_env(policy: WritablePolicy, max_connections: u32) -> Result<Arc<Self>> {
        let cfg = DataLakeConfig::from_env()?;
        let data_lake = Arc::new(
            connect_to_data_lake(
                policy,
                &cfg.sql_connection_string,
                &cfg.object_store_uri,
                max_connections,
            )
            .await?,
        );
        migrate_lakehouse(data_lake.db_pool.clone())
            .await
            .with_context(|| "migrate_lakehouse")?;
        let runtime = Arc::new(make_runtime_env()?);
        Ok(Arc::new(Self::new(data_lake, runtime)?))
    }

    /// Creates a new lakehouse context with a default-sized metadata cache.
    ///
    /// Fails if `MICROMEGAS_DEFAULT_AUDIENCE` is set to a malformed value -- every caller is a
    /// startup path, so a typo in that knob stops the role rather than silently relabelling
    /// legacy data (see [`default_audience_from_env`]).
    pub fn new(lake: Arc<DataLakeConnection>, runtime: Arc<RuntimeEnv>) -> Result<Self> {
        let metadata_cache_mb = match std::env::var("MICROMEGAS_METADATA_CACHE_MB") {
            Ok(s) => s.parse::<u64>().unwrap_or_else(|_| {
                warn!(
                    "Invalid MICROMEGAS_METADATA_CACHE_MB value '{s}', using default {DEFAULT_METADATA_CACHE_SIZE_MB} MB"
                );
                DEFAULT_METADATA_CACHE_SIZE_MB
            }),
            Err(_) => DEFAULT_METADATA_CACHE_SIZE_MB,
        };

        let metadata_cache = Arc::new(MetadataCache::new(metadata_cache_mb * 1024 * 1024));
        let default_audience: Arc<str> = Arc::from(default_audience_from_env()?.as_str());

        let reader_factory = Arc::new(ReaderFactory::new(
            micromegas_object_cache::l1_wrap(lake.blob_storage.inner(), "lakehouse"),
            metadata_cache.clone(),
        ));
        let audience_index = Arc::new(AudienceIndex::new(
            lake.db_pool.clone(),
            DEFAULT_AUDIENCE_CACHE_ENTRIES,
            DEFAULT_AUDIENCE_CACHE_TTL,
            default_audience.clone(),
        ));
        let query_denials = Arc::new(QueryDenyList::new(lake.db_pool.clone()));
        Ok(Self {
            lake,
            metadata_cache,
            runtime,
            reader_factory,
            audience_index,
            query_denials,
            default_audience,
            datafusion_config: Arc::new(NoDataFusionOverrides),
            partition_write_config: Arc::new(DefaultPartitionWriteConfig),
        })
    }

    /// Creates a new lakehouse context with a custom metadata cache.
    ///
    /// Takes `default_audience` rather than re-reading the environment: a context built this way
    /// must resolve the same default as the one it is derived from (see the field's doc comment).
    pub fn with_caches(
        lake: Arc<DataLakeConnection>,
        runtime: Arc<RuntimeEnv>,
        metadata_cache: Arc<MetadataCache>,
        default_audience: Arc<str>,
    ) -> Self {
        let reader_factory = Arc::new(ReaderFactory::new(
            micromegas_object_cache::l1_wrap(lake.blob_storage.inner(), "lakehouse"),
            metadata_cache.clone(),
        ));
        let audience_index = Arc::new(AudienceIndex::new(
            lake.db_pool.clone(),
            DEFAULT_AUDIENCE_CACHE_ENTRIES,
            DEFAULT_AUDIENCE_CACHE_TTL,
            default_audience.clone(),
        ));
        let query_denials = Arc::new(QueryDenyList::new(lake.db_pool.clone()));
        Self {
            lake,
            metadata_cache,
            runtime,
            reader_factory,
            audience_index,
            query_denials,
            default_audience,
            datafusion_config: Arc::new(NoDataFusionOverrides),
            partition_write_config: Arc::new(DefaultPartitionWriteConfig),
        }
    }

    /// Returns the audience a never-stamped process is read as
    /// (`MICROMEGAS_DEFAULT_AUDIENCE`).
    pub fn default_audience(&self) -> Arc<str> {
        self.default_audience.clone()
    }

    /// Returns the data lake connection.
    pub fn lake(&self) -> &Arc<DataLakeConnection> {
        &self.lake
    }

    /// Returns the metadata cache.
    pub fn metadata_cache(&self) -> &Arc<MetadataCache> {
        &self.metadata_cache
    }

    /// Returns the DataFusion runtime environment.
    pub fn runtime(&self) -> &Arc<RuntimeEnv> {
        &self.runtime
    }

    /// Clones this context with `runtime` swapped, sharing the metadata cache and reader
    /// factory. Deliberately a struct-update clone rather than a call to `new()`/
    /// `with_caches()` — those rebuild the `MetadataCache` and `ReaderFactory`, which would
    /// throw away the shared metadata cache per query.
    pub fn with_runtime(&self, runtime: Arc<RuntimeEnv>) -> Arc<Self> {
        Arc::new(Self {
            runtime,
            ..self.clone()
        })
    }

    /// Clones this context with a different DataFusion config source, sharing caches and the
    /// reader factory like [`Self::with_runtime`]. Lets the monolith's roles run different
    /// configs off one context.
    pub fn with_datafusion_config(&self, source: Arc<dyn DataFusionConfigSource>) -> Arc<Self> {
        Arc::new(Self {
            datafusion_config: source,
            ..self.clone()
        })
    }

    /// Clones this context with a different partition write config source, sharing caches and
    /// the reader factory like [`Self::with_runtime`].
    pub fn with_partition_write_config(
        &self,
        source: Arc<dyn PartitionWriteConfigSource>,
    ) -> Arc<Self> {
        Arc::new(Self {
            partition_write_config: source,
            ..self.clone()
        })
    }

    /// The parquet row-group flush threshold for a partition written now. Fails if the source
    /// cannot be resolved, like [`Self::session_config`].
    pub async fn row_group_flush_bytes(&self) -> Result<usize> {
        self.partition_write_config.row_group_flush_bytes().await
    }

    /// The base `SessionConfig` for every session: DataFusion's defaults plus this context's
    /// overrides. Fails if the source cannot be resolved, so a misconfigured deployment does
    /// not silently run on defaults.
    pub async fn session_config(&self) -> Result<SessionConfig> {
        let overrides = self.datafusion_config.overrides().await?;
        let mut config = SessionConfig::default();
        overrides.apply(config.options_mut())?;
        Ok(config)
    }

    /// Returns the shared `ReaderFactory`.
    pub fn reader_factory(&self) -> &Arc<ReaderFactory> {
        &self.reader_factory
    }

    /// Returns the shared call-level-guard audience index.
    pub fn audience_index(&self) -> &Arc<AudienceIndex> {
        &self.audience_index
    }

    /// Returns the shared query deny list.
    pub fn query_denials(&self) -> &Arc<QueryDenyList> {
        &self.query_denials
    }
}

impl std::fmt::Debug for LakehouseContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LakehouseContext")
            .field("metadata_cache", &self.metadata_cache)
            .finish()
    }
}
