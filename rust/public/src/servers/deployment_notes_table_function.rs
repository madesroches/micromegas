use crate::settings::SettingsSource;
use async_trait::async_trait;
use datafusion::arrow::array::{ArrayRef, StringArray};
use datafusion::arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::catalog::{Session, TableFunctionArgs, TableFunctionImpl, TableProvider};
use datafusion::common::plan_err;
use datafusion::datasource::TableType;
use datafusion::datasource::memory::{DataSourceExec, MemorySourceConfig};
use datafusion::error::DataFusionError;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::prelude::{Expr, SessionContext};
use std::sync::Arc;

/// `deployment_notes()`: the operator-written markdown notes stored in the `deployment_notes`
/// setting, as one `body` row, or no row when unset or blank.
#[derive(Debug)]
pub struct DeploymentNotesTableFunction {
    settings: Arc<SettingsSource>,
}

impl DeploymentNotesTableFunction {
    pub fn new(settings: Arc<SettingsSource>) -> Self {
        Self { settings }
    }
}

impl TableFunctionImpl for DeploymentNotesTableFunction {
    fn call_with_args(
        &self,
        args: TableFunctionArgs,
    ) -> datafusion::error::Result<Arc<dyn TableProvider>> {
        if !args.exprs().is_empty() {
            return plan_err!("deployment_notes() takes no arguments");
        }
        Ok(Arc::new(DeploymentNotesTableProvider {
            settings: self.settings.clone(),
        }))
    }
}

#[derive(Debug)]
struct DeploymentNotesTableProvider {
    settings: Arc<SettingsSource>,
}

#[async_trait]
impl TableProvider for DeploymentNotesTableProvider {
    fn schema(&self) -> SchemaRef {
        Arc::new(Schema::new(vec![Field::new("body", DataType::Utf8, false)]))
    }

    fn table_type(&self) -> TableType {
        TableType::Temporary
    }

    async fn scan(
        &self,
        _state: &dyn Session,
        projection: Option<&Vec<usize>>,
        _filters: &[Expr],
        _limit: Option<usize>,
    ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
        // A load failure must fail the query: answering "no notes" would hide guidance that exists.
        let notes = self
            .settings
            .deployment_notes()
            .await
            .map_err(|e| DataFusionError::External(e.into()))?;
        let bodies: Vec<&str> = notes.iter().map(|n| &**n).collect();
        let columns: Vec<ArrayRef> = vec![Arc::new(StringArray::from(bodies))];
        let batch = RecordBatch::try_new(self.schema(), columns)
            .map_err(|e| DataFusionError::External(e.into()))?;
        let source = MemorySourceConfig::try_new(
            &[vec![batch]],
            self.schema(),
            projection.map(|v| v.to_owned()),
        )?;
        Ok(DataSourceExec::from_data_source(source))
    }
}

/// Registers `deployment_notes()` on `ctx`. Not admin-gated: the notes are for everyone who can
/// query.
pub fn register_deployment_notes(ctx: &SessionContext, settings: Arc<SettingsSource>) {
    ctx.register_udtf(
        "deployment_notes",
        Arc::new(DeploymentNotesTableFunction::new(settings)),
    );
}
