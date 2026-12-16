//! Offline (no live DB) tests for `BlockPartitionSpec::write_file`: the file lands in the object
//! store and the returned `Partition` is unregistered.

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use datafusion::arrow::array::{Int64Array, RecordBatch};
use datafusion::arrow::datatypes::{DataType, Field, Schema};
use micromegas_analytics::lakehouse::block_partition_spec::{BlockPartitionSpec, BlockProcessor};
use micromegas_analytics::lakehouse::partition_source_data::{
    PartitionSourceBlock, SourceDataBlocksInMemory,
};
use micromegas_analytics::lakehouse::view::{PartitionSpec, ViewMetadata};
use micromegas_analytics::lakehouse::write_partition::{
    DEFAULT_ROW_GROUP_FLUSH_MB, PartitionRowSet, RetireMatch,
};
use micromegas_analytics::metadata::{ProcessMetadata, StreamMetadata};
use micromegas_analytics::response_writer::ResponseWriter;
use micromegas_analytics::time::TimeRange;
use micromegas_ingestion::data_lake_connection::DataLakeConnection;
use micromegas_telemetry::blob_storage::BlobStorage;
use micromegas_telemetry::types::block::BlockMetadata;
use object_store::ObjectStoreExt;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug)]
struct OneRowProcessor;

#[async_trait]
impl BlockProcessor for OneRowProcessor {
    async fn process(
        &self,
        _blob_storage: Arc<BlobStorage>,
        src_block: Arc<PartitionSourceBlock>,
    ) -> Result<Option<PartitionRowSet>> {
        let insert_time = src_block.block.insert_time;
        let rows = RecordBatch::try_new(
            test_schema(),
            vec![Arc::new(Int64Array::from(vec![
                src_block.block.nb_objects as i64,
            ]))],
        )?;
        Ok(Some(PartitionRowSet::new(
            TimeRange::new(insert_time, insert_time),
            rows,
            None,
        )))
    }
}

fn test_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]))
}

fn make_block(insert_time: DateTime<Utc>, format: &str) -> Arc<PartitionSourceBlock> {
    let process_id = uuid::Uuid::new_v4();
    let stream_id = uuid::Uuid::new_v4();
    let block = BlockMetadata {
        block_id: uuid::Uuid::new_v4(),
        stream_id,
        process_id,
        begin_time: insert_time,
        end_time: insert_time,
        begin_ticks: 0,
        end_ticks: 100,
        nb_objects: 3,
        payload_size: 1,
        object_offset: 0,
        insert_time,
    };
    let stream = Arc::new(StreamMetadata {
        process_id,
        stream_id,
        dependencies_metadata: vec![],
        objects_metadata: vec![],
        tags: vec![],
        properties: Arc::new(vec![]),
    });
    let process = Arc::new(ProcessMetadata {
        process_id,
        exe: "test".to_owned(),
        username: "test".to_owned(),
        realname: "test".to_owned(),
        computer: "test".to_owned(),
        distro: "test".to_owned(),
        cpu_brand: "test".to_owned(),
        tsc_frequency: 1_000_000_000,
        start_time: insert_time,
        start_ticks: 0,
        parent_process_id: None,
        properties: Arc::new(vec![]),
        audience: Arc::from("public"),
    });
    Arc::new(PartitionSourceBlock {
        block,
        stream,
        process,
        format: format.to_owned(),
    })
}

fn offline_lake() -> Arc<DataLakeConnection> {
    let db_pool = sqlx::PgPool::connect_lazy("postgres://user:pass@127.0.0.1:1/db")
        .expect("connect_lazy should not touch the network");
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let blob_storage = Arc::new(BlobStorage::new(
        store,
        object_store::path::Path::from("lakehouse"),
    ));
    Arc::new(DataLakeConnection::new(db_pool, blob_storage))
}

fn make_spec(
    blocks: Vec<Arc<PartitionSourceBlock>>,
    insert_range: TimeRange,
) -> BlockPartitionSpec {
    let mut processors: HashMap<&'static str, Arc<dyn BlockProcessor>> = HashMap::new();
    processors.insert("test", Arc::new(OneRowProcessor));
    BlockPartitionSpec {
        view_metadata: ViewMetadata {
            view_set_name: Arc::new("test_view".to_owned()),
            view_instance_id: Arc::new("test_instance".to_owned()),
            file_schema_hash: vec![1],
        },
        schema: test_schema(),
        insert_range,
        source_data: Arc::new(SourceDataBlocksInMemory {
            blocks,
            block_ids_hash: 6_i64.to_le_bytes().to_vec(),
        }),
        block_processors: Arc::new(processors),
        retire_match: RetireMatch::Containment,
        same_run_ranges: vec![],
    }
}

#[tokio::test]
async fn write_file_returns_an_unregistered_partition_whose_file_exists() {
    let lake = offline_lake();
    let begin = Utc::now();
    let end = begin + TimeDelta::seconds(5);
    let spec = make_spec(
        vec![make_block(begin, "test"), make_block(end, "test")],
        TimeRange::new(begin, end),
    );
    let partition = spec
        .write_file(
            lake.clone(),
            Arc::new(ResponseWriter::new(None)),
            DEFAULT_ROW_GROUP_FLUSH_MB * 1024 * 1024,
        )
        .await
        .expect("write_file");
    assert_eq!(partition.insert_time_range, TimeRange::new(begin, end));
    assert_eq!(partition.source_data_hash, 6_i64.to_le_bytes().to_vec());
    assert_eq!(partition.num_rows, 2);
    let file_path = partition.file_path.expect("file path");
    lake.blob_storage
        .inner()
        .head(&object_store::path::Path::from(file_path.as_str()))
        .await
        .expect("the written file exists in the store");
}

#[tokio::test]
async fn write_file_skips_a_block_with_no_processor_for_its_format() {
    let lake = offline_lake();
    let begin = Utc::now();
    let end = begin + TimeDelta::seconds(5);
    let spec = make_spec(
        vec![make_block(begin, "test"), make_block(end, "unknown")],
        TimeRange::new(begin, end),
    );
    let partition = spec
        .write_file(
            lake,
            Arc::new(ResponseWriter::new(None)),
            DEFAULT_ROW_GROUP_FLUSH_MB * 1024 * 1024,
        )
        .await
        .expect("write_file");
    assert_eq!(partition.num_rows, 1);
}
