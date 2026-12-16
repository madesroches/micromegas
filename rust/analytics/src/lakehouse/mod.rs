/// Record batches + schema
pub mod answer;
/// Implementation of `BlockProcessor` for async events
pub mod async_events_block_processor;
/// Materializable view of async span events accessible through datafusion
pub mod async_events_view;
/// Write parquet in object store
pub mod async_parquet_writer;
/// The call-level guard: per-id audience
/// resolution (`AudienceIndex`) and the fail-closed guard (`AudienceGuard`) for the
/// span/metadata UDTFs and `get_payload` UDF `OwnershipRewrite` (the row-level filter) structurally cannot
/// reach, plus a scan-time guard on `view_instance(...)`. For the six view sets carrying a
/// physical `audience` column, the row-level filter *can* and does reach a `view_instance` scan too,
/// row-filtering it the same as the named-table form -- there `view_instance` joined the call-level guard to
/// close a cost/availability residual (stopping JIT materialization for a foreign-audience
/// instance), not because the row-level filter can't filter it. For the other five view sets, reachable only
/// through a guarded `view_instance(...)`, the row-level filter injects no predicate at all, so this guard is
/// their sole enforcement.
pub mod audience_guard;
/// Materialize views on a schedule based on the time data was received from the ingestion service
pub mod batch_update;
/// Format → decoder registry for `parse_block`, mirroring `BlockProcessorMap`
pub mod block_object_decoder;
/// Specification for a view partition backed by a set of telemetry blocks which can be processed out of order
pub mod block_partition_spec;
/// Replicated view of the `blocks` table of the postgresql metadata database.
pub mod blocks_view;
/// Catalog utilities for discovering and managing view schemas
pub mod catalog;
/// Admin UDTF that plans a view definition's merge and reports whether it streams
pub mod check_view_merge_table_function;
pub mod dataframe_time_bounds;
/// Admin-managed DataFusion session config overrides
pub mod datafusion_config;
/// Admin UDTF that validates and inserts a query-deny-list rule
pub mod deny_queries_table_function;
/// Export mechanism that doubles as audit trail
pub mod export_log_view;
/// Fetch payload from the object store using SQL
pub mod get_payload_function;
/// Implementation of `BlockProcessor` for images
pub mod image_block_processor;
/// Materializable view of images accessible through datafusion
pub mod images_view;
/// Management of process-specific partitions built on demand
pub mod jit_partitions;
/// On-demand promotion of fine JIT partitions into coarser ones
pub mod jit_promotion;
/// Bundles runtime resources for lakehouse query execution
pub mod lakehouse_context;
/// Caller-scoped UDTF listing rows of the `audience_grants` table
pub mod list_audience_grants_table_function;
/// Read access to the list of lakehouse partitions
pub mod list_partitions_table_function;
/// Admin UDTF listing every query-deny-list rule currently in force
pub mod list_query_denials_table_function;
/// Admin UDTF listing DDL-defined view sets (straight from Postgres) and built-in ones
pub mod list_view_set_definitions_table_function;
/// Read access to view sets with their schema information
pub mod list_view_sets_table_function;
/// Implementation of `BlockProcessor` for log entries
pub mod log_block_processor;
/// SQL-based view for log statistics aggregated by process, minute, level, and target
pub mod log_stats_view;
/// Materializable view of log entries accessible through datafusion
pub mod log_view;
/// Exposes materialize_partitions as a table function
pub mod materialize_partitions_table_function;
/// TableProvider implementation for the lakehouse
pub mod materialized_view;
/// Merge consecutive parquet partitions into a single file
pub mod merge;
/// Global LRU cache for partition metadata
pub mod metadata_cache;
/// Specification for a view partition backed by a table in the postgresql metadata database.
pub mod metadata_partition_spec;
/// Implementation of `BlockProcessor` for measures
pub mod metrics_block_processor;
/// Materializable view of measures accessible through datafusion
pub mod metrics_view;
/// Maintenance of the postgresql tables and indices use to track the parquet files used to implement the views
pub mod migration;
/// Jit view of pre-paired network bandwidth spans (Connection / Object / Property / RPC)
pub mod net_spans_view;
/// Query-driven materialization of on-demand SQL views
pub mod on_demand_jit;
/// OTLP reader path: attribute helpers, block processors, and the otel_spans and otel_histograms views.
pub mod otel;
/// The row-level filter: injects an audience predicate into every
/// `MaterializedView` scan based on the caller's `ReadScope`.
pub mod ownership_rewrite;
/// Table function to parse all transit objects in a block and return them as JSONB
pub mod parse_block_table_function;
/// Write & delete sections of views
pub mod partition;
/// In-memory copy of a subnet of the list of the partitions in the db
pub mod partition_cache;
/// Aligned bucket ladder and planner sizing JIT partitions from the query range
pub mod partition_ladder;
/// Reads and parses partition Parquet footers directly from object storage
pub mod partition_metadata;
/// Describes the event blocks backing a partition
pub mod partition_source_data;
/// ExecutionPlan based on a set of parquet files
pub mod partitioned_execution_plan;
/// TableProvider based on a set of parquet files
pub mod partitioned_table_provider;
/// ExecutionPlan for generating Perfetto trace chunks
pub mod perfetto_trace_execution_plan;
/// Table function for generating Perfetto trace chunks
pub mod perfetto_trace_table_function;
/// Per-process instance of the `blocks` view, extracted on demand from the global one
pub mod process_blocks_view;
/// Table function returning thread and/or async spans from all CPU streams of a process
pub mod process_spans_table_function;
/// Shared utilities for discovering CPU streams of a process
pub mod process_streams;
/// Replicated view of the `processes` table of the postgresql metadata database.
pub mod processes_view;
/// property_get function support from SQL
/// Datafusion integration
pub mod query;
/// Admin-managed query deny list: fingerprinting, the match
/// context, and the Postgres-backed, TTL-refreshed cache `execute_query` checks every query
/// against.
pub mod query_deny_list;
/// Authorization seam input: `ReadScope` and the `CallerContext` bundle threaded into
/// `make_session_context`. Consumed by the row-level filter
/// (`ownership_rewrite::OwnershipRewrite`) and the call-level guard (`audience_guard::AudienceGuard`).
pub mod read_scope;
/// Wrapper around ParquetObjectreader to provide ParquetMetaData, reading footers from the
/// ObjectStore through a cache-backed reader
pub mod reader_factory;
/// Exposes regenerate_partitions as a table function that force-regenerates partitions directly
/// from source data
pub mod regenerate_partitions_table_function;
/// Admin scalar UDF that removes a single query-deny-list rule by id
pub mod remove_query_denial_udf;
/// Scalar UDF to retire a single partition by file path
pub mod retire_partition_by_file_udf;
/// Scalar UDF to retire a single partition by metadata
pub mod retire_partition_by_metadata_udf;
/// Exposes retire_partitions as a table function
pub mod retire_partitions_table_function;
/// Runtime resources
pub mod runtime;
/// Plan-time estimate of the parquet bytes a physical plan will scan
pub mod scan_cost;
/// Per-query `MemoryPool` wrapper that adds accounting on top of a shared pool
pub mod scoped_memory_pool;
/// SessionConfigurator trait for custom session context configuration
pub mod session_configurator;
/// Sql-defined view updated in batch
pub mod sql_batch_view;
/// Specification for a view partition backed by a SQL query on the lakehouse.
pub mod sql_partition_spec;
/// Auto-discovery configurator for static JSON/CSV tables
pub mod static_tables_configurator;
/// Replicated view of the `streams` table of the postgresql metadata database.
pub mod streams_view;
/// Rewrite table scans to take the query range into account
pub mod table_scan_rewrite;
/// Tracking of expired partitions
pub mod temp;
/// Jit view of the call tree built from the thread events of a single stream
pub mod thread_spans_view;
/// Basic interface for a set of rows queryable and materializable
pub mod view;
/// Parser for `CREATE`/`DROP MATERIALIZED VIEW` statements
pub mod view_ddl;
/// The normalized shape of a DDL-defined (or seeded) materialized view, and the validation shared
/// by the DDL executor and the registry loader.
pub mod view_definition;
/// Postgres-backed persistence for DDL-defined view definitions
/// (`lakehouse_view_set_definitions`).
pub mod view_definition_store;
pub mod view_factory;
/// Table function to query process-specific views
pub mod view_instance_table_function;
/// Plans a view definition's merge exactly as the maintenance daemon would, without executing it
pub mod view_merge_check;
/// `view_partitions_for_insert_range` table function
pub mod view_partitions_table_function;
/// Shared `Arc<ViewFactory>` rebuilt from Postgres-backed view definitions on a timer, giving
/// `telemetry-maintenance-srv` and `flight-sql-srv` a common, reloadable view of DDL-defined view
/// sets without a restart.
pub mod view_registry;
/// Add or remove view partitions
pub mod write_partition;
