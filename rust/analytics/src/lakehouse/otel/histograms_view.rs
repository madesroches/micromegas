use super::{
    histograms_block_processor::OtelHistogramsBlockProcessor,
    histograms_table::otel_histograms_table_schema,
};
use crate::{
    metadata::find_process,
    time::{TimeRange, datetime_to_scalar},
};

use crate::lakehouse::{
    batch_update::PartitionCreationStrategy,
    block_partition_spec::{
        BlockPartitionSpec, BlockProcessor, BlockProcessorMap, SkipBlockProcessor,
    },
    dataframe_time_bounds::{DataFrameTimeBounds, NamedColumnsTimeBounds},
    jit_partitions::update_insert_time_jit_view,
    lakehouse_context::LakehouseContext,
    partition_cache::PartitionCache,
    partition_source_data::fetch_partition_source_data,
    partitioned_execution_plan::ScanOrdering,
    view::{PartitionSpec, View, ViewMetadata},
    view_factory::ViewMaker,
    write_partition::RetireMatch,
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use datafusion::{
    arrow::datatypes::Schema,
    logical_expr::{Between, Expr, col},
};
use micromegas_ingestion::web_ingestion_service::{FORMAT_OTLP_METRICS, FORMAT_TRANSIT};
use micromegas_tracing::info;
use micromegas_tracing::prelude::*;
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

const VIEW_SET_NAME: &str = "otel_histograms";
const SCHEMA_VERSION: u8 = 1;
lazy_static::lazy_static! {
    static ref TIME_COLUMN: Arc<String> = Arc::new( String::from("time"));
}

/// The `metrics` stream tag also covers native transit streams, which have no histogram rows;
/// skipping them explicitly avoids a warning per native block.
pub fn histograms_processors() -> Arc<BlockProcessorMap> {
    let mut m: BlockProcessorMap = HashMap::new();
    m.insert(
        FORMAT_OTLP_METRICS,
        Arc::new(OtelHistogramsBlockProcessor {}) as Arc<dyn BlockProcessor>,
    );
    m.insert(
        FORMAT_TRANSIT,
        Arc::new(SkipBlockProcessor {}) as Arc<dyn BlockProcessor>,
    );
    Arc::new(m)
}

#[derive(Debug)]
pub struct OtelHistogramsViewMaker {}

impl ViewMaker for OtelHistogramsViewMaker {
    fn make_view(&self, view_instance_id: &str) -> Result<Arc<dyn View>> {
        Ok(Arc::new(OtelHistogramsView::new(view_instance_id)?))
    }

    fn get_schema_hash(&self) -> Vec<u8> {
        vec![SCHEMA_VERSION]
    }

    fn get_schema(&self) -> Arc<Schema> {
        Arc::new(otel_histograms_table_schema())
    }

    fn get_scan_output_ordering(&self) -> ScanOrdering {
        ScanOrdering::Unordered
    }
}

#[derive(Clone, Debug)]
pub struct OtelHistogramsView {
    view_set_name: Arc<String>,
    view_instance_id: Arc<String>,
    process_id: Option<sqlx::types::Uuid>,
}

impl OtelHistogramsView {
    pub fn new(view_instance_id: &str) -> Result<Self> {
        let process_id = if view_instance_id == "global" {
            None
        } else {
            Some(Uuid::parse_str(view_instance_id).with_context(|| "Uuid::parse_str")?)
        };
        Ok(Self {
            view_set_name: Arc::new(String::from(VIEW_SET_NAME)),
            view_instance_id: Arc::new(view_instance_id.into()),
            process_id,
        })
    }
}

#[async_trait]
impl View for OtelHistogramsView {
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
        if *self.view_instance_id != "global" {
            anyhow::bail!("not supported for jit queries... should it?");
        }
        let source_data = Arc::new(
            fetch_partition_source_data(
                lakehouse.clone(),
                existing_partitions,
                insert_range,
                "metrics",
            )
            .await
            .with_context(|| "fetch_partition_source_data")?,
        );
        Ok(Arc::new(BlockPartitionSpec {
            view_metadata: ViewMetadata {
                view_set_name: self.view_set_name.clone(),
                view_instance_id: self.view_instance_id.clone(),
                file_schema_hash: self.get_file_schema_hash(),
            },
            schema: self.get_file_schema(),
            insert_range,
            source_data,
            block_processors: histograms_processors(),
            retire_match: RetireMatch::Containment,
            same_run_ranges: vec![],
        }))
    }

    fn get_file_schema_hash(&self) -> Vec<u8> {
        vec![SCHEMA_VERSION]
    }

    fn get_file_schema(&self) -> Arc<Schema> {
        Arc::new(otel_histograms_table_schema())
    }

    #[span_fn]
    async fn jit_update(
        &self,
        lakehouse: Arc<LakehouseContext>,
        query_range: Option<TimeRange>,
    ) -> Result<()> {
        if *self.view_instance_id == "global" {
            // this view instance is updated using the deamon
            return Ok(());
        }
        info!("find_process");
        let process = Arc::new(
            find_process(
                &lakehouse.lake().db_pool,
                &self
                    .process_id
                    .with_context(|| "getting a view's process_id")?,
                &lakehouse.default_audience(),
            )
            .await
            .with_context(|| "find_process")?,
        );

        //todo: use last_update_time in process
        let query_range =
            query_range.unwrap_or_else(|| TimeRange::new(process.start_time, chrono::Utc::now()));

        update_insert_time_jit_view(
            lakehouse,
            Arc::new(self.clone()),
            process,
            query_range,
            "metrics",
            histograms_processors(),
        )
        .await
    }

    fn make_time_filter(&self, begin: DateTime<Utc>, end: DateTime<Utc>) -> Result<Vec<Expr>> {
        Ok(vec![Expr::Between(Between::new(
            col("time").into(),
            false,
            Expr::Literal(datetime_to_scalar(begin), None).into(),
            Expr::Literal(datetime_to_scalar(end), None).into(),
        ))])
    }

    fn get_time_bounds(&self) -> Arc<dyn DataFrameTimeBounds> {
        Arc::new(NamedColumnsTimeBounds::new(
            TIME_COLUMN.clone(),
            TIME_COLUMN.clone(),
        ))
    }

    fn get_update_group(&self) -> Option<i32> {
        if *(self.get_view_instance_id()) == "global" {
            Some(2000)
        } else {
            None
        }
    }

    fn get_max_partition_time_delta(&self, _strategy: &PartitionCreationStrategy) -> TimeDelta {
        TimeDelta::hours(1)
    }
}
