//! Offline (no live DB) tests for the per-process `blocks` instance: the global block count it
//! records as its freshness token, its maker, and how that count composes with the on-demand
//! driver's `plan_units` / `judge_unit`.

use chrono::{DateTime, TimeDelta, Utc};
use micromegas_analytics::lakehouse::blocks_view::{blocks_file_schema_hash, blocks_view_schema};
use micromegas_analytics::lakehouse::jit_partitions::PartitionFreshnessRow;
use micromegas_analytics::lakehouse::on_demand_jit::{UnitVerdict, judge_unit, plan_units};
use micromegas_analytics::lakehouse::partition::Partition;
use micromegas_analytics::lakehouse::partition_ladder::PlannedBucket;
use micromegas_analytics::lakehouse::process_blocks_view::{
    BlocksViewMaker, ProcessBlocksView, global_blocks_count,
};
use micromegas_analytics::lakehouse::view::{View, ViewMetadata};
use micromegas_analytics::lakehouse::view_factory::ViewMaker;
use micromegas_analytics::time::TimeRange;
use std::sync::Arc;
use uuid::Uuid;

const FIVE_MINUTES: TimeDelta = TimeDelta::seconds(5 * 60);

fn base() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2024-01-01T10:00:00Z")
        .expect("valid timestamp")
        .to_utc()
}

fn range(begin_minutes: i64, end_minutes: i64) -> TimeRange {
    TimeRange::new(
        base() + TimeDelta::minutes(begin_minutes),
        base() + TimeDelta::minutes(end_minutes),
    )
}

fn partition(set: &str, instance: &str, r: TimeRange, count: i64, schema: &[u8]) -> Partition {
    Partition {
        view_metadata: ViewMetadata {
            view_set_name: Arc::new(set.into()),
            view_instance_id: Arc::new(instance.into()),
            file_schema_hash: schema.to_vec(),
        },
        insert_time_range: r,
        event_time_range: None,
        updated: base(),
        file_path: None,
        file_size: 0,
        source_data_hash: count.to_le_bytes().to_vec(),
        num_rows: 0,
        sort_order: None,
        max_sort_key_time: None,
    }
}

fn global_blocks(r: TimeRange, count: i64) -> Partition {
    partition("blocks", "global", r, count, &blocks_file_schema_hash())
}

fn bucket(r: TimeRange) -> PlannedBucket {
    PlannedBucket {
        range: r,
        rung: FIVE_MINUTES,
        closed: true,
        nb_blocks: 0,
        nb_objects: 0,
    }
}

/// Later than every row's `updated`, so the freshness window never applies.
fn cutoff() -> DateTime<Utc> {
    DateTime::<Utc>::UNIX_EPOCH + TimeDelta::days(1)
}

fn row(r: TimeRange, count: i64) -> PartitionFreshnessRow {
    PartitionFreshnessRow {
        begin_insert_time: r.begin,
        end_insert_time: r.end,
        file_schema_hash: blocks_file_schema_hash(),
        source_data_hash: count.to_le_bytes().to_vec(),
        file_size: 0,
        updated: DateTime::<Utc>::UNIX_EPOCH,
    }
}

#[test]
fn count_sums_current_global_blocks_partitions() {
    let partitions = vec![
        global_blocks(range(0, 5), 3),
        global_blocks(range(5, 10), 4),
    ];
    assert_eq!(global_blocks_count(&partitions, range(0, 10)).unwrap(), 7);
}

#[test]
fn count_ignores_other_views_instances_and_schemas() {
    let partitions = vec![
        global_blocks(range(0, 5), 3),
        partition(
            "log_entries",
            "global",
            range(0, 5),
            100,
            &blocks_file_schema_hash(),
        ),
        partition(
            "blocks",
            "some-process",
            range(0, 5),
            100,
            &blocks_file_schema_hash(),
        ),
        partition("blocks", "global", range(0, 5), 100, &[0]),
    ];
    assert_eq!(global_blocks_count(&partitions, range(0, 5)).unwrap(), 3);
}

#[test]
fn count_uses_aligned_intersection() {
    let partitions = vec![
        global_blocks(range(0, 5), 1),
        global_blocks(range(5, 10), 2),
        global_blocks(range(10, 15), 4),
    ];
    // touching the range edge from outside is excluded
    assert_eq!(global_blocks_count(&partitions, range(5, 10)).unwrap(), 2);
    // a straddling partition counts whole
    let straddling = vec![global_blocks(range(3, 12), 9)];
    assert_eq!(global_blocks_count(&straddling, range(5, 10)).unwrap(), 9);
}

#[test]
fn count_is_zero_without_partitions() {
    assert_eq!(global_blocks_count(&[], range(0, 5)).unwrap(), 0);
}

#[test]
fn maker_builds_global_and_process_instances() {
    let maker = BlocksViewMaker {
        default_audience: Arc::from("public"),
    };
    let global = maker.make_view("global").expect("global instance");
    assert_eq!(*global.get_view_set_name(), "blocks");
    assert_eq!(*global.get_view_instance_id(), "global");
    assert_eq!(global.get_update_group(), Some(1000));

    let pid = Uuid::new_v4();
    let instance = maker.make_view(&pid.to_string()).expect("process instance");
    assert_eq!(*instance.get_view_set_name(), "blocks");
    assert_eq!(*instance.get_view_instance_id(), pid.to_string());

    assert!(maker.make_view("not-a-uuid").is_err());
}

#[test]
fn process_instance_is_never_touched_by_the_daemon_and_shares_the_schema() {
    let view = ProcessBlocksView::new(Uuid::new_v4());
    assert_eq!(view.get_update_group(), None);
    assert_eq!(*view.get_file_schema(), blocks_view_schema());
    assert_eq!(view.get_file_schema_hash(), blocks_file_schema_hash());
}

#[test]
fn straddling_global_partition_leaves_every_bucket_covered() {
    let globals = vec![global_blocks(range(3, 12), 9)];
    let buckets = [
        bucket(range(0, 5)),
        bucket(range(5, 10)),
        bucket(range(10, 15)),
    ];
    // each bucket was written with its own probe
    let rows: Vec<_> = buckets
        .iter()
        .map(|b| row(b.range, global_blocks_count(&globals, b.range).unwrap()))
        .collect();
    let units = plan_units(&buckets, &rows);
    assert_eq!(units.len(), 3);
    for unit in &units {
        let probe = global_blocks_count(&globals, unit.range).unwrap();
        assert_eq!(
            judge_unit(unit, &rows, &blocks_file_schema_hash(), probe, cutoff()),
            UnitVerdict::Covered
        );
    }
}

#[test]
fn over_counting_promoted_row_is_stale_then_converges() {
    let globals = vec![global_blocks(range(3, 12), 9)];
    let fine = [
        bucket(range(0, 5)),
        bucket(range(5, 10)),
        bucket(range(10, 15)),
    ];
    // promotion merged the three rows, so the merged hash is their sum
    let promoted = vec![row(range(0, 15), 27)];
    let coarse = [bucket(range(0, 15))];
    let units = plan_units(&coarse, &promoted);
    let probe = global_blocks_count(&globals, units[0].range).unwrap();
    assert_eq!(probe, 9);
    assert_eq!(
        judge_unit(
            &units[0],
            &promoted,
            &blocks_file_schema_hash(),
            probe,
            cutoff()
        ),
        UnitVerdict::Stale
    );

    // rewritten with the coarse probe, the row is covered by a later finer-rung plan, whose
    // units grow to contain it
    let rewritten = vec![row(range(0, 15), probe)];
    let units = plan_units(&fine, &rewritten);
    assert_eq!(units.len(), 1);
    assert_eq!(units[0].range, range(0, 15));
    let probe = global_blocks_count(&globals, units[0].range).unwrap();
    assert_eq!(
        judge_unit(
            &units[0],
            &rewritten,
            &blocks_file_schema_hash(),
            probe,
            cutoff()
        ),
        UnitVerdict::Covered
    );
}
