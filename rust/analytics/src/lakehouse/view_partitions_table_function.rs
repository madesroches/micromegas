use super::{
    audience_guard::{AudienceGuard, IdKind},
    partition::Partition,
    partition_cache::QueryPartitionProvider,
    view_factory::ViewFactory,
};
use crate::{
    dfext::expressions::exp_to_string, dfext::expressions::exp_to_timestamp, time::TimeRange,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use datafusion::{
    arrow::{
        array::{
            ArrayRef, BinaryArray, Int64Array, ListBuilder, RecordBatch, StringArray,
            StringBuilder, TimestampNanosecondArray,
        },
        datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit},
    },
    catalog::{Session, TableFunctionArgs, TableFunctionImpl, TableProvider},
    common::plan_err,
    datasource::{
        TableType,
        memory::{DataSourceExec, MemorySourceConfig},
    },
    error::DataFusionError,
    physical_plan::ExecutionPlan,
    prelude::Expr,
};
use std::sync::Arc;
use uuid::Uuid;

/// `view_partitions_for_insert_range(view_set_name, view_instance_id, begin, end)` lists the
/// partitions of a view instance, under its current file schema, whose insert range overlaps
/// `[begin, end)`, each whole. The rows come from the session's partition provider, so a probe's
/// count session reads the snapshot its extract reads and runs no query.
///
/// Like `list_partitions`, the call-level [`AudienceGuard`] only omits rows it may not show.
#[derive(Debug)]
pub struct ViewPartitionsTableFunction {
    part_provider: Arc<dyn QueryPartitionProvider>,
    view_factory: Arc<ViewFactory>,
    guard: Arc<AudienceGuard>,
}

impl ViewPartitionsTableFunction {
    pub fn new(
        part_provider: Arc<dyn QueryPartitionProvider>,
        view_factory: Arc<ViewFactory>,
        guard: Arc<AudienceGuard>,
    ) -> Self {
        Self {
            part_provider,
            view_factory,
            guard,
        }
    }
}

impl TableFunctionImpl for ViewPartitionsTableFunction {
    fn call_with_args(
        &self,
        args: TableFunctionArgs,
    ) -> datafusion::error::Result<Arc<dyn TableProvider>> {
        let exprs = args.exprs();
        let usage = "view_partitions_for_insert_range(view_set_name, view_instance_id, begin, end)";
        if exprs.len() != 4 {
            return plan_err!("{usage} takes 4 arguments, given {}", exprs.len());
        }
        let view_set_name = exp_to_string(&exprs[0])
            .map_err(|e| DataFusionError::Plan(format!("{usage}: view_set_name: {e}")))?;
        let view_instance_id = exp_to_string(&exprs[1])
            .map_err(|e| DataFusionError::Plan(format!("{usage}: view_instance_id: {e}")))?;
        let begin = exp_to_timestamp(&exprs[2])
            .map_err(|e| DataFusionError::Plan(format!("{usage}: begin: {e}")))?;
        let end = exp_to_timestamp(&exprs[3])
            .map_err(|e| DataFusionError::Plan(format!("{usage}: end: {e}")))?;

        let view = if view_instance_id == "global" {
            self.view_factory
                .get_global_view(&view_set_name)
                .ok_or_else(|| {
                    DataFusionError::Plan(format!(
                        "view_partitions_for_insert_range: no global view set '{view_set_name}'"
                    ))
                })?
        } else {
            self.view_factory
                .make_view(&view_set_name, &view_instance_id)
                .map_err(|e| DataFusionError::Plan(format!("error making view {e:?}")))?
        };
        Ok(Arc::new(ViewPartitionsTableProvider {
            part_provider: self.part_provider.clone(),
            guard: self.guard.clone(),
            view_set_name,
            view_instance_id,
            insert_range: TimeRange::new(begin, end),
            file_schema_hash: view.get_file_schema_hash(),
        }))
    }
}

#[derive(Debug)]
struct ViewPartitionsTableProvider {
    part_provider: Arc<dyn QueryPartitionProvider>,
    guard: Arc<AudienceGuard>,
    view_set_name: String,
    view_instance_id: String,
    insert_range: TimeRange,
    file_schema_hash: Vec<u8>,
}

fn timestamp_field(name: &str, nullable: bool) -> Field {
    Field::new(
        name,
        DataType::Timestamp(TimeUnit::Nanosecond, Some("+00:00".into())),
        nullable,
    )
}

fn schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("view_set_name", DataType::Utf8, false),
        Field::new("view_instance_id", DataType::Utf8, false),
        timestamp_field("begin_insert_time", false),
        timestamp_field("end_insert_time", false),
        timestamp_field("min_event_time", true),
        timestamp_field("max_event_time", true),
        timestamp_field("updated", false),
        Field::new("file_path", DataType::Utf8, true),
        Field::new("file_size", DataType::Int64, false),
        Field::new("file_schema_hash", DataType::Binary, false),
        Field::new("source_data_hash", DataType::Binary, false),
        Field::new("num_rows", DataType::Int64, false),
        Field::new(
            "sort_order",
            DataType::List(Arc::new(Field::new("tag", DataType::Utf8, false))),
            true,
        ),
        timestamp_field("max_sort_key_time", true),
    ]))
}

fn nanos(t: DateTime<Utc>) -> datafusion::error::Result<i64> {
    t.timestamp_nanos_opt()
        .ok_or_else(|| DataFusionError::Execution(format!("timestamp {t} out of range")))
}

fn timestamps(values: Vec<Option<i64>>) -> ArrayRef {
    Arc::new(TimestampNanosecondArray::from(values).with_timezone("+00:00"))
}

fn partitions_to_batch(partitions: &[Partition]) -> datafusion::error::Result<RecordBatch> {
    let opt_nanos = |t: Option<DateTime<Utc>>| t.map(nanos).transpose();
    let mut sort_orders = ListBuilder::new(StringBuilder::new()).with_field(Arc::new(Field::new(
        "tag",
        DataType::Utf8,
        false,
    )));
    for p in partitions {
        match &p.sort_order {
            Some(tags) => {
                for tag in tags {
                    sort_orders.values().append_value(tag);
                }
                sort_orders.append(true);
            }
            None => sort_orders.append(false),
        }
    }
    let columns: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(
            partitions
                .iter()
                .map(|p| p.view_metadata.view_set_name.as_str()),
        )),
        Arc::new(StringArray::from_iter_values(
            partitions
                .iter()
                .map(|p| p.view_metadata.view_instance_id.as_str()),
        )),
        timestamps(
            partitions
                .iter()
                .map(|p| nanos(p.begin_insert_time()).map(Some))
                .collect::<datafusion::error::Result<_>>()?,
        ),
        timestamps(
            partitions
                .iter()
                .map(|p| nanos(p.end_insert_time()).map(Some))
                .collect::<datafusion::error::Result<_>>()?,
        ),
        timestamps(
            partitions
                .iter()
                .map(|p| opt_nanos(p.min_event_time()))
                .collect::<datafusion::error::Result<_>>()?,
        ),
        timestamps(
            partitions
                .iter()
                .map(|p| opt_nanos(p.max_event_time()))
                .collect::<datafusion::error::Result<_>>()?,
        ),
        timestamps(
            partitions
                .iter()
                .map(|p| nanos(p.updated).map(Some))
                .collect::<datafusion::error::Result<_>>()?,
        ),
        Arc::new(StringArray::from_iter(
            partitions.iter().map(|p| p.file_path.as_deref()),
        )),
        Arc::new(Int64Array::from_iter_values(
            partitions.iter().map(|p| p.file_size),
        )),
        Arc::new(BinaryArray::from_iter_values(
            partitions
                .iter()
                .map(|p| p.view_metadata.file_schema_hash.as_slice()),
        )),
        Arc::new(BinaryArray::from_iter_values(
            partitions.iter().map(|p| p.source_data_hash.as_slice()),
        )),
        Arc::new(Int64Array::from_iter_values(
            partitions.iter().map(|p| p.num_rows),
        )),
        Arc::new(sort_orders.finish()),
        timestamps(
            partitions
                .iter()
                .map(|p| opt_nanos(p.max_sort_key_time()))
                .collect::<datafusion::error::Result<_>>()?,
        ),
    ];
    Ok(RecordBatch::try_new(schema(), columns)?)
}

impl ViewPartitionsTableProvider {
    /// `list_partitions`' rule: `'global'` rows only when `global_rows_visible`, a UUID instance
    /// only when readable, anything else never.
    async fn readable(&self) -> datafusion::error::Result<bool> {
        if self.view_instance_id == "global" {
            return Ok(self.guard.global_rows_visible(&self.view_set_name));
        }
        let Ok(id) = Uuid::parse_str(&self.view_instance_id) else {
            return Ok(false);
        };
        Ok(self
            .guard
            .readable_ids(&[id], IdKind::ProcessOrStream)
            .await?
            .contains(&id))
    }
}

#[async_trait]
impl TableProvider for ViewPartitionsTableProvider {
    fn schema(&self) -> SchemaRef {
        schema()
    }

    fn table_type(&self) -> TableType {
        TableType::Temporary
    }

    async fn scan(
        &self,
        _state: &dyn Session,
        projection: Option<&Vec<usize>>,
        _filters: &[Expr],
        limit: Option<usize>,
    ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
        let mut partitions = if self.readable().await? {
            self.part_provider
                .fetch_insert_range(
                    &self.view_set_name,
                    &self.view_instance_id,
                    self.insert_range,
                    self.file_schema_hash.clone(),
                )
                .await
                .map_err(|e| DataFusionError::External(e.into()))?
        } else {
            vec![]
        };
        if let Some(n) = limit {
            partitions.truncate(n);
        }
        let source = MemorySourceConfig::try_new(
            &[vec![partitions_to_batch(&partitions)?]],
            self.schema(),
            projection.map(|v| v.to_owned()),
        )?;
        Ok(DataSourceExec::from_data_source(source))
    }
}
