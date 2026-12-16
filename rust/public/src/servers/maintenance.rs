use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use chrono::{DateTime, DurationRound};
use chrono::{TimeDelta, Utc};
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use micromegas_analytics::audience::audience_column_mismatch;
use micromegas_analytics::delete::delete_old_data;
use micromegas_analytics::lakehouse::batch_update::materialize_partition_range;
use micromegas_analytics::lakehouse::lakehouse_context::LakehouseContext;
use micromegas_analytics::lakehouse::partition_cache::PartitionCache;
use micromegas_analytics::lakehouse::temp::delete_expired_temporary_files;
use micromegas_analytics::lakehouse::view::View;
use micromegas_analytics::lakehouse::view_factory::ViewFactory;
use micromegas_analytics::lakehouse::view_registry::ViewRegistry;
use micromegas_analytics::response_writer::ResponseWriter;
use micromegas_analytics::time::TimeRange;
use micromegas_tracing::prelude::*;
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::{AbortHandle, JoinError, JoinSet};

use super::cron_task::{CronTask, TaskCallback};
use super::pg_stats::PgStatsTask;
use crate::settings::{ServiceRole, SettingsDataFusionConfig, SettingsSource, resolve_u64_env};

/// Resolves and sorts the view-carrying task's per-tick view list from `registry.current()`: the
/// base plus every DDL-defined view with an `update_group`, sorted by that group. Computed fresh
/// on every tick (rather than once at `daemon()` startup, as before DDL-defined views existed)
/// so a newly created or dropped view set is picked up without a restart.
fn sorted_views_from_registry(registry: &ViewRegistry) -> Arc<Vec<Arc<dyn View>>> {
    let mut views = get_global_views_with_update_group(&registry.current());
    views.sort_by_key(|v| v.get_update_group().unwrap_or(i32::MAX));
    Arc::new(views)
}

/// Aborts the spawned tasks it tracks when dropped, so cancelling a pass cancels its in-flight work.
struct AbortOnDrop(Vec<AbortHandle>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

/// Runs `run` over `items`, grouped by contiguous runs of equal `group_of`, with at most
/// `concurrency` items in flight. Each group starts after the previous one has fully finished,
/// and gets a fresh `fetch_group_context()` result.
///
/// Each item runs as its own spawned task so CPU-bound work spreads across runtime workers;
/// items start in input order and dropping the returned future aborts the in-flight tasks.
/// A task that panics is reported as a failure of its item, like an `Err`.
/// Returns per-item failures (global index, error) in input order. A `fetch_group_context`
/// error aborts the pass.
pub async fn run_update_groups<T, K, C, FetchFut, RunFut>(
    items: &[T],
    group_of: impl Fn(&T) -> K,
    concurrency: NonZeroUsize,
    mut fetch_group_context: impl FnMut() -> FetchFut,
    run: impl Fn(&T, Arc<C>) -> RunFut,
) -> Result<Vec<(usize, anyhow::Error)>>
where
    K: PartialEq,
    C: Send + Sync + 'static,
    FetchFut: Future<Output = Result<C>>,
    RunFut: Future<Output = Result<()>> + Send + 'static,
{
    let mut failures = Vec::new();
    let mut offset = 0;
    for group in items.chunk_by(|a, b| group_of(a) == group_of(b)) {
        let ctx = Arc::new(fetch_group_context().await?);
        // Build the futures eagerly so the queue holds no closure borrowing `items`/`run`
        // across awaits, which breaks the `Send` proof for spawned callers.
        let mut queue = group
            .iter()
            .enumerate()
            .map(|(i, item)| (offset + i, run(item, ctx.clone())))
            .collect::<Vec<_>>()
            .into_iter();
        let mut guard = AbortOnDrop(Vec::new());
        let mut running = FuturesUnordered::new();
        instrument_named!(
            async {
                loop {
                    while running.len() < concurrency.get() {
                        let Some((i, fut)) = queue.next() else {
                            break;
                        };
                        let handle = spawn_with_context(fut);
                        guard.0.push(handle.abort_handle());
                        running.push(handle.map(move |r| (i, r)));
                    }
                    match running.next().await {
                        Some((_, Ok(Ok(())))) => {}
                        Some((i, Ok(Err(e)))) => failures.push((i, e)),
                        Some((i, Err(e))) => {
                            failures.push((i, anyhow!("update task failed: {e}")));
                        }
                        None => break,
                    }
                }
            },
            "update_group"
        )
        .await;
        offset += group.len();
    }
    // Items complete in any order; sorting keeps the error text deterministic.
    failures.sort_by_key(|(i, _)| *i);
    Ok(failures)
}

/// Materializes all views within a given time range.
///
/// This function iterates through the provided views, materializing partitions
/// for each view within the specified `insert_range` and `partition_time_delta`.
/// Views within an update group may run concurrently, up to `concurrency`; the
/// group boundary is a barrier.
///
/// Per-view failures are isolated: a view whose `materialize_partition_range`
/// call errors is logged, counted (`materialize_view_failure`), and skipped —
/// every other view, in the same update group or a later one, still gets its
/// own materialization attempt this pass. This is a deliberate cross-group
/// policy ("continue anyway"): materialization is idempotent and re-attempted
/// every tick, so letting later groups proceed even after an earlier-group
/// failure can't corrupt anything, and it avoids reintroducing the
/// group-granularity starvation this isolation is meant to fix. If any view
/// failed, the pass still returns a single aggregated `Err` listing every
/// failed view, so `CronTask`/`log_task_result` continues to record the pass
/// as failed.
#[span_fn]
pub async fn materialize_all_views(
    lakehouse: Arc<LakehouseContext>,
    views: Arc<Vec<Arc<dyn View>>>,
    insert_range: TimeRange,
    partition_time_delta: TimeDelta,
    concurrency: NonZeroUsize,
) -> Result<()> {
    let null_response_writer = Arc::new(ResponseWriter::new(None));
    // Views in the same update group have no inter-dependencies: built-in factories are
    // restricted to earlier-group sources and `validate_view_definition` rejects a DDL view
    // reading a view of its own or a later group, so same-group views can be materialized
    // independently, in any order, with one's failure isolated from the other's.
    let failed = run_update_groups(
        &views,
        |v| v.get_update_group(),
        concurrency,
        || PartitionCache::fetch_overlapping_insert_range(&lakehouse.lake().db_pool, insert_range),
        |view, partitions_all_views| {
            let view = view.clone();
            let lakehouse = lakehouse.clone();
            let null_response_writer = null_response_writer.clone();
            async move {
                let view_set_name = view.get_view_set_name();
                let view_instance_id = view.get_view_instance_id();
                let res = materialize_partition_range(
                    partitions_all_views,
                    lakehouse,
                    view,
                    insert_range,
                    partition_time_delta,
                    null_response_writer,
                )
                .await;
                if let Err(e) = &res {
                    error!(
                        "materialize_all_views: {view_set_name} {view_instance_id} failed: {e:?}"
                    );
                    imetric!(
                        "materialize_view_failure",
                        "count",
                        view_set_name = view_set_name,
                        view_instance_id = view_instance_id,
                        1
                    );
                }
                res
            }
        },
    )
    .await?;
    if !failed.is_empty() {
        let failures: Vec<String> = failed
            .iter()
            .map(|(i, _)| {
                let view = &views[*i];
                format!(
                    "{} {}",
                    view.get_view_set_name(),
                    view.get_view_instance_id()
                )
            })
            .collect();
        anyhow::bail!(
            "materialize_all_views: {} view(s) failed:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
    Ok(())
}

/// task running once a day to materialize older partitions
pub struct EveryDayTask {
    pub lakehouse: Arc<LakehouseContext>,
    pub view_registry: Arc<ViewRegistry>,
}

#[async_trait]
impl TaskCallback for EveryDayTask {
    #[span_fn]
    async fn run(&self, task_scheduled_time: DateTime<Utc>) -> Result<()> {
        let partition_time_delta = TimeDelta::days(1);
        let trunc_task_time = task_scheduled_time.duration_trunc(partition_time_delta)?;
        let begin_range = trunc_task_time - (partition_time_delta * 2);
        let end_range = trunc_task_time;
        let views = sorted_views_from_registry(&self.view_registry);
        materialize_all_views(
            self.lakehouse.clone(),
            views,
            TimeRange::new(begin_range, end_range),
            partition_time_delta,
            NonZeroUsize::MIN,
        )
        .await
    }
}

/// Counts `blocks` rows whose `process_id` disagrees with their stream's own `process_id`,
/// over the last hour. A block's own `audience` column governs its label regardless of
/// `process_id`, so this is a plain data-integrity check rather than a security one, run from
/// the maintenance role so it costs nothing on the hot ingestion path. Reported via
/// `imetric!("block_stream_process_id_mismatch", "count", n)` and a `warn!` when non-zero --
/// the healthy baseline is a flat zero.
async fn measure_block_stream_process_id_mismatch(
    pool: &sqlx::PgPool,
    since: DateTime<Utc>,
) -> Result<()> {
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM blocks b
         JOIN streams s ON s.stream_id = b.stream_id
         WHERE b.process_id <> s.process_id
         AND b.insert_time >= $1",
    )
    .bind(since)
    .fetch_one(pool)
    .await
    .with_context(|| "counting block_stream_process_id_mismatch")?;
    if count > 0 {
        warn!(
            "block_stream_process_id_mismatch: {count} block(s) in the last hour disagree with their stream's process_id"
        );
    }
    imetric!("block_stream_process_id_mismatch", "count", count as u64);
    Ok(())
}

/// Counts `blocks` rows whose own `audience` disagrees with their stream's or process's
/// `audience`, over the last hour -- the live-Postgres counterpart to the per-partition
/// `block_audience_mismatch_excluded` metric. Built from [`audience_column_mismatch`], the
/// same comparison `blocks_view.rs`'s exclusion predicate uses, so the two can never drift
/// apart. A non-zero reading is not necessarily a bug (it may be a re-pointed ingestion
/// credential), but it always means telemetry was silently dropped from `blocks` and its
/// downstream views, so it is worth a `warn!` regardless. Reported as
/// `imetric!("block_audience_mismatch_rows", "count", n)`.
async fn measure_block_audience_mismatch_rows(
    pool: &sqlx::PgPool,
    since: DateTime<Utc>,
) -> Result<()> {
    let predicate = format!(
        "({} OR {})",
        audience_column_mismatch("b", "s"),
        audience_column_mismatch("b", "p"),
    );
    let sql = format!(
        "SELECT count(*) FROM blocks b
         JOIN streams s ON s.stream_id = b.stream_id
         JOIN processes p ON p.process_id = b.process_id
         WHERE {predicate}
         AND b.insert_time >= $1"
    );
    let count: i64 = sqlx::query_scalar(&sql)
        .bind(since)
        .fetch_one(pool)
        .await
        .with_context(|| "counting block_audience_mismatch_rows")?;
    if count > 0 {
        warn!(
            "block_audience_mismatch_rows: {count} block(s) in the last hour disagree with their \
             stream's or process's audience -- silently dropped from blocks/log_entries/measures/otel_histograms/log_stats \
             by the audience-mismatch predicate"
        );
    }
    imetric!("block_audience_mismatch_rows", "count", count as u64);
    Ok(())
}

/// task running once an hour to materialize recent partitions
pub struct EveryHourTask {
    pub lakehouse: Arc<LakehouseContext>,
    pub view_registry: Arc<ViewRegistry>,
    pub settings: Arc<SettingsSource>,
}

#[async_trait]
impl TaskCallback for EveryHourTask {
    #[span_fn]
    async fn run(&self, task_scheduled_time: DateTime<Utc>) -> Result<()> {
        // A settings failure must not fall back to the default horizon: that would delete blocks
        // an override is keeping. Skip deletion and let the rest of the hourly task run.
        match self.settings.payload_retention().await {
            Ok(retention) => delete_old_data(self.lakehouse.lake(), &retention).await?,
            Err(e) => error!("skipping payload deletion, could not load retention settings: {e:#}"),
        }
        delete_expired_temporary_files(self.lakehouse.lake().clone()).await?;

        let since = task_scheduled_time - TimeDelta::hours(1);
        measure_block_stream_process_id_mismatch(&self.lakehouse.lake().db_pool, since).await?;
        measure_block_audience_mismatch_rows(&self.lakehouse.lake().db_pool, since).await?;

        let partition_time_delta = TimeDelta::hours(1);
        let trunc_task_time = task_scheduled_time.duration_trunc(partition_time_delta)?;
        let begin_range = trunc_task_time - (partition_time_delta * 2);
        let end_range = trunc_task_time;
        let views = sorted_views_from_registry(&self.view_registry);
        materialize_all_views(
            self.lakehouse.clone(),
            views,
            TimeRange::new(begin_range, end_range),
            partition_time_delta,
            NonZeroUsize::MIN,
        )
        .await
    }
}

/// task running once a minute to materialize recent partitions
pub struct EveryMinuteTask {
    pub lakehouse: Arc<LakehouseContext>,
    pub view_registry: Arc<ViewRegistry>,
}

#[async_trait]
impl TaskCallback for EveryMinuteTask {
    #[span_fn]
    async fn run(&self, task_scheduled_time: DateTime<Utc>) -> Result<()> {
        let partition_time_delta = TimeDelta::minutes(1);
        let trunc_task_time = task_scheduled_time.duration_trunc(partition_time_delta)?;
        let begin_range = trunc_task_time - (partition_time_delta * 2);
        // we only try to process a single partition per view
        let end_range = trunc_task_time - partition_time_delta;
        let views = sorted_views_from_registry(&self.view_registry);
        materialize_all_views(
            self.lakehouse.clone(),
            views,
            TimeRange::new(begin_range, end_range),
            partition_time_delta,
            NonZeroUsize::MIN,
        )
        .await
    }
}

/// Environment variable bounding how many views of one update group the every-second pass
/// materializes at once.
pub const SECONDS_MATERIALIZATION_CONCURRENCY_ENV: &str =
    "MICROMEGAS_SECONDS_MATERIALIZATION_CONCURRENCY";
pub const DEFAULT_SECONDS_MATERIALIZATION_CONCURRENCY: u64 = 8;

/// task running once a second to materialize newest partitions
pub struct EverySecondTask {
    pub lakehouse: Arc<LakehouseContext>,
    pub view_registry: Arc<ViewRegistry>,
    pub concurrency: NonZeroUsize,
}

#[async_trait]
impl TaskCallback for EverySecondTask {
    #[span_fn]
    async fn run(&self, task_scheduled_time: DateTime<Utc>) -> Result<()> {
        let delay = Utc::now() - task_scheduled_time;
        imetric!(
            "every_second_task_delay",
            "ms",
            delay.num_milliseconds() as u64
        );
        if delay > TimeDelta::seconds(10) {
            // we don't want to accumulate too much delay - the minutes task will fill the missing data
            warn!("skipping `seconds` task, delay={delay}");
            return Ok(());
        }
        let partition_time_delta = TimeDelta::seconds(1);
        let trunc_task_time = task_scheduled_time.duration_trunc(partition_time_delta)?;
        let begin_range = trunc_task_time - (partition_time_delta * 2);
        // we only try to process a single partition per view
        let end_range = trunc_task_time - partition_time_delta;
        let views = sorted_views_from_registry(&self.view_registry);
        let pass_begin = Utc::now();
        let res = materialize_all_views(
            self.lakehouse.clone(),
            views,
            TimeRange::new(begin_range, end_range),
            partition_time_delta,
            self.concurrency,
        )
        .await;
        let elapsed = Utc::now() - pass_begin;
        imetric!(
            "every_second_pass_duration",
            "ms",
            elapsed.num_milliseconds() as u64
        );
        res
    }
}

/// Logs the outcome of a completed cron task.
///
/// The result is triply nested: the outer `JoinError` reports a panicked or
/// cancelled task, the inner `JoinError` comes from the spawned future, and the
/// innermost `Result` is the task callback's own outcome. Any error at any layer
/// is logged; a fully successful run is a no-op.
fn log_task_result(res: Result<Result<Result<()>, JoinError>, JoinError>) {
    match res {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => error!("{e:?}"),
        Ok(Err(e)) => error!("{e:?}"),
        Err(e) => error!("{e:?}"),
    }
}

/// Awaits and logs every in-flight task, returning once the set is empty.
///
/// Used to drain currently running tasks before the loop exits on shutdown, so
/// their work completes rather than being dropped.
async fn drain_task_set(task_set: &mut JoinSet<Result<Result<()>, JoinError>>) {
    while let Some(res) = task_set.join_next().await {
        log_task_result(res);
    }
}

/// Runs a collection of `CronTask`s until `shutdown` fires.
///
/// When `shutdown` completes, the loop stops scheduling new tasks and drains
/// any currently running tasks before returning.
pub async fn run_tasks_forever<F>(mut tasks: Vec<CronTask>, max_parallelism: usize, shutdown: F)
where
    F: Future<Output = ()>,
{
    tokio::pin!(shutdown);
    let mut task_set = JoinSet::new();
    loop {
        let mut next_task_run = Utc::now() + TimeDelta::days(2);
        for task in &mut tasks {
            if task.get_next_run() < Utc::now() {
                task_set.spawn(task.spawn().await);
                if task_set.len() >= max_parallelism {
                    tokio::select! {
                        res = task_set.join_next() => {
                            if let Some(res) = res {
                                log_task_result(res);
                            }
                        }
                        _ = &mut shutdown => {
                            drain_task_set(&mut task_set).await;
                            return;
                        }
                    }
                }
            }
            let task_next_run = task.get_next_run();
            if task_next_run < next_task_run {
                next_task_run = task_next_run;
            }
        }
        let time_until_next_task = next_task_run - Utc::now();
        if time_until_next_task > TimeDelta::zero() {
            match time_until_next_task
                .to_std()
                .with_context(|| "delay.to_std")
            {
                Ok(wait) => {
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = &mut shutdown => {
                            drain_task_set(&mut task_set).await;
                            return;
                        }
                    }
                }
                Err(e) => warn!("{e:?}"),
            }
        } else {
            // No sleep needed, but still poll the shutdown future so the loop
            // can exit even when tasks run longer than their period.
            tokio::select! {
                biased;
                _ = &mut shutdown => {
                    drain_task_set(&mut task_set).await;
                    return;
                }
                _ = tokio::task::yield_now() => {}
            }
        }
    }
}

/// Retrieves a list of global views that have an associated update group.
///
/// This function filters the global views provided by the `view_factory`,
/// returning only those that are part of an update group.
pub fn get_global_views_with_update_group(view_factory: &ViewFactory) -> Vec<Arc<dyn View>> {
    view_factory
        .get_global_views()
        .iter()
        .filter(|v| v.get_update_group().is_some())
        .cloned()
        .collect()
}

/// Starts the maintenance daemon, which runs various scheduled tasks.
///
/// This function initializes and spawns several `CronTask`s for daily, hourly, minute,
/// and second-based maintenance operations, such as data materialization and cleanup,
/// plus a once-a-minute collector that samples the metadata Postgres's `pg_stat_*`
/// views for self-observability. All runner loops react to `shutdown`: they stop
/// scheduling and drain in-flight tasks. A deadline arm forces return after `grace`
/// even if tasks haven't drained.
///
/// # Arguments
///
/// * `lakehouse` - The lakehouse context with shared metadata cache.
/// * `view_registry` - The shared registry (base views plus every DDL-defined global view);
///   each view-carrying task resolves and sorts its own view list from `view_registry.current()`
///   fresh on every tick, so a view set created or dropped after the daemon started is picked up
///   without a restart.
/// * `settings` - Source of the payload retention policy, read on every hourly pass, and of the
///   `datafusion_config_maintenance` overrides applied to every session the daemon builds.
/// * `shutdown` - Future that completes when the process should begin shutting down.
/// * `grace` - Maximum time to wait for in-flight tasks after the shutdown signal.
pub async fn daemon<F>(
    lakehouse: Arc<LakehouseContext>,
    view_registry: Arc<ViewRegistry>,
    settings: Arc<SettingsSource>,
    shutdown: F,
    grace: Duration,
) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    use super::shutdown::ShutdownFanout;

    // Wrapped before `lakehouse` is cloned into the cron tasks so every materialization and
    // merge session applies the maintenance overrides.
    let lakehouse = lakehouse
        .with_datafusion_config(Arc::new(SettingsDataFusionConfig::new(
            settings.clone(),
            ServiceRole::Maintenance,
        )))
        .with_partition_write_config(settings.clone());

    // Loaded once, synchronously, before the cron tasks are spawned -- failing startup on error,
    // the way `migrate_lakehouse` already does -- so the daemon never materializes with a
    // DDL-defined view set (or the now-seeded `log_stats`) silently missing from `current()`.
    view_registry
        .reload()
        .await
        .with_context(|| "initial view_registry reload")?;

    let every_day = CronTask::new(
        String::from("every_day"),
        TimeDelta::days(1),
        TimeDelta::hours(4),
        Arc::new(EveryDayTask {
            lakehouse: lakehouse.clone(),
            view_registry: view_registry.clone(),
        }),
    )?;
    let every_hour = CronTask::new(
        String::from("every_hour"),
        TimeDelta::hours(1),
        TimeDelta::minutes(10),
        Arc::new(EveryHourTask {
            lakehouse: lakehouse.clone(),
            view_registry: view_registry.clone(),
            settings,
        }),
    )?;
    let every_minute = CronTask::new(
        String::from("every minute"),
        TimeDelta::minutes(1),
        TimeDelta::seconds(30),
        Arc::new(EveryMinuteTask {
            lakehouse: lakehouse.clone(),
            view_registry: view_registry.clone(),
        }),
    )?;
    let pg_stats = CronTask::new(
        String::from("pg_stats"),
        TimeDelta::minutes(1),
        TimeDelta::seconds(15), // staggered from the materialization tasks' 30s offset
        Arc::new(PgStatsTask {
            lakehouse: lakehouse.clone(),
        }),
    )?;
    let seconds_concurrency = NonZeroUsize::new(resolve_u64_env(
        SECONDS_MATERIALIZATION_CONCURRENCY_ENV,
        DEFAULT_SECONDS_MATERIALIZATION_CONCURRENCY,
    ) as usize)
    .unwrap_or(NonZeroUsize::MIN);
    let every_second = CronTask::new(
        String::from("every second"),
        TimeDelta::seconds(1),
        TimeDelta::milliseconds(500),
        Arc::new(EverySecondTask {
            lakehouse,
            view_registry: view_registry.clone(),
            concurrency: seconds_concurrency,
        }),
    )?;

    let fanout = ShutdownFanout::new(shutdown);
    let grace_secs = grace.as_secs();

    // Keeps `view_registry.current()` fresh for every task above, independent of their own
    // schedules.
    view_registry.spawn_refresh_task(fanout.subscribe());

    let mut runners = tokio::task::JoinSet::new();
    runners.spawn(run_tasks_forever(vec![every_day], 1, fanout.subscribe()));
    runners.spawn(run_tasks_forever(vec![every_hour], 1, fanout.subscribe()));
    runners.spawn(run_tasks_forever(vec![every_minute], 5, fanout.subscribe()));
    runners.spawn(run_tasks_forever(vec![every_second], 5, fanout.subscribe()));
    runners.spawn(run_tasks_forever(vec![pg_stats], 1, fanout.subscribe()));

    let deadline = {
        let d = fanout.subscribe();
        async move {
            d.await;
            tokio::time::sleep(grace).await;
        }
    };

    tokio::select! {
        _ = runners.join_all() => {
            info!("daemon drain completed");
        }
        _ = deadline => {
            warn!("daemon grace period of {grace_secs}s elapsed with work still in flight");
        }
    }
    Ok(())
}
