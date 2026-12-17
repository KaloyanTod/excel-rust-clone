//! Write generations, acknowledgements, restore points and closing.

use super::*;

#[test]
fn dirty_entry_is_not_evicted_until_exact_write_acknowledgement() {
    let position = CellPosition::new(0, 0);
    let mut sheet = VirtualSheet::new(config(0));
    sheet
        .commit_input(position, "dirty")
        .expect("edit succeeds");
    assert_eq!(sheet.cache_stats().dirty_chunks, 1);
    assert_eq!(sheet.cache_stats().resident_chunks, 1);

    let plan = sheet.take_writeback_plan().expect("dirty write planned");
    sheet.acknowledge_write(plan.request_id);
    let stats = sheet.cache_stats();
    assert_eq!(stats.dirty_chunks, 0);
    assert_eq!(stats.resident_chunks, 0);
    assert!(matches!(
        sheet.availability(position),
        CellAvailability::Loading(_)
    ));
}

#[test]
fn stale_write_acknowledgement_never_cleans_newer_generation() {
    let position = CellPosition::new(0, 0);
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    let first = sheet.commit_input(position, "one").expect("first edit");
    let first_plan = sheet.take_writeback_plan().expect("first write");
    let second = sheet.commit_input(position, "two").expect("second edit");
    assert!(second.generation > first.generation);

    sheet.acknowledge_write(first_plan.request_id);
    assert!(sheet.has_pending_writeback());
    assert_eq!(sheet.cache_stats().dirty_chunks, 1);
    let second_plan = sheet.take_writeback_plan().expect("newer write remains");
    assert_eq!(second_plan.chunks[0].generation, second.generation);
    sheet.acknowledge_write(second_plan.request_id);
    assert!(!sheet.has_pending_writeback());
}

#[test]
fn stale_metadata_acknowledgement_keeps_newer_metadata_dirty() {
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    sheet.set_row_height(1, 30.0).expect("first metadata edit");
    let first = sheet.take_writeback_plan().expect("metadata write");
    assert_eq!(
        first.metadata.as_ref().map(|metadata| metadata.generation),
        Some(1)
    );
    sheet.set_row_height(2, 31.0).expect("newer metadata edit");

    sheet.acknowledge_write(first.request_id);
    let second = sheet
        .take_writeback_plan()
        .expect("newer metadata stays dirty");
    assert_eq!(
        second.metadata.as_ref().map(|metadata| metadata.generation),
        Some(2)
    );
}

#[test]
fn failed_write_releases_in_flight_markers_but_preserves_dirty_state() {
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    sheet
        .commit_input(CellPosition::new(0, 0), "retry")
        .expect("edit");
    let failed = sheet.take_writeback_plan().expect("first attempt");
    sheet.fail_write(failed.request_id);
    assert_eq!(sheet.cache_stats().dirty_chunks, 1);
    assert_eq!(sheet.cache_stats().in_flight_writes, 0);
    assert!(sheet.take_writeback_plan().is_some());
}

#[test]
fn clearing_last_cell_deletes_directory_and_decoded_entry_after_ack() {
    let position = CellPosition::new(5_000_000, 0);
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    let inserted = sheet.commit_input(position, "value").expect("insert");
    let write = sheet.take_writeback_plan().expect("insert write");
    sheet.acknowledge_write(write.request_id);
    assert!(sheet.directory.contains(&inserted.chunk_key));

    sheet.commit_input(position, "").expect("clear");
    let deletion = sheet.take_writeback_plan().expect("deletion write");
    assert!(deletion.chunks[0].data.is_empty());
    sheet.acknowledge_write(deletion.request_id);
    assert!(!sheet.directory.contains(&inserted.chunk_key));
    assert_eq!(sheet.cache_stats().resident_chunks, 0);
    assert_eq!(sheet.populated_cell_count(), 0);
}

#[test]
fn open_snapshot_reconstructs_restore_point_dimensions_and_directory() {
    let mut source = VirtualSheet::new(config(1024 * 1024));
    source.set_restore_point(CellPosition::new(5_000_000, 70));
    source.set_row_height(5_000_000, 31.0).expect("row size");
    source.set_column_width(70, 155.0).expect("column size");
    let mutation = source
        .commit_input(CellPosition::new(5_000_000, 70), "persisted")
        .expect("cell");
    let snapshot = source.metadata_snapshot();

    let mut reopened = VirtualSheet::opening(config(1024 * 1024));
    reopened
        .install_opened(Some(snapshot), [mutation.chunk_key])
        .expect("metadata validates");
    assert_eq!(reopened.restore_point(), CellPosition::new(5_000_000, 70));
    assert_eq!(reopened.row_height(5_000_000), 31.0);
    assert_eq!(reopened.column_width(70), 155.0);
    assert_eq!(reopened.populated_cell_count(), 1);
    assert!(matches!(
        reopened.availability(CellPosition::new(5_000_000, 70)),
        CellAvailability::Loading(key) if key == mutation.chunk_key
    ));
}

#[test]
fn moving_the_restore_point_never_schedules_a_write() {
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    let before = sheet.revision();
    for row in 0..100 {
        sheet.set_restore_point(CellPosition::new(row, 3));
    }
    assert_eq!(sheet.revision(), before);
    assert!(!sheet.has_pending_writeback());
    assert!(sheet.take_writeback_plan().is_none());
}

#[test]
fn restore_point_rides_along_with_the_next_metadata_write() {
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    sheet.set_restore_point(CellPosition::new(9, 4));
    sheet.set_column_width(4, 150.0).expect("width");
    let plan = sheet.take_writeback_plan().expect("metadata write");
    assert_eq!(
        plan.metadata.map(|metadata| metadata.active_cell),
        Some(CellPosition::new(9, 4))
    );
}

#[test]
fn closing_persists_a_moved_restore_point_exactly_once() {
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    sheet.set_restore_point(CellPosition::new(40, 2));
    sheet.begin_closing().expect("closing starts");
    let plan = sheet
        .take_writeback_plan()
        .expect("close writes view state");
    assert_eq!(
        plan.metadata.map(|metadata| metadata.active_cell),
        Some(CellPosition::new(40, 2))
    );
    sheet.acknowledge_write(plan.request_id);
    assert!(!sheet.has_pending_writeback());

    let mut unchanged = VirtualSheet::new(config(1024 * 1024));
    unchanged.begin_closing().expect("closing starts");
    assert!(unchanged.take_writeback_plan().is_none());
}

#[test]
fn writeback_state_distinguishes_submittable_from_blocked_generations() {
    let position = CellPosition::new(0, 0);
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    assert!(!sheet.has_submittable_writeback());
    assert!(!sheet.has_unsubmitted_writeback());

    sheet.commit_input(position, "one").expect("edit");
    assert!(sheet.has_submittable_writeback());
    let first = sheet.take_writeback_plan().expect("write");
    assert!(!sheet.has_submittable_writeback());
    assert!(!sheet.has_unsubmitted_writeback());

    sheet.commit_input(position, "two").expect("newer edit");
    assert!(
        !sheet.has_submittable_writeback(),
        "the chunk and metadata already have writes in flight"
    );
    assert!(sheet.has_unsubmitted_writeback());

    sheet.acknowledge_write(first.request_id);
    assert!(sheet.has_submittable_writeback());
}

#[test]
fn closing_rejects_edits_and_cancel_restores_dirty_state() {
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    let first_flush = sheet.request_flush().expect("flush id");
    let second_flush = sheet.request_flush().expect("flush id");
    assert!(second_flush > first_flush);
    sheet.begin_closing().expect("closing starts");
    assert!(matches!(
        sheet.commit_input(CellPosition::new(0, 0), "late edit"),
        Err(SheetError::WorkbookClosing)
    ));
    sheet.cancel_closing();
    sheet
        .commit_input(CellPosition::new(0, 0), "allowed again")
        .expect("close cancellation restores edits");
}

#[test]
fn flush_failure_restores_acknowledged_close_snapshots_for_retry() {
    let position = CellPosition::new(5_000_000, 70);
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    sheet.commit_input(position, "temporary").expect("insert");
    let initial = sheet.take_writeback_plan().expect("initial write");
    sheet.acknowledge_write(initial.request_id);
    sheet.commit_input(position, "").expect("dirty deletion");

    sheet.begin_closing().expect("close checkpoint");
    let deletion = sheet.take_writeback_plan().expect("close write");
    assert!(deletion.chunks[0].data.is_empty());
    sheet.acknowledge_write(deletion.request_id);
    assert!(!sheet.has_pending_writeback());

    sheet.restore_after_flush_failure();
    assert!(sheet.has_pending_writeback());
    let retry = sheet
        .take_writeback_plan()
        .expect("retry after flush failure");
    assert_eq!(retry.chunks.len(), 1);
    assert!(retry.chunks[0].data.is_empty());
    assert!(retry.metadata.is_some());
}
