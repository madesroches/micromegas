use super::{
    batch_update::PartitionCreationStrategy,
    dataframe_time_bounds::{DataFrameTimeBounds, NamedColumnsTimeBounds},
    lakehouse_context::LakehouseContext,
    materialized_view::MaterializedView,
    merge::{MergeQueryResult, PartitionMerger, QueryMerger},
    on_demand_jit::{SnapshotScope, update_on_demand_view},
    partition::Partition,
    partition_cache::{NullPartitionProvider, PartitionCache},
    partitioned_execution_plan::ScanOrdering,
    query::{SessionRange, make_session_context},
    read_scope::CallerContext,
    session_configurator::SessionConfigurator,
    sql_partition_spec::fetch_sql_partition_spec,
    view::{PartitionSpec, ScanSortColumn, View, ViewMetadata},
    view_factory::ViewFactory,
};
use crate::{
    record_batch_transformer::TrivialRecordBatchTransformer,
    time::{TimeRange, datetime_to_scalar},
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use datafusion::{
    arrow::datatypes::Schema, common::TableReference, execution::runtime_env::RuntimeEnv,
    prelude::*,
};
use micromegas_ingestion::data_lake_connection::DataLakeConnection;
use micromegas_tracing::{error, prelude::*};
use std::hash::Hash;
use std::hash::Hasher;
use std::{hash::DefaultHasher, sync::Arc};

/// The `SQLOptions` every plan-only build of a stored query text (extract/count/merge, at
/// construction or validation time) must use instead of the unguarded `ctx.sql(...)`:
/// `SQLOptions::new()`'s defaults are `allow_ddl`/`allow_dml`/`allow_statements: true`, so planning
/// a stored query containing an embedded `CREATE EXTERNAL TABLE`/`DROP VIEW`/`COPY ... TO` would
/// otherwise execute it once here and again on every daemon tick (`SqlPartitionSpec::write` plans
/// `extract_query` the same way it was first planned). `pub(crate)` so `view_definition.rs`'s
/// validation checks reuse the exact same guard.
pub(crate) fn guarded_sql_options() -> SQLOptions {
    SQLOptions::new()
        .with_allow_ddl(false)
        .with_allow_dml(false)
        .with_allow_statements(false)
}

/// Builds the ascending `ScanSortColumn` list corresponding to a declared sort order.
fn sort_order_as_scan_columns(columns: &[Arc<String>]) -> Vec<ScanSortColumn> {
    columns
        .iter()
        .map(|column| ScanSortColumn {
            column: column.clone(),
            descending: false,
        })
        .collect()
}

/// SQL-defined view updated in batch
#[derive(Debug, Clone)]
pub struct SqlBatchView {
    view_set_name: Arc<String>,
    view_instance_id: Arc<String>,
    min_event_time_column: Arc<String>,
    max_event_time_column: Arc<String>,
    count_src_query: Arc<String>,
    extract_query: Arc<String>,
    merge_partitions_query: Arc<String>,
    schema: Arc<Schema>,
    merger: Arc<dyn PartitionMerger>,
    view_factory: Arc<ViewFactory>,
    session_configurator: Arc<dyn SessionConfigurator>,
    update_group: Option<i32>,
    max_partition_delta_from_source: TimeDelta,
    max_partition_delta_from_merge: TimeDelta,
    /// The ascending sort order this view's partitions are declared to satisfy (see
    /// `with_merge_sort_order`), if any.
    sort_order: Option<Vec<Arc<String>>>,
    /// A `QueryMerger` declaring `ScanOrdering::PerFile { columns: sort_order }`, used instead of
    /// `merger` when every input to a merge certifies `sort_order`.
    ordered_merger: Option<Arc<dyn PartitionMerger>>,
    /// On-demand views this view's queries read. The JIT driver refreshes them before it
    /// snapshots source partitions, because the extract and count sessions cannot refresh
    /// upstream themselves.
    on_demand_sources: Vec<Arc<dyn View>>,
    /// Every view the extract query scans: the sources whose partition bytes a materialization
    /// step reads.
    extract_sources: Vec<ViewMetadata>,
    /// Most source bytes one materialization step of an on-demand view may read.
    max_jit_src_bytes: i64,
}

impl SqlBatchView {
    #[expect(clippy::too_many_arguments)]
    /// # Arguments
    ///
    /// * `runtime` - datafusion runtime
    /// * `view_set_name` - name of the table
    /// * `min_event_time_column` - min(column) should result in the first timestamp in a dataframe
    /// * `max_event_time_column` - max(column) should result in the last timestamp in a dataframe
    /// * `count_src_query` - used to count the rows of the underlying data to know if a cached partition is up to date
    /// * `extract_query` - used to extract the source data into a cached partition
    /// * `merge_partitions_query` - used to merge multiple partitions into a single one (and user queries which are one multiple partitions by default)
    /// * `lake` - data lake
    /// * `view_factory` - all views accessible to the `count_src_query`
    /// * `session_configurator` - configurator for registering custom tables (e.g., JSON files)
    /// * `update_group` - tells the daemon which view should be materialized and in what order
    /// * `max_jit_src_bytes` - on-demand views only: the most source bytes one materialization step may read
    pub async fn new(
        runtime: Arc<RuntimeEnv>,
        view_set_name: Arc<String>,
        min_event_time_column: Arc<String>,
        max_event_time_column: Arc<String>,
        count_src_query: Arc<String>,
        extract_query: Arc<String>,
        merge_partitions_query: Arc<String>,
        lake: Arc<DataLakeConnection>,
        view_factory: Arc<ViewFactory>,
        session_configurator: Arc<dyn SessionConfigurator>,
        update_group: Option<i32>,
        max_partition_delta_from_source: TimeDelta,
        max_partition_delta_from_merge: TimeDelta,
        max_jit_src_bytes: i64,
    ) -> Result<Self> {
        let null_part_provider = Arc::new(NullPartitionProvider {});
        let lakehouse = Arc::new(LakehouseContext::new(lake.clone(), runtime.clone())?);
        let ctx = make_session_context(
            lakehouse,
            null_part_provider,
            SessionRange::NoPartitions,
            view_factory.clone(),
            session_configurator.clone(),
            CallerContext::maintenance(),
        )
        .await
        .with_context(|| "make_session_context")?;
        let now_str = Utc::now().to_rfc3339();
        let sql = extract_query
            .replace("{begin}", &now_str)
            .replace("{end}", &now_str);
        // Guarded: an embedded DDL/DML statement in extract_query must never execute here (see
        // `guarded_sql_options`'s doc comment) -- this is what makes the DDL validator's own check
        // 10 hold even though construction runs before validation.
        let extracted_df = ctx.sql_with_options(&sql, guarded_sql_options()).await?;
        let schema = extracted_df.schema().inner().clone();
        let merge_query = Arc::new(merge_partitions_query.replace("{source}", "source"));
        let merger: Arc<dyn PartitionMerger> = Arc::new(QueryMerger::new(
            view_factory.clone(),
            session_configurator.clone(),
            schema.clone(),
            merge_query,
        ));

        Ok(Self {
            view_set_name,
            view_instance_id: Arc::new(String::from("global")),
            min_event_time_column,
            max_event_time_column,
            count_src_query,
            extract_query,
            merge_partitions_query,
            schema,
            merger,
            view_factory,
            session_configurator,
            update_group,
            max_partition_delta_from_source,
            max_partition_delta_from_merge,
            sort_order: None,
            ordered_merger: None,
            on_demand_sources: vec![],
            extract_sources: vec![],
            max_jit_src_bytes,
        })
    }

    /// An on-demand view has no `update_group`: the daemon never touches it and queries fill the
    /// partitions covering their own range.
    pub fn is_on_demand(&self) -> bool {
        self.update_group.is_none()
    }

    /// Attaches the on-demand views this view reads and the views its extract query scans (see
    /// `validate_view_definition`).
    pub fn with_on_demand_sources(
        mut self,
        sources: Vec<Arc<dyn View>>,
        extract_sources: Vec<ViewMetadata>,
    ) -> Self {
        self.on_demand_sources = sources;
        self.extract_sources = extract_sources;
        self
    }

    /// Declares that this view's partitions are internally sorted, ascending, by `columns` in
    /// order. `columns` must be non-empty and every name must exist in this view's schema.
    ///
    /// This is a three-item view-author contract:
    /// 1. Every declared sort column must appear among the merge query's `GROUP BY` keys (order
    ///    within `GROUP BY` is irrelevant; extra keys degrade to partial group clustering, not a
    ///    blocking sort).
    /// 2. Any enrichment join in the merge query must put the dimension table on the left and the
    ///    ordered stream on the right -- `CollectLeft` buffers its left (build) input and inherits
    ///    its output ordering from its right (probe) input, so the natural phrasing
    ///    `(<ordered agg>) a LEFT JOIN dim d` reinstates a blocking sort.
    /// 3. The merge query's aggregates must be composable over already-aggregated rows (e.g.
    ///    `sum(count)`, not `count(*)`; no bare `avg` -- carry `sum` and `count` and divide at
    ///    read time). `log_stats` is the in-repo model.
    ///
    /// Neither query needs an author-written `ORDER BY` any more: this builder forwards `columns`
    /// to both sides, `QueryMerger` applies the sort to the merge query as a DataFusion
    /// logical-plan node, and the extract path applies it to the extract query the same way (see
    /// `sql_partition_spec::plan_sorted_extract`) -- no SQL text is derived or rewritten on either
    /// side.
    pub fn with_merge_sort_order(mut self, columns: Vec<Arc<String>>) -> Result<Self> {
        if columns.is_empty() {
            anyhow::bail!("with_merge_sort_order: columns must be non-empty");
        }
        for column in &columns {
            self.schema.index_of(column.as_str()).with_context(|| {
                format!(
                    "with_merge_sort_order: column {column:?} not found in view {}'s schema",
                    self.view_set_name
                )
            })?;
        }
        let scan_columns = sort_order_as_scan_columns(&columns);
        let merge_query = Arc::new(self.merge_partitions_query.replace("{source}", "source"));
        let ordered_merger: Arc<dyn PartitionMerger> = Arc::new(
            QueryMerger::new(
                self.view_factory.clone(),
                self.session_configurator.clone(),
                self.schema.clone(),
                merge_query,
            )
            .with_merge_scan_ordering(ScanOrdering::PerFile {
                columns: scan_columns,
            }),
        );
        self.ordered_merger = Some(ordered_merger);
        self.sort_order = Some(columns);
        Ok(self)
    }

    /// The extract query as given to `SqlBatchView::new`, `{begin}`/`{end}` placeholders included.
    pub fn get_extract_query(&self) -> Arc<String> {
        self.extract_query.clone()
    }

    /// The merge query as given to `SqlBatchView::new`, `{source}` placeholder included.
    pub fn get_merge_partitions_query(&self) -> Arc<String> {
        self.merge_partitions_query.clone()
    }

    /// True when a merge sort order is declared and every partition in `partitions_to_merge`
    /// certifies it (empty partitions certify vacuously -- see `Partition::certifies_sort_order`).
    fn all_inputs_certify(&self, partitions_to_merge: &[Partition]) -> bool {
        let Some(sort_order) = &self.sort_order else {
            return false;
        };
        let columns = sort_order_as_scan_columns(sort_order);
        partitions_to_merge
            .iter()
            .all(|p| p.certifies_sort_order(&columns))
    }
}

#[async_trait]
impl View for SqlBatchView {
    fn get_view_set_name(&self) -> Arc<String> {
        self.view_set_name.clone()
    }

    fn get_view_instance_id(&self) -> Arc<String> {
        self.view_instance_id.clone()
    }

    #[span_fn(view = self.get_view_set_name())]
    async fn make_batch_partition_spec(
        &self,
        lakehouse: Arc<LakehouseContext>,
        existing_partitions: Arc<PartitionCache>,
        insert_range: TimeRange,
    ) -> Result<Arc<dyn PartitionSpec>> {
        let view_meta = ViewMetadata {
            view_set_name: self.get_view_set_name(),
            view_instance_id: self.get_view_instance_id(),
            file_schema_hash: self.get_file_schema_hash(),
        };
        let partitions_in_range = Arc::new(existing_partitions.filter_insert_range(insert_range));
        let ctx = make_session_context(
            lakehouse,
            partitions_in_range.clone(),
            SessionRange::Snapshot,
            self.view_factory.clone(),
            self.session_configurator.clone(),
            CallerContext::maintenance(),
        )
        .await
        .with_context(|| "make_session_context")?;

        let count_src_sql = self
            .count_src_query
            .replace("{begin}", &insert_range.begin.to_rfc3339())
            .replace("{end}", &insert_range.end.to_rfc3339());

        let extract_sql = self
            .extract_query
            .replace("{begin}", &insert_range.begin.to_rfc3339())
            .replace("{end}", &insert_range.end.to_rfc3339());

        Ok(Arc::new(
            fetch_sql_partition_spec(
                ctx,
                Arc::new(TrivialRecordBatchTransformer {}),
                self.get_time_bounds(),
                self.schema.clone(),
                count_src_sql,
                extract_sql,
                view_meta,
                insert_range,
                self.sort_order
                    .as_ref()
                    .map(|columns| columns.iter().map(|c| c.to_string()).collect()),
            )
            .await
            .with_context(|| "fetch_sql_partition_spec")?,
        ))
    }

    fn get_file_schema_hash(&self) -> Vec<u8> {
        let mut hasher = DefaultHasher::new();
        self.schema.hash(&mut hasher);
        hasher.finish().to_le_bytes().to_vec()
    }

    fn get_file_schema(&self) -> Arc<Schema> {
        self.schema.clone()
    }

    async fn jit_update(
        &self,
        lakehouse: Arc<LakehouseContext>,
        query_range: Option<TimeRange>,
    ) -> Result<()> {
        // `None` is a snapshot session, whose caller already refreshed the on-demand sources.
        let (true, Some(query_range)) = (self.is_on_demand(), query_range) else {
            return Ok(());
        };
        update_on_demand_view(
            lakehouse,
            Arc::new(self.clone()),
            &self.on_demand_sources,
            &self.extract_sources,
            &SnapshotScope::AllViews,
            self.max_jit_src_bytes,
            query_range,
        )
        .await
    }

    fn make_time_filter(&self, begin: DateTime<Utc>, end: DateTime<Utc>) -> Result<Vec<Expr>> {
        Ok(vec![
            col(&*self.min_event_time_column).lt_eq(lit(datetime_to_scalar(end))),
            col(&*self.max_event_time_column).gt_eq(lit(datetime_to_scalar(begin))),
        ])
    }

    fn get_time_bounds(&self) -> Arc<dyn DataFrameTimeBounds> {
        Arc::new(NamedColumnsTimeBounds::new(
            self.min_event_time_column.clone(),
            self.max_event_time_column.clone(),
        ))
    }

    async fn register_table(&self, ctx: &SessionContext, table: MaterializedView) -> Result<()> {
        let view_name = self.get_view_set_name().to_string();
        let partitions_table_name = format!("__{view_name}__partitions");
        ctx.register_table(
            TableReference::Bare {
                table: partitions_table_name.clone().into(),
            },
            Arc::new(table),
        )?;
        let df = ctx
            .sql(
                &self
                    .merge_partitions_query
                    .replace("{source}", &partitions_table_name),
            )
            .await?;
        ctx.register_table(
            TableReference::Bare {
                table: view_name.into(),
            },
            df.into_view(),
        )?;
        Ok(())
    }

    async fn merge_partitions(
        &self,
        lakehouse: Arc<LakehouseContext>,
        partitions_to_merge: Arc<Vec<Partition>>,
        partitions_all_views: Arc<PartitionCache>,
        insert_range: TimeRange,
    ) -> Result<MergeQueryResult> {
        // An all-empty source scans as an EmptyExec, whose SortExec is never elided -- taking the
        // ordered path there would trip the plan-shape check's memory-regression warning on every
        // quiet-day retry. So the ordered path additionally requires at least one non-empty input.
        let any_non_empty = partitions_to_merge.iter().any(|p| !p.is_empty());
        let merger = match &self.ordered_merger {
            Some(ordered_merger)
                if any_non_empty && self.all_inputs_certify(&partitions_to_merge) =>
            {
                ordered_merger
            }
            _ => &self.merger,
        };
        let res = merger
            .execute_merge_query(
                lakehouse,
                partitions_to_merge,
                partitions_all_views,
                insert_range,
            )
            .await;
        if let Err(e) = &res {
            error!("{e:?}");
        }
        res
    }

    fn get_merged_partition_sort_order(
        &self,
        partitions_to_merge: &[Partition],
    ) -> Option<Vec<String>> {
        if self.ordered_merger.is_some() && self.all_inputs_certify(partitions_to_merge) {
            self.sort_order
                .as_ref()
                .map(|columns| columns.iter().map(|c| c.to_string()).collect())
        } else {
            None
        }
    }

    fn get_scan_output_ordering(&self) -> ScanOrdering {
        match &self.sort_order {
            Some(columns) => ScanOrdering::PerFile {
                columns: sort_order_as_scan_columns(columns),
            },
            None => ScanOrdering::Unordered,
        }
    }

    fn get_update_group(&self) -> Option<i32> {
        self.update_group
    }

    fn requires_query_range(&self) -> bool {
        self.is_on_demand()
    }

    fn get_max_partition_time_delta(&self, strategy: &PartitionCreationStrategy) -> TimeDelta {
        match strategy {
            PartitionCreationStrategy::Abort | PartitionCreationStrategy::CreateFromSource => {
                self.max_partition_delta_from_source
            }
            PartitionCreationStrategy::MergeExisting(_partitions) => {
                self.max_partition_delta_from_merge
            }
        }
    }
}
