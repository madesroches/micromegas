use crate::data_lake_connection::DataLakeConnection;
use crate::data_lake_connection::make_cache;
use crate::data_lake_connection::read_write_pool_options;
use crate::sql_migration::LATEST_DATA_LAKE_SCHEMA_VERSION;
use crate::sql_migration::execute_migration;
use crate::sql_migration::read_data_lake_schema_version;
use anyhow::{Context, Result};
use micromegas_object_cache::prefetch::{ObjectPrefetch, PrefixPrefetch};
use micromegas_telemetry::blob_storage::BlobStorage;
use micromegas_tracing::prelude::*;
use std::sync::Arc;

/// Acquires a lock on the database to prevent concurrent migrations.
pub async fn acquire_lock(tr: &mut sqlx::Transaction<'_, sqlx::Postgres>, key: i64) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(key)
        .execute(&mut **tr)
        .await?;
    Ok(())
}

/// Migrates the database to the latest schema version.
pub async fn migrate_db(pool: sqlx::Pool<sqlx::Postgres>) -> Result<()> {
    let mut tr = pool.begin().await?;
    let mut current_version = read_data_lake_schema_version(&mut tr).await;
    drop(tr);
    info!("current data lake schema: {}", current_version);
    if current_version != LATEST_DATA_LAKE_SCHEMA_VERSION {
        let mut tr = pool.begin().await?;
        acquire_lock(&mut tr, 0).await?;
        current_version = read_data_lake_schema_version(&mut pool.begin().await?).await;
        if LATEST_DATA_LAKE_SCHEMA_VERSION == current_version {
            return Ok(());
        }
        if let Err(e) = execute_migration(pool.clone()).await {
            error!("Error migrating database: {}", e);
            return Err(e);
        }
        current_version = read_data_lake_schema_version(&mut tr).await;
    }
    assert_eq!(current_version, LATEST_DATA_LAKE_SCHEMA_VERSION);
    Ok(())
}

/// Connects to the remote data lake, migrating the database if necessary.
pub async fn connect_to_remote_data_lake(
    db_uri: &str,
    object_store_url: &str,
    max_connections: u32,
) -> Result<DataLakeConnection> {
    info!("connecting to blob storage");
    let (raw_store, root) = BlobStorage::parse_url_opts(object_store_url)
        .with_context(|| "connecting to blob storage")?;
    let (layered, prefetch_client) = make_cache(raw_store);
    let blob_storage = Arc::new(BlobStorage::new(layered, root.clone()));
    let prefetch =
        prefetch_client.map(|p| Arc::new(PrefixPrefetch::new(p, root)) as Arc<dyn ObjectPrefetch>);
    let pool = read_write_pool_options()
        .max_connections(max_connections)
        .connect(db_uri)
        .await
        .with_context(|| String::from("Connecting to telemetry database"))?;
    migrate_db(pool.clone()).await?;
    Ok(DataLakeConnection::new_with_prefetch(
        pool,
        blob_storage,
        prefetch,
    ))
}
