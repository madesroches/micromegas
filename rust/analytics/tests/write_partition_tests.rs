use chrono::{DateTime, TimeDelta, Utc};
use datafusion::arrow::array::{
    Array, DictionaryArray, Int32Array, Int64Array, ListArray, RecordBatch, StringArray,
};
use datafusion::arrow::datatypes::Int32Type;
use datafusion::arrow::datatypes::{DataType, Field, Schema};
use datafusion::execution::runtime_env::RuntimeEnv;
use datafusion::parquet::arrow::AsyncArrowWriter;
use datafusion::parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use futures::StreamExt;
use futures::stream::BoxStream;
use micromegas_analytics::lakehouse::async_parquet_writer::AsyncParquetWriter;
use micromegas_analytics::lakehouse::lakehouse_context::LakehouseContext;
use micromegas_analytics::lakehouse::metadata_cache::MetadataCache;
use micromegas_analytics::lakehouse::view::ViewMetadata;
use micromegas_analytics::lakehouse::write_partition::{
    DEFAULT_ROW_GROUP_FLUSH_MB, DefaultPartitionWriteConfig, LockPurpose, PartitionRowSet,
    PartitionWriteConfigSource, estimate_row_sizes, partition_lock_key, refresh_lock_delay,
    slice_ranges, write_partition_file, write_rows_and_track_times,
};
use micromegas_analytics::response_writer::ResponseWriter;
use micromegas_analytics::time::TimeRange;
use micromegas_ingestion::data_lake_connection::DataLakeConnection;
use micromegas_telemetry::blob_storage::BlobStorage;
use object_store::ObjectStoreExt;
use object_store::buffered::BufWriter;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use sqlx::postgres::PgPoolOptions;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, atomic::AtomicI64};
use std::time::Duration;

fn one_column_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![Field::new("x", DataType::Int32, false)]))
}

/// Same single `x: Int32` column, but declared nullable -- used by the nullability-guard tests
/// below to build a batch `RecordBatch::try_new` itself would accept (a null under a *declared*
/// non-nullable field is what the guard added in `write_partition.rs` exists to catch instead).
fn nullable_one_column_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![Field::new("x", DataType::Int32, true)]))
}

fn make_arrow_writer() -> AsyncArrowWriter<AsyncParquetWriter> {
    make_arrow_writer_with_schema(one_column_schema())
}

fn make_arrow_writer_with_schema(schema: Arc<Schema>) -> AsyncArrowWriter<AsyncParquetWriter> {
    make_arrow_writer_with_store(schema).0
}

/// Also returns the store and path so a test can read the written file back.
fn make_arrow_writer_with_store(
    schema: Arc<Schema>,
) -> (AsyncArrowWriter<AsyncParquetWriter>, Arc<InMemory>, Path) {
    let store = Arc::new(InMemory::new());
    let path = Path::from("test/output.parquet");
    let byte_counter = Arc::new(AtomicI64::new(0));
    let buf_writer = BufWriter::new(store.clone(), path.clone());
    let parquet_writer = AsyncParquetWriter::new(buf_writer, byte_counter);
    let writer =
        AsyncArrowWriter::try_new(parquet_writer, schema, None).expect("AsyncArrowWriter::try_new");
    (writer, store, path)
}

/// A one-row, one-column (`x: Int32`) batch matching `make_arrow_writer`'s schema.
fn make_row_set(
    rows_time_range: TimeRange,
    max_sort_key_time: Option<DateTime<Utc>>,
) -> PartitionRowSet {
    let rows = RecordBatch::try_new(
        one_column_schema(),
        vec![Arc::new(Int32Array::from(vec![1]))],
    )
    .expect("building one-column batch");
    PartitionRowSet::new(rows_time_range, rows, max_sort_key_time)
}

/// A one-row, one-column (`x: Int32`) batch carrying a `NULL` -- built under
/// `nullable_one_column_schema()` so `RecordBatch::try_new` itself accepts it (see that
/// function's doc comment).
fn make_row_set_with_null(rows_time_range: TimeRange) -> PartitionRowSet {
    let rows = RecordBatch::try_new(
        nullable_one_column_schema(),
        vec![Arc::new(Int32Array::from(vec![None::<i32>]))],
    )
    .expect("building one-column nullable batch with a null");
    PartitionRowSet::new(rows_time_range, rows, None)
}

#[tokio::test]
async fn test_write_rows_propagates_err_from_channel() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<PartitionRowSet, anyhow::Error>>(1);
    tx.send(Err(anyhow::anyhow!("injected error")))
        .await
        .expect("send");
    drop(tx);

    let logger: Arc<dyn micromegas_analytics::response_writer::Logger> =
        Arc::new(ResponseWriter::new(None));
    let mut arrow_writer = make_arrow_writer();
    let result = write_rows_and_track_times(
        &mut rx,
        &mut arrow_writer,
        &one_column_schema(),
        &logger,
        "test",
        DEFAULT_ROW_GROUP_FLUSH_MB * 1024 * 1024,
    )
    .await;

    assert!(result.is_err(), "expected Err from channel poison");
    let msg = format!("{:?}", result.unwrap_err());
    assert!(
        msg.contains("injected error"),
        "error should contain original message; got: {msg}"
    );
}

/// `write_rows_and_track_times`'s `max_sort_key_time` fold must be a running `max`, not "last row
/// set wins" -- `BlockPartitionSpec` streams row sets *out of order* via `buffer_unordered`, so
/// "last wins" would be actively wrong there. Sends three `Some` row sets out of increasing order
/// through a channel wide enough to avoid the `channel(1)` deadlock the other test in this file
/// sidesteps by sending before the consumer runs.
#[tokio::test]
async fn write_rows_folds_a_running_max_not_last_row_set_wins() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<PartitionRowSet, anyhow::Error>>(8);
    let t0 = Utc::now();
    // Sent out of order and not matching arrival order: the highest value (t0+30s) is sent
    // second, not last, so "last row set wins" would wrongly report t0+10s.
    let rows = vec![
        make_row_set(
            TimeRange::new(t0, t0 + TimeDelta::seconds(1)),
            Some(t0 + TimeDelta::seconds(20)),
        ),
        make_row_set(
            TimeRange::new(t0, t0 + TimeDelta::seconds(1)),
            Some(t0 + TimeDelta::seconds(30)),
        ),
        make_row_set(
            TimeRange::new(t0, t0 + TimeDelta::seconds(1)),
            Some(t0 + TimeDelta::seconds(10)),
        ),
    ];
    for row_set in rows {
        tx.send(Ok(row_set)).await.expect("send");
    }
    drop(tx);

    let logger: Arc<dyn micromegas_analytics::response_writer::Logger> =
        Arc::new(ResponseWriter::new(None));
    let mut arrow_writer = make_arrow_writer();
    let result = write_rows_and_track_times(
        &mut rx,
        &mut arrow_writer,
        &one_column_schema(),
        &logger,
        "test",
        DEFAULT_ROW_GROUP_FLUSH_MB * 1024 * 1024,
    )
    .await
    .expect("write_rows_and_track_times should succeed");

    assert_eq!(
        result.max_sort_key_time,
        Some(t0 + TimeDelta::seconds(30)),
        "the folded value must be the running max across all row sets, not the last one sent"
    );
}

/// A single `None` among several `Some` row sets must poison the partition-level
/// `max_sort_key_time` to `None` -- the soundness rule that lets a scan check trust the recorded
/// bound only when *every* row set actually carried one.
#[tokio::test]
async fn write_rows_none_row_set_poisons_max_sort_key_time() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<PartitionRowSet, anyhow::Error>>(8);
    let t0 = Utc::now();
    let rows = vec![
        make_row_set(
            TimeRange::new(t0, t0 + TimeDelta::seconds(1)),
            Some(t0 + TimeDelta::seconds(20)),
        ),
        make_row_set(TimeRange::new(t0, t0 + TimeDelta::seconds(1)), None),
        make_row_set(
            TimeRange::new(t0, t0 + TimeDelta::seconds(1)),
            Some(t0 + TimeDelta::seconds(30)),
        ),
    ];
    for row_set in rows {
        tx.send(Ok(row_set)).await.expect("send");
    }
    drop(tx);

    let logger: Arc<dyn micromegas_analytics::response_writer::Logger> =
        Arc::new(ResponseWriter::new(None));
    let mut arrow_writer = make_arrow_writer();
    let result = write_rows_and_track_times(
        &mut rx,
        &mut arrow_writer,
        &one_column_schema(),
        &logger,
        "test",
        DEFAULT_ROW_GROUP_FLUSH_MB * 1024 * 1024,
    )
    .await
    .expect("write_rows_and_track_times should succeed");

    assert_eq!(
        result.max_sort_key_time, None,
        "a single None row set must poison the partition-level value to None, even though every \
         other row set carried Some"
    );
}

/// The nullability guard turns a `NULL` slipping under a declared non-nullable column into a
/// loud write failure instead of a silently `""`-labelled row. The batch itself is built under a
/// *nullable* schema (so `RecordBatch::try_new` doesn't reject the null first, per this file's
/// `make_row_set_with_null` doc comment), while the `file_schema` handed to
/// `write_rows_and_track_times` declares the same column NOT NULL -- exactly the mismatch a bug
/// in an extraction site's `COALESCE`, or any future producer that bypasses it, would produce
/// against a view's declared schema.
#[tokio::test]
async fn write_rows_rejects_null_under_declared_non_nullable_column() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<PartitionRowSet, anyhow::Error>>(1);
    let t0 = Utc::now();
    tx.send(Ok(make_row_set_with_null(TimeRange::new(
        t0,
        t0 + TimeDelta::seconds(1),
    ))))
    .await
    .expect("send");
    drop(tx);

    let logger: Arc<dyn micromegas_analytics::response_writer::Logger> =
        Arc::new(ResponseWriter::new(None));
    let mut arrow_writer = make_arrow_writer();
    let result = write_rows_and_track_times(
        &mut rx,
        &mut arrow_writer,
        &one_column_schema(),
        &logger,
        "test",
        DEFAULT_ROW_GROUP_FLUSH_MB * 1024 * 1024,
    )
    .await;

    let err = result.expect_err("a NULL under a declared NOT NULL column must fail the write");
    let msg = format!("{err:#}");
    assert!(
        msg.contains('x'),
        "the error must name the offending column; got: {msg}"
    );
}

/// The mirror image of the test above: the same batch (a `NULL` under `x`) succeeds when the
/// declared `file_schema` also marks the column nullable -- the guard only ever rejects a
/// mismatch, never nullability itself.
#[tokio::test]
async fn write_rows_accepts_null_when_field_declared_nullable() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<PartitionRowSet, anyhow::Error>>(1);
    let t0 = Utc::now();
    tx.send(Ok(make_row_set_with_null(TimeRange::new(
        t0,
        t0 + TimeDelta::seconds(1),
    ))))
    .await
    .expect("send");
    drop(tx);

    let logger: Arc<dyn micromegas_analytics::response_writer::Logger> =
        Arc::new(ResponseWriter::new(None));
    let mut arrow_writer = make_arrow_writer_with_schema(nullable_one_column_schema());
    write_rows_and_track_times(
        &mut rx,
        &mut arrow_writer,
        &nullable_one_column_schema(),
        &logger,
        "test",
        DEFAULT_ROW_GROUP_FLUSH_MB * 1024 * 1024,
    )
    .await
    .expect("a NULL under a declared nullable column must succeed");
}

/// Delegates to an `InMemory` store and counts deletes (`delete` is routed through
/// `delete_stream` in object_store 0.13).
#[derive(Debug)]
struct DeleteCountingStore {
    inner: Arc<InMemory>,
    deletes: Arc<AtomicUsize>,
}

impl std::fmt::Display for DeleteCountingStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DeleteCountingStore({})", self.inner)
    }
}

#[async_trait::async_trait]
impl ObjectStore for DeleteCountingStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        let deletes = self.deletes.clone();
        self.inner
            .delete_stream(locations)
            .inspect(move |_| {
                deletes.fetch_add(1, Ordering::SeqCst);
            })
            .boxed()
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// A lake whose Postgres pool can never connect: any query fails after a short acquire timeout.
fn make_unreachable_lake() -> (DataLakeConnection, Arc<InMemory>, Arc<AtomicUsize>) {
    let inner = Arc::new(InMemory::new());
    let deletes = Arc::new(AtomicUsize::new(0));
    let store = Arc::new(DeleteCountingStore {
        inner: inner.clone(),
        deletes: deletes.clone(),
    });
    let blob_storage = Arc::new(BlobStorage::new(store, Path::default()));
    let pool = PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(50))
        .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
        .expect("lazy pool creation is infallible");
    (DataLakeConnection::new(pool, blob_storage), inner, deletes)
}

fn test_view_metadata() -> ViewMetadata {
    ViewMetadata {
        view_set_name: Arc::new("test_view".to_string()),
        view_instance_id: Arc::new("global".to_string()),
        file_schema_hash: vec![0],
    }
}

async fn run_write_partition_file(
    lake: &DataLakeConnection,
    rx: tokio::sync::mpsc::Receiver<Result<PartitionRowSet, anyhow::Error>>,
) -> anyhow::Result<micromegas_analytics::lakehouse::partition::Partition> {
    let t0 = Utc::now();
    let logger: Arc<dyn micromegas_analytics::response_writer::Logger> =
        Arc::new(ResponseWriter::new(None));
    write_partition_file(
        lake,
        test_view_metadata(),
        one_column_schema(),
        TimeRange::new(t0, t0 + TimeDelta::seconds(1)),
        vec![],
        None,
        rx,
        logger,
        DEFAULT_ROW_GROUP_FLUSH_MB * 1024 * 1024,
    )
    .await
}

#[tokio::test]
async fn empty_partition_without_row_sets_touches_neither_store_nor_db() {
    let (lake, inner, deletes) = make_unreachable_lake();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<PartitionRowSet, anyhow::Error>>(1);
    drop(tx);

    let partition = run_write_partition_file(&lake, rx)
        .await
        .expect("an empty partition needs no DB round trip");

    assert!(partition.file_path.is_none());
    assert_eq!(partition.num_rows, 0);
    assert_eq!(inner.list(None).count().await, 0);
    assert_eq!(deletes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn zero_row_file_is_deleted_inline_when_cleanup_registration_fails() {
    let (lake, inner, deletes) = make_unreachable_lake();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<PartitionRowSet, anyhow::Error>>(1);
    let t0 = Utc::now();
    let empty_rows = RecordBatch::new_empty(one_column_schema());
    tx.send(Ok(PartitionRowSet::new(
        TimeRange::new(t0, t0 + TimeDelta::seconds(1)),
        empty_rows,
        None,
    )))
    .await
    .expect("send");
    drop(tx);

    let err = run_write_partition_file(&lake, rx)
        .await
        .expect_err("registering the file for cleanup needs the unreachable DB");

    assert!(
        format!("{err:#}").contains("temporary files for cleanup"),
        "unexpected error: {err:#}"
    );
    assert_eq!(inner.list(None).count().await, 0);
    assert_eq!(deletes.load(Ordering::SeqCst), 1);
}

#[test]
fn refresh_lock_delay_doubles_up_to_the_cap() {
    assert_eq!(refresh_lock_delay(0, 1.0), Duration::from_millis(50));
    assert_eq!(refresh_lock_delay(0, 0.0), Duration::from_millis(25));
    assert_eq!(refresh_lock_delay(1, 1.0), Duration::from_millis(100));
    assert_eq!(refresh_lock_delay(2, 1.0), Duration::from_millis(200));
    assert_eq!(refresh_lock_delay(5, 1.0), Duration::from_millis(1600));
    assert_eq!(refresh_lock_delay(6, 1.0), Duration::from_secs(2));
    assert_eq!(refresh_lock_delay(6, 0.0), Duration::from_secs(1));
    assert_eq!(refresh_lock_delay(63, 1.0), Duration::from_secs(2));
    assert_eq!(refresh_lock_delay(u32::MAX, 1.0), Duration::from_secs(2));
}

#[test]
fn lock_purposes_do_not_share_keys() {
    let begin = DateTime::<Utc>::UNIX_EPOCH;
    let end = begin + TimeDelta::hours(1);
    let insert = partition_lock_key(LockPurpose::Insert, "blocks", "pid", begin, end);
    let refresh = partition_lock_key(LockPurpose::Refresh, "blocks", "pid", begin, end);
    assert_ne!(insert, refresh);
    assert_eq!(
        insert,
        partition_lock_key(LockPurpose::Insert, "blocks", "pid", begin, end)
    );
}

#[derive(Debug)]
struct FixedFlushBytes(usize);

#[async_trait::async_trait]
impl PartitionWriteConfigSource for FixedFlushBytes {
    async fn row_group_flush_bytes(&self) -> anyhow::Result<usize> {
        Ok(self.0)
    }
}

fn offline_lakehouse() -> LakehouseContext {
    let (lake, _inner, _deletes) = make_unreachable_lake();
    LakehouseContext::with_caches(
        Arc::new(lake),
        Arc::new(RuntimeEnv::default()),
        Arc::new(MetadataCache::new(1024 * 1024)),
        Arc::from("default"),
    )
}

#[tokio::test]
async fn default_partition_write_config_is_100_mib() {
    let expected = 100 * 1024 * 1024;
    assert_eq!(
        DefaultPartitionWriteConfig
            .row_group_flush_bytes()
            .await
            .expect("resolve"),
        expected
    );
    assert_eq!(
        offline_lakehouse()
            .row_group_flush_bytes()
            .await
            .expect("resolve"),
        expected
    );
}

#[tokio::test]
async fn with_partition_write_config_swaps_the_source() {
    let lakehouse = offline_lakehouse().with_partition_write_config(Arc::new(FixedFlushBytes(42)));
    assert_eq!(
        lakehouse.row_group_flush_bytes().await.expect("resolve"),
        42
    );
}

#[test]
fn estimate_row_sizes_sums_columns_and_respects_slice_offsets() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("s", DataType::Utf8, false),
        Field::new("n", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec!["a", "bcd", "", "efghij"])),
            Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
        ],
    )
    .expect("batch");
    assert_eq!(estimate_row_sizes(&batch), vec![9, 11, 8, 14]);
    assert_eq!(estimate_row_sizes(&batch.slice(1, 2)), vec![11, 8]);
}

#[test]
fn estimate_row_sizes_dictionary_counts_referenced_value() {
    let dict: DictionaryArray<Int32Type> = vec![Some("long_value"), Some("x"), None, Some("x")]
        .into_iter()
        .collect();
    let schema = Arc::new(Schema::new(vec![Field::new(
        "d",
        dict.data_type().clone(),
        true,
    )]));
    let batch = RecordBatch::try_new(schema, vec![Arc::new(dict)]).expect("batch");
    assert_eq!(estimate_row_sizes(&batch), vec![14, 5, 4, 5]);
}

#[test]
fn estimate_row_sizes_all_null_dictionary_charges_key_width() {
    let dict: DictionaryArray<Int32Type> = vec![None::<&str>, None, None].into_iter().collect();
    let schema = Arc::new(Schema::new(vec![Field::new(
        "d",
        dict.data_type().clone(),
        true,
    )]));
    let batch = RecordBatch::try_new(schema, vec![Arc::new(dict)]).expect("batch");
    assert_eq!(estimate_row_sizes(&batch), vec![4, 4, 4]);
}

#[test]
fn estimate_row_sizes_list_spreads_memory_evenly() {
    let list = ListArray::from_iter_primitive::<Int32Type, _, _>(vec![
        Some(vec![Some(1), Some(2)]),
        Some(vec![Some(3)]),
        Some(vec![]),
    ]);
    let expected = list.get_array_memory_size() / 3;
    let schema = Arc::new(Schema::new(vec![Field::new(
        "l",
        list.data_type().clone(),
        true,
    )]));
    let batch = RecordBatch::try_new(schema, vec![Arc::new(list)]).expect("batch");
    assert_eq!(estimate_row_sizes(&batch), vec![expected; 3]);
}

#[test]
fn slice_ranges_cover_rows_within_budget() {
    assert!(slice_ranges(&[], 10).is_empty());
    let sizes = vec![3usize; 10];
    let ranges = slice_ranges(&sizes, 10);
    let mut next = 0;
    for (offset, len) in &ranges {
        assert_eq!(*offset, next);
        assert!(sizes[*offset..*offset + *len].iter().sum::<usize>() <= 10);
        next += len;
    }
    assert_eq!(next, sizes.len());
}

#[test]
fn slice_ranges_isolates_oversized_row() {
    let sizes = vec![1, 1, 100, 1, 1];
    assert_eq!(slice_ranges(&sizes, 10), vec![(0, 2), (2, 1), (3, 2)]);
}

/// Deterministic incompressible alphanumerics, so dictionary/LZ encoding cannot shrink them.
fn pseudo_random_string(seed: u64, len: usize) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut state = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (0..len)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ALPHABET[((state >> 33) % ALPHABET.len() as u64) as usize] as char
        })
        .collect()
}

#[tokio::test]
async fn wide_row_cluster_is_split_across_bounded_row_groups() {
    const THRESHOLD: usize = 1024 * 1024;
    const BIG: usize = 256 * 1024;
    let schema = Arc::new(Schema::new(vec![Field::new("msg", DataType::Utf8, false)]));
    let mut msgs: Vec<String> = (0..400).map(|i| format!("small-{i}")).collect();
    for k in 0..12 {
        msgs[200 + k] = pseudo_random_string(k as u64 + 1, BIG);
    }
    let rows = RecordBatch::try_new(
        schema.clone(),
        vec![Arc::new(StringArray::from(msgs.clone()))],
    )
    .expect("batch");

    let (mut writer, store, path) = make_arrow_writer_with_store(schema.clone());
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<PartitionRowSet, anyhow::Error>>(1);
    let t0 = Utc::now();
    tx.send(Ok(PartitionRowSet::new(
        TimeRange::new(t0, t0 + TimeDelta::seconds(1)),
        rows,
        None,
    )))
    .await
    .expect("send");
    drop(tx);
    let logger: Arc<dyn micromegas_analytics::response_writer::Logger> =
        Arc::new(ResponseWriter::new(None));
    write_rows_and_track_times(&mut rx, &mut writer, &schema, &logger, "test", THRESHOLD)
        .await
        .expect("write");
    let file_metadata = writer.close().await.expect("close");

    let budget = THRESHOLD / 8;
    assert!(
        file_metadata.num_row_groups() > 1,
        "expected multiple row groups"
    );
    for rg in file_metadata.row_groups() {
        assert!(
            rg.compressed_size() as usize <= THRESHOLD + budget + BIG,
            "row group of {} bytes exceeds the bound",
            rg.compressed_size()
        );
    }

    let bytes = store
        .get(&path)
        .await
        .expect("get")
        .bytes()
        .await
        .expect("bytes");
    let reader = ParquetRecordBatchReaderBuilder::try_new(bytes)
        .expect("reader builder")
        .build()
        .expect("reader");
    let mut read_back: Vec<String> = vec![];
    for batch in reader {
        let batch = batch.expect("batch");
        let col = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8 column");
        read_back.extend(col.iter().map(|v| v.expect("non-null").to_string()));
    }
    assert_eq!(read_back, msgs);
}
