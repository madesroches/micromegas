use super::{
    batch_update::PartitionCreationStrategy,
    blocks_view::{
        BlocksMergers, BlocksView, blocks_file_schema_hash, blocks_view_schema,
        insert_time_sort_order,
    },
    dataframe_time_bounds::{DataFrameTimeBounds, NamedColumnsTimeBounds},
    lakehouse_context::LakehouseContext,
    merge::MergeQueryResult,
    on_demand_jit::{SnapshotScope, update_on_demand_view},
    partition::Partition,
    partition_cache::PartitionCache,
    partition_source_data::hash_to_object_count,
    partitioned_execution_plan::ScanOrdering,
    query::query_partitions_context,
    sql_partition_spec::SqlPartitionSpec,
    view::{PartitionSpec, View, ViewMetadata},
    view_factory::ViewMaker,
};
use crate::{
    metadata::find_process,
    record_batch_transformer::TrivialRecordBatchTransformer,
    time::{TimeRange, datetime_to_scalar},
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use datafusion::{
    arrow::datatypes::Schema,
    logical_expr::{Expr, col},
    prelude::*,
};
use std::sync::Arc;
use uuid::Uuid;

const VIEW_SET_NAME: &str = "blocks";
lazy_static::lazy_static! {
    static ref BEGIN_TIME_COLUMN: Arc<String> = Arc::new( String::from("begin_time"));
    static ref INSERT_TIME_COLUMN: Arc<String> = Arc::new( String::from("insert_time"));
}

/// Builds the global `blocks` view for `global` and a per-process instance for a process id.
#[derive(Debug)]
pub struct BlocksViewMaker {
    /// Serves only the `global` branch; a per-process instance reads the lakehouse, not Postgres.
    pub default_audience: Arc<str>,
}

impl ViewMaker for BlocksViewMaker {
    fn make_view(&self, view_instance_id: &str) -> Result<Arc<dyn View>> {
        if view_instance_id == "global" {
            return Ok(Arc::new(BlocksView::new(self.default_audience.clone())?));
        }
        let process_id = Uuid::parse_str(view_instance_id)
            .with_context(|| format!("blocks: invalid view instance id '{view_instance_id}'"))?;
        Ok(Arc::new(ProcessBlocksView::new(process_id)))
    }

    fn get_schema_hash(&self) -> Vec<u8> {
        blocks_file_schema_hash()
    }

    fn get_schema(&self) -> Arc<Schema> {
        Arc::new(blocks_view_schema())
    }

    fn get_scan_output_ordering(&self) -> ScanOrdering {
        ScanOrdering::Unordered
    }
}

/// The global `blocks` partitions of the current schema that intersect `range` (half-open on
/// both sides, like `PartitionCache::filter_insert_range`).
pub fn global_blocks_partitions(partitions: &[Partition], range: TimeRange) -> Vec<Partition> {
    let schema_hash = blocks_file_schema_hash();
    partitions
        .iter()
        .filter(|p| {
            *p.view_metadata.view_set_name == VIEW_SET_NAME
                && *p.view_metadata.view_instance_id == "global"
                && p.view_metadata.file_schema_hash == schema_hash
                && p.begin_insert_time() < range.end
                && p.end_insert_time() > range.begin
        })
        .cloned()
        .collect()
}

/// Sum of the block counts the global `blocks` partitions intersecting `range` were built from.
/// A partition straddling `range` counts whole.
pub fn global_blocks_count(partitions: &[Partition], range: TimeRange) -> Result<i64> {
    let mut total: i64 = 0;
    for partition in global_blocks_partitions(partitions, range) {
        total += hash_to_object_count(&partition.source_data_hash)
            .with_context(|| "global blocks partition source_data_hash")?;
    }
    Ok(total)
}

/// The blocks of one process, extracted on demand from the global `blocks` view.
///
/// Each partition records the count of global blocks it was extracted from rather than its own
/// row count, so checking a range for staleness is a sum over partition metadata and reads no
/// parquet.
#[derive(Clone, Debug)]
pub struct ProcessBlocksView {
    view_set_name: Arc<String>,
    view_instance_id: Arc<String>,
    process_id: Uuid,
    mergers: Arc<BlocksMergers>,
}

impl ProcessBlocksView {
    pub fn new(process_id: Uuid) -> Self {
        Self {
            view_set_name: Arc::new(String::from(VIEW_SET_NAME)),
            view_instance_id: Arc::new(process_id.to_string()),
            process_id,
            mergers: Arc::new(BlocksMergers::new(Arc::new(blocks_view_schema()))),
        }
    }

    fn global_blocks_meta() -> ViewMetadata {
        ViewMetadata {
            view_set_name: Arc::new(String::from(VIEW_SET_NAME)),
            view_instance_id: Arc::new(String::from("global")),
            file_schema_hash: blocks_file_schema_hash(),
        }
    }
}

#[async_trait]
impl View for ProcessBlocksView {
    fn get_view_set_name(&self) -> Arc<String> {
        self.view_set_name.clone()
    }

    fn get_view_instance_id(&self) -> Arc<String> {
        self.view_instance_id.clone()
    }

    async fn make_batch_partition_spec(
        &self,
        lakehouse: Arc<LakehouseContext>,
        existing_partitions: Arc<PartitionCache>,
        insert_range: TimeRange,
    ) -> Result<Arc<dyn PartitionSpec>> {
        let global_partitions =
            global_blocks_partitions(&existing_partitions.partitions, insert_range);
        let record_count = global_blocks_count(&global_partitions, insert_range)?;
        let ctx = query_partitions_context(
            &lakehouse,
            self.get_file_schema(),
            Arc::new(global_partitions),
        )
        .await
        .with_context(|| "query_partitions_context")?;
        let process_id = self.process_id;
        let begin_iso = insert_range.begin.to_rfc3339();
        let end_iso = insert_range.end.to_rfc3339();
        let extract_query = format!(
            "SELECT * FROM source
             WHERE process_id = '{process_id}'
             AND insert_time >= '{begin_iso}'
             AND insert_time < '{end_iso}'"
        );
        Ok(Arc::new(SqlPartitionSpec::new(
            ctx,
            Arc::new(TrivialRecordBatchTransformer {}),
            self.get_time_bounds(),
            self.get_file_schema(),
            extract_query,
            self.get_meta_for_spec(),
            insert_range,
            record_count,
            Some(insert_time_sort_order()),
        )))
    }

    fn get_file_schema_hash(&self) -> Vec<u8> {
        blocks_file_schema_hash()
    }

    fn get_file_schema(&self) -> Arc<Schema> {
        Arc::new(blocks_view_schema())
    }

    async fn jit_update(
        &self,
        lakehouse: Arc<LakehouseContext>,
        query_range: Option<TimeRange>,
    ) -> Result<()> {
        let now = Utc::now();
        let query_range = match query_range {
            // Blocks whose events fall in the range can be inserted after its end, and the global
            // view returns them, so the instance must too.
            Some(range) => TimeRange::new(range.begin, range.end.max(now)),
            None => {
                let process = find_process(
                    &lakehouse.lake().db_pool,
                    &self.process_id,
                    &lakehouse.default_audience(),
                )
                .await
                .with_context(|| "find_process")?;
                TimeRange::new(process.start_time, now)
            }
        };
        update_on_demand_view(
            lakehouse,
            Arc::new(self.clone()),
            &[],
            &[Self::global_blocks_meta()],
            &SnapshotScope::Views(vec![Self::global_blocks_meta()]),
            // A stale unit is always written whole: split leaves would each count a straddling
            // global partition whole, so their counts would not sum to the unit's probe.
            i64::MAX,
            query_range,
        )
        .await
    }

    fn make_time_filter(&self, begin: DateTime<Utc>, end: DateTime<Utc>) -> Result<Vec<Expr>> {
        Ok(vec![
            col("begin_time").lt_eq(lit(datetime_to_scalar(end))),
            col("insert_time").gt_eq(lit(datetime_to_scalar(begin))),
        ])
    }

    fn get_time_bounds(&self) -> Arc<dyn DataFrameTimeBounds> {
        Arc::new(NamedColumnsTimeBounds::new(
            BEGIN_TIME_COLUMN.clone(),
            INSERT_TIME_COLUMN.clone(),
        ))
    }

    fn get_update_group(&self) -> Option<i32> {
        None
    }

    fn get_max_partition_time_delta(&self, strategy: &PartitionCreationStrategy) -> TimeDelta {
        match strategy {
            PartitionCreationStrategy::Abort | PartitionCreationStrategy::CreateFromSource => {
                TimeDelta::hours(1)
            }
            PartitionCreationStrategy::MergeExisting(_partitions) => TimeDelta::days(1),
        }
    }

    async fn merge_partitions(
        &self,
        lakehouse: Arc<LakehouseContext>,
        partitions_to_merge: Arc<Vec<Partition>>,
        partitions_all_views: Arc<PartitionCache>,
        insert_range: TimeRange,
    ) -> Result<MergeQueryResult> {
        self.mergers
            .merge(
                lakehouse,
                partitions_to_merge,
                partitions_all_views,
                insert_range,
            )
            .await
    }

    fn get_reported_sort_order(&self) -> Option<Vec<String>> {
        Some(insert_time_sort_order())
    }

    fn get_merged_partition_sort_order(
        &self,
        partitions_to_merge: &[Partition],
    ) -> Option<Vec<String>> {
        self.mergers.merged_sort_order(partitions_to_merge)
    }
}

impl ProcessBlocksView {
    fn get_meta_for_spec(&self) -> ViewMetadata {
        ViewMetadata {
            view_set_name: self.get_view_set_name(),
            view_instance_id: self.get_view_instance_id(),
            file_schema_hash: self.get_file_schema_hash(),
        }
    }
}
