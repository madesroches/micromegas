use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use datafusion::arrow::array::{
    BinaryArray, GenericListArray, Int32Array, Int64Array, RecordBatch, StringArray,
    TimestampNanosecondArray,
};
use micromegas_telemetry::{
    property::Property, stream_info::StreamInfo, types::block::BlockMetadata,
};
use micromegas_tracing::prelude::*;
use micromegas_transit::{UserDefinedType, uuid_utils::parse_optional_uuid};
use sqlx::Row;
use std::sync::Arc;
use uuid::Uuid;

use crate::{
    arrow_properties::serialize_properties_to_jsonb,
    audience::coalesced_audience_column,
    dfext::{string_column_accessor::string_column_by_name, typed_column::typed_column_by_name},
    lakehouse::{
        lakehouse_context::LakehouseContext,
        partition_cache::LivePartitionProvider,
        query::{SessionRange, make_session_context},
        read_scope::CallerContext,
        session_configurator::NoOpSessionConfigurator,
        view_factory::ViewFactory,
    },
    properties::properties_column_accessor::properties_column_by_name,
    time::TimeRange,
};
/// Type alias for shared, pre-serialized JSONB data.
/// This represents JSONB properties that have been serialized once and can be reused.
pub type SharedJsonbSerialized = Arc<Vec<u8>>;

/// Analytics-optimized process metadata.
///
/// This struct is designed for analytics use cases where process properties need to be
/// efficiently serialized to JSONB format multiple times. Unlike `ProcessInfo`, which
/// uses `HashMap<String, String>` for properties, this struct stores pre-serialized
/// JSONB data to eliminate redundant serialization overhead.
#[derive(Debug, Clone)]
pub struct ProcessMetadata {
    // Core fields (same as ProcessInfo)
    pub process_id: uuid::Uuid,
    pub exe: String,
    pub username: String,
    pub realname: String,
    pub computer: String,
    pub distro: String,
    pub cpu_brand: String,
    pub tsc_frequency: i64,
    pub start_time: chrono::DateTime<chrono::Utc>,
    pub start_ticks: i64,
    pub parent_process_id: Option<uuid::Uuid>,
    pub properties: SharedJsonbSerialized,
    /// The owning process's own `audience` column -- always present, never empty. A process
    /// registered through the HTTP ingestion path always carries a real, non-NULL `audience`
    /// column now: a credential with no bound audience is stamped with the resolved deployment
    /// default explicitly. Only a legacy, pre-v8 row keeps a NULL column; every producer of
    /// this struct resolves that case to `MICROMEGAS_DEFAULT_AUDIENCE` before it gets here, so
    /// the `Option` stops at the database boundary either way. Appended last: a required field
    /// with no default, so the compiler enumerates every construction site.
    pub audience: Arc<str>,
}

/// Analytics-optimized stream metadata.
///
/// This struct is designed for analytics use cases where stream properties need to be
/// efficiently serialized to JSONB format multiple times. Unlike `StreamInfo`, which
/// uses `HashMap<String, String>` for properties, this struct stores pre-serialized
/// JSONB data to eliminate redundant serialization overhead.
#[derive(Debug, Clone)]
pub struct StreamMetadata {
    // Core fields (same as StreamInfo)
    pub process_id: Uuid,
    pub stream_id: Uuid,
    pub dependencies_metadata: Vec<UserDefinedType>,
    pub objects_metadata: Vec<UserDefinedType>,
    pub tags: Vec<String>,
    pub properties: SharedJsonbSerialized,
}

impl StreamMetadata {
    /// Creates StreamMetadata from StreamInfo by converting properties to JSONB format.
    pub fn from_stream_info(stream_info: &StreamInfo) -> Result<Self> {
        let properties = serialize_properties_to_jsonb(&stream_info.properties)
            .with_context(|| "serializing stream properties to JSONB")?;
        Ok(Self {
            process_id: stream_info.process_id,
            stream_id: stream_info.stream_id,
            dependencies_metadata: stream_info.dependencies_metadata.clone(),
            objects_metadata: stream_info.objects_metadata.clone(),
            tags: stream_info.tags.clone(),
            properties: Arc::new(properties),
        })
    }
}

/// Returns the thread name associated with the stream, if available.
/// This function is only meaningful for streams associated with CPU threads.
/// Returns format: "thread-name-thread-id" (e.g., "main-12345") or just "thread-id" if no name.
pub fn get_thread_name_from_stream_metadata(stream: &StreamMetadata) -> Result<String> {
    use jsonb::RawJsonb;

    const THREAD_NAME_KEY: &str = "thread-name";
    const THREAD_ID_KEY: &str = "thread-id";

    if stream.properties.is_empty() {
        return Ok(format!("{}", stream.stream_id));
    }

    let jsonb = RawJsonb::new(&stream.properties);

    let thread_name = if let Ok(Some(thread_name_value)) = jsonb.get_by_name(THREAD_NAME_KEY, false)
        && let Ok(Some(name)) = thread_name_value.as_raw().as_str()
    {
        Some(name.to_string())
    } else {
        None
    };

    // thread_id falls back to stream_id
    let thread_id = if let Ok(Some(thread_id_value)) = jsonb.get_by_name(THREAD_ID_KEY, false)
        && let Ok(Some(id)) = thread_id_value.as_raw().as_str()
    {
        id.to_string()
    } else {
        stream.stream_id.to_string()
    };

    // Return "name-id" if name exists, otherwise just "id"
    match thread_name {
        Some(name) => Ok(format!("{}-{}", name, thread_id)),
        None => Ok(thread_id),
    }
}

/// Creates a `StreamMetadata` from a row of the `streams` view's (unprefixed) columns.
#[span_fn]
pub fn stream_metadata_from_batch_row(batch: &RecordBatch, row: usize) -> Result<StreamMetadata> {
    let stream_id_column = string_column_by_name(batch, "stream_id")?;
    let process_id_column = string_column_by_name(batch, "process_id")?;
    let dependencies_metadata_column: &BinaryArray =
        typed_column_by_name(batch, "dependencies_metadata")?;
    let objects_metadata_column: &BinaryArray = typed_column_by_name(batch, "objects_metadata")?;
    let tags_column: &GenericListArray<i32> = typed_column_by_name(batch, "tags")?;
    let properties_accessor = properties_column_by_name(batch, "properties")
        .with_context(|| "accessing properties column")?;

    let stream_id =
        Uuid::parse_str(stream_id_column.value(row)?).with_context(|| "parsing stream_id")?;
    let process_id =
        Uuid::parse_str(process_id_column.value(row)?).with_context(|| "parsing process_id")?;

    let dependencies_metadata: Vec<UserDefinedType> =
        ciborium::from_reader(dependencies_metadata_column.value(row))
            .with_context(|| "decoding dependencies_metadata")?;
    let objects_metadata: Vec<UserDefinedType> =
        ciborium::from_reader(objects_metadata_column.value(row))
            .with_context(|| "decoding objects_metadata")?;
    let tags: Vec<String> = tags_column
        .value(row)
        .as_any()
        .downcast_ref::<StringArray>()
        .with_context(|| "casting tags")?
        .iter()
        .map(|item| String::from(item.unwrap_or_default()))
        .collect();

    let properties = properties_accessor
        .jsonb_value(row)
        .with_context(|| "extracting JSONB from properties column")?;

    Ok(StreamMetadata {
        stream_id,
        process_id,
        dependencies_metadata,
        objects_metadata,
        tags,
        properties: Arc::new(properties),
    })
}

/// Finds a stream and its metadata using DataFusion (reads the `streams` view).
#[span_fn]
pub async fn find_stream_from_view(
    lakehouse: Arc<LakehouseContext>,
    view_factory: Arc<ViewFactory>,
    stream_id: &Uuid,
    query_range: Option<TimeRange>,
) -> Result<StreamMetadata> {
    let partition_provider = Arc::new(LivePartitionProvider::new(lakehouse.lake().db_pool.clone()));

    // `ReadScope::All` here is intentional, not a latent bypass: this function is
    // only ever called from `thread_spans_view.rs`'s `jit_update` implementation, which
    // `MaterializedView::scan` runs *before* the caller's own scan, and it returns stream
    // *metadata* used to build a partition of the very view instance the caller named -- never
    // rows returned to the caller directly. `thread_spans` is registered only via
    // `add_view_set`, so this function is reachable only through a guarded, non-`'global'`
    // `view_instance(...)` scan -- `OwnershipRewrite` (the row-level filter) injects no predicate there; the
    // caller's own read of that instance is authorized instead by
    // `AudienceGuard::authorize_view_instance` one frame up, the sole enforcement for this view
    // set. `MaterializedView::scan` runs that check before calling `jit_update` at all, so a
    // denied caller never reaches this function.
    let ctx = make_session_context(
        lakehouse,
        partition_provider,
        query_range.map_or(SessionRange::Unbounded, SessionRange::Query),
        view_factory,
        Arc::new(NoOpSessionConfigurator),
        CallerContext::internal(),
    )
    .await
    .with_context(|| "creating DataFusion session context")?;

    let sql = format!(
        "SELECT stream_id, process_id, dependencies_metadata, objects_metadata, tags, properties
         FROM streams
         WHERE stream_id = '{stream_id}'"
    );

    let df = ctx
        .sql(&sql)
        .await
        .with_context(|| "executing SQL query for stream")?;

    let results = df
        .collect()
        .await
        .with_context(|| "collecting results from DataFusion")?;

    if results.is_empty() || results[0].num_rows() == 0 {
        anyhow::bail!("Stream not found");
    }

    stream_metadata_from_batch_row(&results[0], 0)
}

/// Creates a `ProcessMetadata` from a database row with pre-serialized JSONB properties.
#[span_fn]
pub fn process_metadata_from_row(row: &sqlx::postgres::PgRow) -> Result<ProcessMetadata> {
    let properties: Vec<Property> = row.try_get("process_properties")?;
    let properties_map = micromegas_telemetry::property::into_hashmap(properties);
    let serialized_properties = serialize_properties_to_jsonb(&properties_map)
        .with_context(|| "serializing process properties to JSONB")?;
    // A NULL here (`try_get` on a String column) is a `try_get` error, and that is correct: both
    // producers of this row -- `find_process` and the `blocks` view's `data_sql` -- wrap the
    // audience column in `COALESCE(..., <default>)`, so a NULL can only mean a bug in that
    // expression or a query that bypassed it, never a legitimately never-stamped process.
    let audience: String = row.try_get("audience")?;

    Ok(ProcessMetadata {
        process_id: row.try_get("process_id")?,
        exe: row.try_get("exe")?,
        username: row.try_get("username")?,
        realname: row.try_get("realname")?,
        computer: row.try_get("computer")?,
        distro: row.try_get("distro")?,
        cpu_brand: row.try_get("cpu_brand")?,
        tsc_frequency: row.try_get("tsc_frequency")?,
        start_time: row.try_get("start_time")?,
        start_ticks: row.try_get("start_ticks")?,
        parent_process_id: row.try_get("parent_process_id")?,
        properties: Arc::new(serialized_properties),
        audience: Arc::from(audience),
    })
}

/// Finds a process by its ID and returns it as ProcessMetadata with pre-serialized JSONB properties.
///
/// One of the read sites that resolves a row's own `audience` column: `default_audience` is
/// bound as `$2` and resolves a never-stamped (legacy, pre-v8) process's NULL column, so
/// `view_instance('log_entries'|'measures'|'otel_histograms'|'images'|'otel_spans', <process_id>)` works for such
/// a process instead of failing in `jit_update` when `process_metadata_from_row` reads a NULL
/// audience. Callers source it from `LakehouseContext::default_audience`.
#[span_fn]
pub async fn find_process(
    pool: &sqlx::Pool<sqlx::Postgres>,
    process_id: &sqlx::types::Uuid,
    default_audience: &str,
) -> Result<ProcessMetadata> {
    let sql = format!(
        "SELECT process_id,
                exe,
                username,
                realname,
                computer,
                distro,
                cpu_brand,
                tsc_frequency,
                start_time,
                start_ticks,
                parent_process_id,
                properties as process_properties,
                {audience_column} AS audience
         FROM processes
         WHERE process_id = $1;",
        audience_column = coalesced_audience_column("processes", 2),
    );
    let row = instrument_named!(
        sqlx::query(&sql)
            .bind(process_id)
            .bind(default_audience)
            .fetch_one(pool),
        "sql_select_process"
    )
    .await
    .with_context(|| "select from processes")?;
    process_metadata_from_row(&row)
}

/// Finds a process and its latest timing information using DataFusion (optimized version).
/// Returns (ProcessMetadata, last_block_end_ticks, last_block_end_time)
#[span_fn]
pub async fn find_process_with_latest_timing(
    lakehouse: Arc<LakehouseContext>,
    view_factory: Arc<ViewFactory>,
    process_id: &Uuid,
    query_range: Option<TimeRange>,
) -> Result<(ProcessMetadata, i64, DateTime<Utc>)> {
    let partition_provider = Arc::new(LivePartitionProvider::new(lakehouse.lake().db_pool.clone()));

    // `ReadScope::All` here is intentional, not a latent bypass: this function is called from
    // three JIT callers -- `net_spans_view.rs`, `async_events_view.rs`, and
    // `thread_spans_view.rs` -- and all three view sets are registered only via `add_view_set`,
    // reachable only through a guarded, non-`'global'` `view_instance(...)` scan, so
    // `AudienceGuard::authorize_view_instance` is the sole enforcement for all three, same
    // reasoning as `find_stream_from_view`'s comment above though not identical to it. Each call
    // happens before the caller's own scan, and returns process *metadata* used to build the
    // caller's own partition rather than rows returned to the caller directly.
    let ctx = make_session_context(
        lakehouse,
        partition_provider,
        query_range.map_or(SessionRange::Unbounded, SessionRange::Query),
        view_factory,
        Arc::new(NoOpSessionConfigurator),
        CallerContext::internal(),
    )
    .await
    .with_context(|| "creating DataFusion session context")?;

    let sql = format!(
        "SELECT process_id, exe, username, realname, computer, distro, cpu_brand,
                tsc_frequency, start_time, start_ticks, parent_process_id, properties,
                last_block_end_ticks, last_block_end_time, audience
         FROM processes
         WHERE process_id = '{}'",
        process_id
    );

    let df = ctx
        .sql(&sql)
        .await
        .with_context(|| "executing SQL query for process with timing")?;

    let results = df
        .collect()
        .await
        .with_context(|| "collecting results from DataFusion")?;

    if results.is_empty() || results[0].num_rows() == 0 {
        anyhow::bail!("Process not found");
    }

    let batch = &results[0];

    // Extract all the required columns
    let process_id_column = string_column_by_name(batch, "process_id")?;
    let exe_column = string_column_by_name(batch, "exe")?;
    let username_column = string_column_by_name(batch, "username")?;
    let realname_column = string_column_by_name(batch, "realname")?;
    let computer_column = string_column_by_name(batch, "computer")?;
    let distro_column = string_column_by_name(batch, "distro")?;
    let cpu_brand_column = string_column_by_name(batch, "cpu_brand")?;
    let tsc_frequency_column: &Int64Array = typed_column_by_name(batch, "tsc_frequency")?;
    let start_time_column: &TimestampNanosecondArray = typed_column_by_name(batch, "start_time")?;
    let start_ticks_column: &Int64Array = typed_column_by_name(batch, "start_ticks")?;
    let last_block_end_ticks_column: &Int64Array =
        typed_column_by_name(batch, "last_block_end_ticks")?;
    let last_block_end_time_column: &TimestampNanosecondArray =
        typed_column_by_name(batch, "last_block_end_time")?;
    let parent_process_id_column = string_column_by_name(batch, "parent_process_id")?;
    let audience_column = string_column_by_name(batch, "audience")?;

    let parent_process_id = if parent_process_id_column.is_null(0) {
        None
    } else {
        parse_optional_uuid(parent_process_id_column.value(0)?)?
    };

    // Handle properties column using PropertiesColumnAccessor
    let properties_accessor = properties_column_by_name(batch, "properties")
        .with_context(|| "accessing properties column")?;

    // Get JSONB bytes directly from the properties column
    let properties_jsonb = Arc::new(
        properties_accessor
            .jsonb_value(0)
            .with_context(|| "extracting JSONB from properties column")?,
    );

    let process_metadata = ProcessMetadata {
        process_id: parse_optional_uuid(process_id_column.value(0)?)?
            .ok_or_else(|| anyhow::anyhow!("process_id cannot be empty"))?,
        exe: exe_column.value(0)?.to_string(),
        username: username_column.value(0)?.to_string(),
        realname: realname_column.value(0)?.to_string(),
        computer: computer_column.value(0)?.to_string(),
        distro: distro_column.value(0)?.to_string(),
        cpu_brand: cpu_brand_column.value(0)?.to_string(),
        tsc_frequency: tsc_frequency_column.value(0),
        start_time: DateTime::from_timestamp_nanos(start_time_column.value(0)),
        start_ticks: start_ticks_column.value(0),
        parent_process_id,
        properties: properties_jsonb,
        audience: Arc::from(audience_column.value(0)?),
    };

    let last_block_end_ticks = last_block_end_ticks_column.value(0);
    let last_block_end_time = DateTime::from_timestamp_nanos(last_block_end_time_column.value(0));

    Ok((process_metadata, last_block_end_ticks, last_block_end_time))
}
/// Creates a `BlockMetadata` from a recordbatch row.
#[span_fn]
pub fn block_from_batch_row(rb: &RecordBatch, row: usize) -> Result<BlockMetadata> {
    let block_id_column = string_column_by_name(rb, "block_id")?;
    let stream_id_column = string_column_by_name(rb, "stream_id")?;
    let process_id_column = string_column_by_name(rb, "process_id")?;
    let begin_time_column: &TimestampNanosecondArray = typed_column_by_name(rb, "begin_time")?;
    let begin_ticks_column: &Int64Array = typed_column_by_name(rb, "begin_ticks")?;
    let end_time_column: &TimestampNanosecondArray = typed_column_by_name(rb, "end_time")?;
    let end_ticks_column: &Int64Array = typed_column_by_name(rb, "end_ticks")?;
    let nb_objects_column: &Int32Array = typed_column_by_name(rb, "nb_objects")?;
    let object_offset_column: &Int64Array = typed_column_by_name(rb, "object_offset")?;
    let payload_size_column: &Int64Array = typed_column_by_name(rb, "payload_size")?;
    let insert_time_column: &TimestampNanosecondArray = typed_column_by_name(rb, "insert_time")?;
    Ok(BlockMetadata {
        block_id: Uuid::parse_str(block_id_column.value(row)?)?,
        stream_id: Uuid::parse_str(stream_id_column.value(row)?)?,
        process_id: Uuid::parse_str(process_id_column.value(row)?)?,
        begin_time: DateTime::from_timestamp_nanos(begin_time_column.value(row)),
        end_time: DateTime::from_timestamp_nanos(end_time_column.value(row)),
        begin_ticks: begin_ticks_column.value(row),
        end_ticks: end_ticks_column.value(row),
        nb_objects: nb_objects_column.value(row),
        object_offset: object_offset_column.value(row),
        payload_size: payload_size_column.value(row),
        insert_time: DateTime::from_timestamp_nanos(insert_time_column.value(row)),
    })
}
