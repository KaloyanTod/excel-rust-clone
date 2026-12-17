//! Loading, pinning, eviction, quarantine and edit batches.

use super::*;

#[test]
fn confirmed_empty_region_submits_no_read() {
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    let (stats, plan) = sheet.plan_region(one_cell_region(CellPosition::new(5_000_000, 0)), 1);
    assert_eq!(stats.required_chunks, 1);
    assert_eq!(stats.confirmed_empty_chunks, 1);
    assert_eq!(stats.requested_chunks, 0);
    assert!(stats.ready);
    assert!(plan.is_none());
    assert_eq!(sheet.cache_stats().in_flight_reads, 0);
}

#[test]
fn directory_absent_cell_is_immediately_editable() {
    let position = CellPosition::new(5_000_000, 70);
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    assert!(matches!(
        sheet.availability(position),
        CellAvailability::Ready(None)
    ));
    let mutation = sheet.commit_input(position, "new").expect("immediate edit");
    assert_eq!(sheet.directory.len(), 1);
    assert!(sheet.directory.contains(&mutation.chunk_key));
    assert_eq!(sheet.cell(position), Some(&text("new")));
}

#[test]
fn allocated_unloaded_chunk_is_deduplicated_and_cannot_be_edited() {
    let position = CellPosition::new(4096, 64);
    let key = address(position).0;
    let mut sheet = VirtualSheet::opening(config(1024 * 1024));
    sheet
        .install_opened(None, [key])
        .expect("valid empty metadata");

    assert!(matches!(
        sheet.availability(position),
        CellAvailability::Loading(found) if found == key
    ));
    assert!(matches!(
        sheet.commit_input(position, "do not overwrite"),
        Err(SheetError::ChunkNotReady(found)) if found == key
    ));

    let (_, first) = sheet.plan_region(one_cell_region(position), 7);
    let first = first.expect("allocated key loads");
    assert_eq!(first.keys, vec![key]);
    let (stats, duplicate) = sheet.plan_region(one_cell_region(position), 7);
    assert!(duplicate.is_none());
    assert_eq!(stats.requested_chunks, 0);
    let cache_stats = sheet.cache_stats();
    assert_eq!(cache_stats.misses, 2);
    assert_eq!(cache_stats.in_flight_reads, 1);
}

#[test]
fn every_visible_key_is_considered_before_capped_prefetch_candidates() {
    let shape = ChunkShape::default();
    let last_key = ChunkKey::new(0, 1_024);
    let mut sheet = VirtualSheet::opening(config(1024 * 1024));
    sheet.install_opened(None, [last_key]).expect("opens");
    let region = CellRegion::new(0, 1, 0, 1_025_u64 * u64::from(shape.columns))
        .expect("wide visible region");

    let (stats, plan) = sheet.plan_region(region, 1);
    let plan = plan.expect("the final visible allocated key is not truncated");
    assert_eq!(stats.required_chunks, 1_025);
    assert_eq!(plan.keys, vec![last_key]);
}

#[test]
fn deferred_interaction_requests_its_chunk_after_viewport_moves_away() {
    let pending_position = CellPosition::new(5_000_000, 0);
    let key = address(pending_position).0;
    let mut sheet = VirtualSheet::opening(config(1024 * 1024));
    sheet.install_opened(None, [key]).expect("opens");
    sheet.pin_cell(pending_position).expect("interaction pin");

    let (_, plan) = sheet.plan_region(one_cell_region(CellPosition::new(0, 0)), 4);
    let plan = plan.expect("interaction chunk is requested offscreen");
    assert!(plan.keys.contains(&key));
}

#[test]
fn stale_view_completion_is_merged_but_not_allowed_to_replace_dirty_data() {
    let position = CellPosition::new(0, 0);
    let local = LocalCellPosition::new(0, 0);
    let key = ChunkKey::new(0, 0);
    let mut sheet = VirtualSheet::opening(config(1024 * 1024));
    sheet.install_opened(None, [key]).expect("opens");
    let (_, plan) = sheet.plan_region(one_cell_region(position), 10);
    let plan = plan.expect("load planned");
    sheet.complete_load(
        plan.request_id,
        9,
        [LoadedChunk {
            key,
            data: Some(decoded(local, "persisted")),
        }],
    );
    assert_eq!(
        sheet.cell(position),
        Some(&text("persisted")),
        "older view epochs still contain valid workbook data"
    );

    sheet
        .commit_input(position, "newer")
        .expect("resident edit");
    sheet.complete_load(
        plan.request_id,
        8,
        [LoadedChunk {
            key,
            data: Some(decoded(local, "stale")),
        }],
    );
    assert_eq!(sheet.cell(position), Some(&text("newer")));
}

#[test]
fn navigating_away_unpins_and_evicts_a_stale_completion_normally() {
    let position = CellPosition::new(5_000_000, 70);
    let (key, local) = address(position);
    let mut sheet = VirtualSheet::opening(config(0));
    sheet.install_opened(None, [key]).expect("opens");
    let (_, plan) = sheet.plan_region(one_cell_region(position), 10);
    let plan = plan.expect("distant load");

    let _ = sheet.plan_region(one_cell_region(CellPosition::new(0, 0)), 11);
    sheet.complete_load(
        plan.request_id,
        plan.view_epoch,
        [LoadedChunk {
            key,
            data: Some(decoded(local, "stale but valid")),
        }],
    );

    assert!(sheet.cache.peek(&key).is_none());
    assert!(sheet.directory.contains(&key));
    assert_eq!(sheet.cache_stats().evictions, 1);
    assert!(matches!(
        sheet.availability(position),
        CellAvailability::Loading(found) if found == key
    ));
}

#[test]
fn visible_keys_remain_pinned_while_clean_offscreen_keys_evict() {
    let mut first = DecodedChunk::default();
    let _ = first.set_cell(LocalCellPosition::new(0, 0), text("first"));
    let bytes = first.estimated_decoded_bytes();
    let mut sheet = VirtualSheet::new(config(bytes));
    let first_key = ChunkKey::new(0, 0);
    let second_key = ChunkKey::new(1, 0);
    sheet.directory.set_summary(first_key, known(first_key));
    sheet.directory.set_summary(second_key, known(second_key));
    sheet.insert_clean_entry_arc(first_key, Arc::new(first));
    let _ = sheet.plan_region(one_cell_region(CellPosition::new(0, 0)), 1);
    sheet.insert_clean_entry_arc(second_key, decoded(LocalCellPosition::new(0, 0), "second"));
    sheet.maintain_cache();

    assert!(sheet.cache.peek(&first_key).is_some());
    assert!(sheet.cache.peek(&second_key).is_none());
    let stats = sheet.cache_stats();
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.evictions, 1);
    assert!(stats.resident_bytes <= bytes);
}

#[test]
fn all_pinned_and_oversized_cache_maintenance_terminates_over_budget() {
    let mut sheet = VirtualSheet::new(config(0));
    for key in [ChunkKey::new(0, 0), ChunkKey::new(0, 1)] {
        sheet.directory.set_summary(key, known(key));
        sheet.insert_clean_entry_arc(key, decoded(LocalCellPosition::new(0, 0), "oversized"));
    }
    let region = CellRegion::new(0, 1, 0, 65).expect("two column chunks");
    let _ = sheet.plan_region(region, 1);
    sheet.maintain_cache();
    let stats = sheet.cache_stats();
    assert_eq!(stats.resident_chunks, 2);
    assert!(stats.resident_bytes > 0);
}

#[test]
fn interaction_pin_survives_viewport_changes_until_explicit_release() {
    let position = CellPosition::new(0, 0);
    let key = ChunkKey::new(0, 0);
    let mut sheet = VirtualSheet::new(config(0));
    sheet.directory.set_summary(key, known(key));
    sheet.insert_clean_entry_arc(key, decoded(LocalCellPosition::new(0, 0), "being edited"));
    sheet.pin_cell(position).expect("valid pin");
    let _ = sheet.plan_region(one_cell_region(CellPosition::new(5_000_000, 0)), 2);
    assert!(sheet.cache.peek(&key).is_some());

    sheet.unpin_cell(position);
    assert!(sheet.cache.peek(&key).is_none());
}

#[test]
fn revision_counts_document_mutations_only() {
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    let start = sheet.revision();
    sheet
        .commit_input(CellPosition::new(0, 0), "a")
        .expect("edit");
    let after_edit = sheet.revision();
    assert!(after_edit > start);
    sheet
        .commit_input(CellPosition::new(7, 7), "")
        .expect("no-op clear");
    assert_eq!(sheet.revision(), after_edit);
    sheet.set_row_height(3, 40.0).expect("height");
    assert!(sheet.revision() > after_edit);
}

#[test]
fn interaction_pins_are_reference_counted() {
    let position = CellPosition::new(0, 0);
    let key = ChunkKey::new(0, 0);
    let mut sheet = VirtualSheet::new(config(0));
    sheet.directory.set_summary(key, known(key));
    sheet.insert_clean_entry_arc(key, decoded(LocalCellPosition::new(0, 0), "shared"));
    sheet.pin_cell(position).expect("editor pin");
    sheet.pin_cell(position).expect("pending action pin");
    let _ = sheet.plan_region(one_cell_region(CellPosition::new(5_000_000, 0)), 2);

    sheet.unpin_cell(position);
    assert!(sheet.cache.peek(&key).is_some(), "one pin is still held");
    sheet.unpin_cell(position);
    assert!(sheet.cache.peek(&key).is_none());
}

#[test]
fn unreadable_chunk_is_quarantined_instead_of_treated_as_empty() {
    let position = CellPosition::new(5_000_000, 0);
    let key = address(position).0;
    let mut sheet = VirtualSheet::opening(config(1024 * 1024));
    sheet.install_opened(None, [key]).expect("opens");
    let (_, plan) = sheet.plan_region(one_cell_region(position), 1);
    let plan = plan.expect("load planned");

    sheet.mark_unreadable([key]);
    sheet.complete_load(plan.request_id, plan.view_epoch, []);

    assert_eq!(sheet.unreadable_chunk_count(), 1);
    assert!(matches!(
        sheet.availability(position),
        CellAvailability::Unreadable(found) if found == key
    ));
    assert!(matches!(
        sheet.commit_input(position, "would overwrite"),
        Err(SheetError::ChunkUnreadable(found)) if found == key
    ));
    let (stats, again) = sheet.plan_region(one_cell_region(position), 2);
    assert!(again.is_none(), "an unreadable chunk is never re-requested");
    assert!(!stats.ready);
    assert!(sheet.take_writeback_plan().is_none());
}

#[test]
fn failed_batch_waits_for_an_explicit_retry() {
    let position = CellPosition::new(0, 0);
    let key = ChunkKey::new(0, 0);
    let mut sheet = VirtualSheet::opening(config(1024 * 1024));
    sheet.install_opened(None, [key]).expect("opens");
    let (_, plan) = sheet.plan_region(one_cell_region(position), 1);
    sheet.fail_load(plan.expect("load planned").request_id);

    let (_, deferred) = sheet.plan_region(one_cell_region(position), 1);
    assert!(deferred.is_none(), "no hot retry loop after a failure");
    assert!(sheet.has_deferred_loads());

    sheet.retry_deferred_loads();
    let (_, retried) = sheet.plan_region(one_cell_region(position), 1);
    assert_eq!(retried.expect("retry planned").keys, vec![key]);
}

#[test]
fn batch_changes_apply_all_or_nothing() {
    let ready = CellPosition::new(0, 0);
    let loading = CellPosition::new(5_000_000, 0);
    let loading_key = address(loading).0;
    let mut sheet = VirtualSheet::opening(config(1024 * 1024));
    sheet.install_opened(None, [loading_key]).expect("opens");
    let changes = vec![
        CellChange::set(ready, text("one")),
        CellChange::set(loading, text("two")),
    ];

    assert_eq!(
        sheet.keys_requiring_load(
            changes
                .iter()
                .filter_map(|change| sheet.chunk_key_of(change.position))
        ),
        vec![loading_key]
    );
    assert!(matches!(
        sheet.apply_changes(&changes),
        Err(SheetError::ChunkNotReady(found)) if found == loading_key
    ));
    assert_eq!(sheet.cell(ready), None, "nothing was applied");

    let (_, plan) = sheet.plan_region(one_cell_region(loading), 1);
    sheet.complete_load(
        plan.expect("load").request_id,
        1,
        [LoadedChunk {
            key: loading_key,
            data: Some(decoded(address(loading).1, "persisted")),
        }],
    );
    let inverse = sheet.apply_changes(&changes).expect("all chunks ready");
    assert_eq!(sheet.cell(ready), Some(&text("one")));
    assert_eq!(sheet.cell(loading), Some(&text("two")));
    assert_eq!(
        inverse,
        vec![
            CellChange::set(loading, text("persisted")),
            CellChange::clear(ready),
        ]
    );
    sheet.apply_changes(&inverse).expect("inverse applies");
    assert_eq!(sheet.cell(ready), None);
    assert_eq!(sheet.cell(loading), Some(&text("persisted")));
}

#[test]
fn region_scan_finds_populated_cells_in_allocated_chunks_only() {
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    for position in [
        CellPosition::new(1, 1),
        CellPosition::new(4_100, 1),
        CellPosition::new(9_000_000, 9_000_000),
    ] {
        sheet.commit_input(position, "x").expect("edit");
    }
    let region = CellRegion::new(0, 5_000, 0, u64::MAX).expect("tall wide region");
    assert_eq!(
        sheet.allocated_chunks_in(region),
        vec![ChunkKey::new(0, 0), ChunkKey::new(1, 0)]
    );
    assert_eq!(
        sheet.populated_cells_in(region).expect("resident"),
        vec![CellPosition::new(1, 1), CellPosition::new(4_100, 1)]
    );
}

#[test]
fn a_fully_resident_sheet_stays_sparse_across_distant_chunks() {
    let mut sheet = VirtualSheet::new(config(usize::MAX));
    let a1 = CellPosition::new(0, 0);
    let distant = CellPosition::new(5_000_000, 0);
    sheet.commit_input(a1, "A1").expect("edit");
    sheet.commit_input(distant, "5000000").expect("edit");
    assert_eq!(sheet.populated_cell_count(), 2);
    assert_eq!(sheet.directory().len(), 2);
    assert!(sheet.cell(CellPosition::new(2_500_000, 0)).is_none());
    sheet.commit_input(a1, "").expect("clear");
    // An emptied chunk leaves the directory once its deletion is written.
    write_all(&mut sheet);
    assert_eq!(sheet.populated_cell_count(), 1);
    assert_eq!(sheet.directory().len(), 1);
    assert_eq!(sheet.cache_stats().resident_chunks, 1);
}

#[test]
fn sizes_reach_the_sheet_edge_and_are_validated() {
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    let last_column = spreadsheet_core::SHEET_COLUMNS - 1;
    sheet.set_row_height(5_000_000, 33.0).expect("valid height");
    sheet
        .set_column_width(last_column, 144.0)
        .expect("valid width");
    assert_eq!(sheet.row_height(5_000_000), 33.0);
    assert_eq!(sheet.column_width(last_column), 144.0);
    assert!(sheet.set_column_width(last_column + 1, 144.0).is_err());
    assert!(sheet.set_row_height(1, f32::NAN).is_err());
}

#[test]
fn ids_sizes_and_view_chunks_for_the_screen() {
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    sheet.commit_input(at(5, 1), "x").expect("edit");
    let id = sheet.cell_id(at(5, 1)).expect("mapped");
    let row_id = id.row;
    assert!(
        sheet
            .set_size(DimensionAxis::Row, row_id, 40.0)
            .expect("valid")
    );
    let _ = sheet
        .insert(DimensionAxis::Row, 0, 2)
        .expect("insert")
        .expect("moves");
    assert_eq!(sheet.position_of(id), Some(at(7, 1)));
    assert_eq!(sheet.row_height(7), 40.0, "the size followed its row");
    let _ = sheet.delete(DimensionAxis::Row, 7, 1).expect("delete");
    assert_eq!(sheet.position_of(id), None, "deleted");
    assert!(
        !sheet
            .set_size(DimensionAxis::Row, row_id, 50.0)
            .expect("valid"),
        "deleted rows keep their size"
    );

    let region = CellRegion::new(0, 10, 0, 3).expect("region");
    let keys = sheet.view_keys(region, 1, 100);
    assert!(keys.contains(&ChunkKey::new(0, 0)));
    assert!(keys.contains(&ChunkKey::new(1, 1)), "the margin");
    let mut unique = keys.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), keys.len());
    assert_eq!(sheet.view_keys(region, 1, 2).len(), 2, "capped");

    assert!(matches!(
        sheet.view_chunk(ChunkKey::new(0, 0)),
        Some(spreadsheet_core::ViewChunk::Data(_))
    ));
    assert_eq!(
        sheet.view_chunk(ChunkKey::new(9, 9)),
        Some(spreadsheet_core::ViewChunk::Empty)
    );
}
