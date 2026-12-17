//! The paged sheet and real storage workers together.

use std::{sync::mpsc, time::Duration};

use spreadsheet_core::{
    Cell, CellPosition, CellRegion, CellValue, DimensionAxis, SheetError, SheetView,
};
use spreadsheet_paging::{CacheConfig, CellAvailability, VirtualSheet};
use spreadsheet_storage::{
    MemoryStorage, MemoryStorageOptions, StorageCommand, StorageEvent, StoragePort,
    spawn_native_worker_for_path,
};
use tempfile::NamedTempFile;

const EVENT_TIMEOUT: Duration = Duration::from_secs(5);

#[test]
fn virtual_sheet_flushes_and_reopens_without_overwriting_unloaded_data() {
    let file = NamedTempFile::new().expect("temporary workbook path");
    let path = file.path().to_path_buf();
    let position = CellPosition::new(5_000_000, 70);

    let (events_tx, events_rx) = mpsc::channel();
    let (storage, worker) = spawn_native_worker_for_path(&path, move |event| {
        events_tx.send(event).expect("test receiver remains live");
    })
    .expect("worker starts");
    let opened = match events_rx.recv_timeout(EVENT_TIMEOUT) {
        Ok(StorageEvent::Opened(opened)) => opened.result.expect("new workbook opens"),
        other => panic!("unexpected open event: {other:?}"),
    };
    let mut sheet = VirtualSheet::opening(CacheConfig::default());
    sheet
        .install_opened(opened.metadata, opened.allocated_chunks)
        .expect("new metadata installs");
    sheet.set_restore_point(position);
    sheet.set_row_height(position.row, 31.0).expect("row size");
    sheet
        .set_column_width(position.column, 155.0)
        .expect("column size");
    sheet
        .commit_input(position, "durable value")
        .expect("confirmed-empty chunk edits immediately");

    submit_all_writeback(&storage, &events_rx, &mut sheet);
    let flush_id = sheet.request_flush().expect("flush id");
    storage
        .submit(StorageCommand::Flush { flush_id })
        .expect("flush submits");
    assert!(matches!(
        events_rx.recv_timeout(EVENT_TIMEOUT),
        Ok(StorageEvent::Flushed {
            flush_id: completed,
            result: Ok(())
        }) if completed == flush_id
    ));
    storage
        .submit(StorageCommand::Shutdown)
        .expect("shutdown submits");
    assert!(matches!(
        events_rx.recv_timeout(EVENT_TIMEOUT),
        Ok(StorageEvent::WorkerStopped)
    ));
    worker.join().expect("worker joins");

    let (reopen_tx, reopen_rx) = mpsc::channel();
    let (storage, worker) = spawn_native_worker_for_path(&path, move |event| {
        reopen_tx.send(event).expect("reopen receiver remains live");
    })
    .expect("reopen worker starts");
    let opened = match reopen_rx.recv_timeout(EVENT_TIMEOUT) {
        Ok(StorageEvent::Opened(opened)) => opened.result.expect("workbook reopens"),
        other => panic!("unexpected reopen event: {other:?}"),
    };
    let mut reopened = VirtualSheet::opening(CacheConfig::default());
    reopened
        .install_opened(opened.metadata, opened.allocated_chunks)
        .expect("persisted metadata validates");
    assert_eq!(reopened.restore_point(), position);
    assert_eq!(reopened.row_height(position.row), 31.0);
    assert_eq!(reopened.column_width(position.column), 155.0);
    assert!(matches!(
        reopened.availability(position),
        CellAvailability::Loading(_)
    ));
    assert!(matches!(
        reopened.commit_input(position, "must not overwrite"),
        Err(SheetError::ChunkNotReady(_))
    ));

    let region = CellRegion::single(position).expect("valid region");
    let (_, plan) = reopened.plan_region(region, 1);
    let plan = plan.expect("allocated chunk load is planned");
    storage
        .submit(StorageCommand::LoadChunks {
            request_id: plan.request_id,
            view_epoch: plan.view_epoch,
            keys: plan.keys,
        })
        .expect("load submits");
    match reopen_rx.recv_timeout(EVENT_TIMEOUT) {
        Ok(StorageEvent::ChunksLoaded(result)) => reopened.complete_load(
            result.request_id,
            result.view_epoch,
            result.result.expect("chunk loads").chunks,
        ),
        other => panic!("unexpected load event: {other:?}"),
    }
    assert_eq!(
        reopened.cell(position),
        Some(&Cell::new(CellValue::Text("durable value".to_owned())))
    );

    storage
        .submit(StorageCommand::Shutdown)
        .expect("shutdown submits");
    assert!(matches!(
        reopen_rx.recv_timeout(EVENT_TIMEOUT),
        Ok(StorageEvent::WorkerStopped)
    ));
    worker.join().expect("worker joins");
}

#[test]
fn flush_failure_cancels_close_and_restores_dirty_snapshots() {
    let (events_tx, events_rx) = mpsc::channel();
    let storage = MemoryStorage::spawn_with_options(
        MemoryStorageOptions {
            command_delay: Duration::from_millis(10),
            fail_flush: true,
        },
        move |event| events_tx.send(event).expect("test receiver remains live"),
    )
    .expect("memory worker starts");
    let mut sheet = VirtualSheet::new(CacheConfig::default());
    sheet
        .commit_input(CellPosition::new(5_000_000, 70), "retry me")
        .expect("edit");
    let flush_id = sheet.request_flush().expect("flush id");
    sheet.begin_closing().expect("closing starts");
    submit_all_writeback(&storage, &events_rx, &mut sheet);
    assert!(!sheet.has_pending_writeback());

    storage
        .submit(StorageCommand::Flush { flush_id })
        .expect("flush submits without blocking");
    assert!(matches!(
        events_rx.recv_timeout(EVENT_TIMEOUT),
        Ok(StorageEvent::Flushed {
            flush_id: completed,
            result: Err(_),
        }) if completed == flush_id
    ));
    sheet.restore_after_flush_failure();
    assert!(sheet.has_pending_writeback());
    sheet
        .commit_input(CellPosition::new(5_000_000, 70), "still editable")
        .expect("failed close restores editability");

    storage.shutdown().expect("memory worker stops");
    assert!(matches!(
        events_rx.recv_timeout(EVENT_TIMEOUT),
        Ok(StorageEvent::WorkerStopped)
    ));
}

#[test]
fn inserted_rows_and_exact_bounds_survive_a_reopen() {
    let file = NamedTempFile::new().expect("temporary workbook path");
    let path = file.path().to_path_buf();
    let original = CellPosition::new(9, 2);
    let shifted = CellPosition::new(14, 2);

    let (events_tx, events_rx) = mpsc::channel();
    let (storage, worker) = spawn_native_worker_for_path(&path, move |event| {
        events_tx.send(event).expect("test receiver remains live");
    })
    .expect("worker starts");
    let opened = match events_rx.recv_timeout(EVENT_TIMEOUT) {
        Ok(StorageEvent::Opened(opened)) => opened.result.expect("new workbook opens"),
        other => panic!("unexpected open event: {other:?}"),
    };
    let mut sheet = VirtualSheet::opening(CacheConfig::default());
    sheet
        .install_opened(opened.metadata, opened.allocated_chunks)
        .expect("installs");
    sheet.commit_input(original, "moves down").expect("edit");
    let _ = sheet
        .insert(DimensionAxis::Row, 0, 5)
        .expect("insert")
        .expect("content moves");
    submit_all_writeback(&storage, &events_rx, &mut sheet);
    storage
        .submit(StorageCommand::Shutdown)
        .expect("shutdown submits");
    assert!(matches!(
        events_rx.recv_timeout(EVENT_TIMEOUT),
        Ok(StorageEvent::WorkerStopped)
    ));
    worker.join().expect("worker joins");

    let (reopen_tx, reopen_rx) = mpsc::channel();
    let (storage, worker) = spawn_native_worker_for_path(&path, move |event| {
        reopen_tx.send(event).expect("reopen receiver remains live");
    })
    .expect("reopen worker starts");
    let opened = match reopen_rx.recv_timeout(EVENT_TIMEOUT) {
        Ok(StorageEvent::Opened(opened)) => opened.result.expect("workbook reopens"),
        other => panic!("unexpected reopen event: {other:?}"),
    };
    assert_eq!(opened.chunk_summaries.len(), 1, "bounds were stored");
    let mut reopened = VirtualSheet::opening(CacheConfig::default());
    reopened
        .install_opened(opened.metadata, opened.allocated_chunks)
        .expect("installs");
    reopened.install_chunk_summaries(opened.chunk_summaries);
    assert_eq!(reopened.content_end(DimensionAxis::Row), shifted.row + 1);
    assert_eq!(
        reopened.content_end(DimensionAxis::Column),
        shifted.column + 1
    );

    let (_, plan) = reopened.plan_region(CellRegion::single(shifted).expect("valid"), 1);
    let plan = plan.expect("the shifted cell's chunk loads");
    storage
        .submit(StorageCommand::LoadChunks {
            request_id: plan.request_id,
            view_epoch: plan.view_epoch,
            keys: plan.keys,
        })
        .expect("load submits");
    match reopen_rx.recv_timeout(EVENT_TIMEOUT) {
        Ok(StorageEvent::ChunksLoaded(result)) => reopened.complete_load(
            result.request_id,
            result.view_epoch,
            result.result.expect("chunk loads").chunks,
        ),
        other => panic!("unexpected load event: {other:?}"),
    }
    assert!(matches!(
        reopened.availability(shifted),
        CellAvailability::Ready(Some(cell)) if *cell == Cell::new(CellValue::Text("moves down".to_owned()))
    ));
    assert_eq!(reopened.cell(original), None);
    storage
        .submit(StorageCommand::Shutdown)
        .expect("shutdown submits");
    worker.join().expect("worker joins");
}

#[test]
fn stored_totals_answer_sums_after_a_reopen_without_loading_chunks() {
    let file = NamedTempFile::new().expect("temporary workbook path");
    let path = file.path().to_path_buf();
    let rows = 3 * 4096;

    let (events_tx, events_rx) = mpsc::channel();
    let (storage, worker) = spawn_native_worker_for_path(&path, move |event| {
        events_tx.send(event).expect("test receiver remains live");
    })
    .expect("worker starts");
    let opened = match events_rx.recv_timeout(EVENT_TIMEOUT) {
        Ok(StorageEvent::Opened(opened)) => opened.result.expect("new workbook opens"),
        other => panic!("unexpected open event: {other:?}"),
    };
    let mut sheet = VirtualSheet::opening(CacheConfig::default());
    sheet
        .install_opened(opened.metadata, opened.allocated_chunks)
        .expect("installs");
    let mut expected = 0.0;
    for row in (0..rows).step_by(7) {
        let value = (row as f64) * 0.1 - 300.0;
        sheet
            .commit_input(CellPosition::new(row, 0), &value.to_string())
            .expect("edit");
        expected += value;
    }
    sheet
        .commit_input(CellPosition::new(1, 0), "label")
        .expect("edit");
    sheet
        .commit_input(CellPosition::new(2, 0), "TRUE")
        .expect("edit");
    submit_all_writeback(&storage, &events_rx, &mut sheet);
    // Overwrite a stored value: the second write must replace its totals.
    sheet
        .commit_input(CellPosition::new(0, 0), "1000")
        .expect("edit");
    expected += 1000.0 + 300.0;
    submit_all_writeback(&storage, &events_rx, &mut sheet);
    storage
        .submit(StorageCommand::Shutdown)
        .expect("shutdown submits");
    assert!(matches!(
        events_rx.recv_timeout(EVENT_TIMEOUT),
        Ok(StorageEvent::WorkerStopped)
    ));
    worker.join().expect("worker joins");

    let (reopen_tx, reopen_rx) = mpsc::channel();
    let (storage, worker) = spawn_native_worker_for_path(&path, move |event| {
        reopen_tx.send(event).expect("reopen receiver remains live");
    })
    .expect("reopen worker starts");
    let opened = match reopen_rx.recv_timeout(EVENT_TIMEOUT) {
        Ok(StorageEvent::Opened(opened)) => opened.result.expect("workbook reopens"),
        other => panic!("unexpected reopen event: {other:?}"),
    };
    assert_eq!(opened.chunk_totals.len(), 3, "every chunk stored totals");
    let mut reopened = VirtualSheet::opening(CacheConfig::default());
    reopened
        .install_opened(opened.metadata, opened.allocated_chunks)
        .expect("installs");
    reopened.install_chunk_summaries(opened.chunk_summaries);
    reopened.install_chunk_totals(opened.chunk_totals);

    let column = CellRegion::new(0, rows, 0, 1).expect("column A");
    let aggregate = reopened.aggregate(column);
    assert!(aggregate.is_complete(), "{:?}", aggregate.missing);
    assert!(aggregate.scanned.is_empty(), "nothing was resident");
    let numbers = (0..rows).step_by(7).count() as u64;
    assert_eq!(aggregate.totals.numbers, numbers);
    assert_eq!(aggregate.totals.cells, numbers + 2);
    assert!(
        (aggregate.totals.sum - expected).abs() <= 1e-9 * expected.abs().max(1.0),
        "{} vs {expected}",
        aggregate.totals.sum
    );
    assert_eq!(aggregate.totals.max, Some(1000.0));
    assert_eq!(reopened.cache_stats().resident_chunks, 0, "nothing loaded");

    storage
        .submit(StorageCommand::Shutdown)
        .expect("shutdown submits");
    assert!(matches!(
        reopen_rx.recv_timeout(EVENT_TIMEOUT),
        Ok(StorageEvent::WorkerStopped)
    ));
    worker.join().expect("worker joins");
}

fn submit_all_writeback(
    storage: &impl StoragePort,
    events: &mpsc::Receiver<StorageEvent>,
    sheet: &mut VirtualSheet,
) {
    while let Some(plan) = sheet.take_writeback_plan() {
        let request_id = plan.request_id;
        storage
            .submit(StorageCommand::WriteChunks {
                request_id,
                chunks: plan.chunks,
                metadata: plan.metadata,
            })
            .expect("write submits");
        match events.recv_timeout(EVENT_TIMEOUT) {
            Ok(StorageEvent::ChunksWritten(result)) => {
                result.result.expect("write transaction succeeds");
                sheet.acknowledge_write(result.request_id);
            }
            other => panic!("unexpected write event: {other:?}"),
        }
    }
}
