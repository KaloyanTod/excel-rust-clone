//! Inserting and deleting rows and columns, undo, and reclamation.

use super::*;

#[test]
fn inserting_rows_shifts_cells_and_sizes_without_rewriting_chunks() {
    let mut sheet = clean_sheet_with(&[(0, 0, "a"), (9, 0, "b")]);
    sheet.set_row_height(9, 40.0).expect("height");
    while let Some(plan) = sheet.take_writeback_plan() {
        sheet.acknowledge_write(plan.request_id);
    }

    let edit = sheet
        .insert(DimensionAxis::Row, 5, 3)
        .expect("valid insert")
        .expect("rows above content move");
    assert_eq!(edit.axis, DimensionAxis::Row);
    assert_eq!(sheet.cell(at(0, 0)), Some(&text("a")));
    assert_eq!(sheet.cell(at(9, 0)), None);
    assert_eq!(sheet.cell(at(12, 0)), Some(&text("b")));
    assert_eq!(sheet.row_height(12), 40.0);
    assert_eq!(sheet.row_height(9), spreadsheet_core::DEFAULT_ROW_HEIGHT);

    let plan = sheet.take_writeback_plan().expect("the new map is saved");
    assert!(plan.chunks.is_empty(), "no chunk is rewritten");
    assert!(plan.metadata.is_some());
}

#[test]
fn inserting_past_the_content_changes_nothing() {
    let mut sheet = clean_sheet_with(&[(0, 0, "a"), (3, 2, "b")]);
    let revision = sheet.revision();
    assert_eq!(sheet.insert(DimensionAxis::Row, 4, 10), Ok(None));
    assert_eq!(sheet.insert(DimensionAxis::Column, 3, 1), Ok(None));
    assert_eq!(sheet.revision(), revision);
    assert!(sheet.take_writeback_plan().is_none());
}

#[test]
fn an_insert_that_would_push_content_off_the_sheet_is_refused() {
    let mut sheet = clean_sheet_with(&[(SHEET_ROWS - 2, 0, "edge")]);
    assert!(matches!(
        sheet.insert(DimensionAxis::Row, 0, 5),
        Err(SheetError::ContentWouldLeaveSheet {
            axis: DimensionAxis::Row
        })
    ));
    assert_eq!(sheet.cell(at(SHEET_ROWS - 2, 0)), Some(&text("edge")));
}

#[test]
fn deleting_rows_hides_cells_and_clamps_to_the_content() {
    let mut sheet = clean_sheet_with(&[(0, 0, "a"), (2, 0, "c"), (4, 0, "e")]);
    let edit = sheet
        .delete(DimensionAxis::Row, 2, 2)
        .expect("valid delete")
        .expect("content moves up");
    assert_eq!(edit.detached, [IdRange::new(2, 2)]);
    assert_eq!(sheet.cell(at(2, 0)), Some(&text("e")));
    assert_eq!(sheet.cell(at(4, 0)), None);

    let edit = sheet
        .delete(DimensionAxis::Row, 1, 1_000_000)
        .expect("valid delete")
        .expect("content moves up");
    assert_eq!(edit.detached, [IdRange::new(1, 1), IdRange::new(4, 1)]);
    assert_eq!(sheet.cell(at(0, 0)), Some(&text("a")));
    assert_eq!(sheet.content_end(DimensionAxis::Row), 1);
    assert_eq!(sheet.delete(DimensionAxis::Row, 5, 3), Ok(None));
}

#[test]
fn undoing_a_delete_restores_hidden_cells_and_cancels_reclamation() {
    let mut sheet = clean_sheet_with(&[(0, 0, "a"), (1, 0, "b"), (2, 0, "c")]);
    let edit = sheet
        .delete(DimensionAxis::Row, 1, 1)
        .expect("delete")
        .expect("moves");
    assert_eq!(sheet.cell(at(1, 0)), Some(&text("c")));
    sheet.apply_axis(DimensionAxis::Row, &edit.before, &[]);
    assert_eq!(sheet.cell(at(1, 0)), Some(&text("b")));
    sheet.release_detached(DimensionAxis::Row, &edit.detached);
    assert_eq!(sheet.reclaim_step(), ReclaimStep::Idle);

    sheet.apply_axis(DimensionAxis::Row, &edit.after, &edit.detached);
    assert_eq!(sheet.cell(at(1, 0)), Some(&text("c")));
}

#[test]
fn columns_shift_like_rows() {
    let mut sheet = clean_sheet_with(&[(1, 1, "x")]);
    sheet.set_column_width(1, 150.0).expect("width");
    let _ = sheet
        .insert(DimensionAxis::Column, 0, 2)
        .expect("insert")
        .expect("moves");
    assert_eq!(sheet.cell(at(1, 3)), Some(&text("x")));
    assert_eq!(sheet.column_width(3), 150.0);
    assert_eq!(sheet.content_end(DimensionAxis::Column), 4);
}

#[test]
fn released_detached_rows_are_reclaimed_one_chunk_at_a_time() {
    let mut sheet = clean_sheet_with(&[(1, 0, "x"), (2, 0, "y"), (4, 1, "keep")]);
    let edit = sheet
        .delete(DimensionAxis::Row, 1, 2)
        .expect("delete")
        .expect("moves");
    assert_eq!(sheet.populated_cell_count(), 3);
    assert_eq!(sheet.reclaim_step(), ReclaimStep::Idle, "pinned by undo");

    sheet.release_detached(DimensionAxis::Row, &edit.detached);
    assert_eq!(sheet.reclaim_step(), ReclaimStep::Progress);
    assert_eq!(sheet.populated_cell_count(), 1);
    assert_eq!(sheet.cell(at(2, 1)), Some(&text("keep")));
    assert_eq!(sheet.reclaim_step(), ReclaimStep::Idle);
    let plan = sheet
        .take_writeback_plan()
        .expect("reclaimed chunk is saved");
    assert_eq!(plan.chunks.len(), 1);
    assert!(
        plan.metadata
            .expect("detached list changed")
            .detached_rows
            .is_empty()
    );
}

#[test]
fn reclamation_waits_for_unloaded_chunks() {
    let position = at(5_000_000, 0);
    let (key, local) = address(position);
    let mut sheet = VirtualSheet::opening(config(1024 * 1024));
    let mut metadata = VirtualSheet::new(config(0)).metadata_snapshot();
    metadata.detached_rows = vec![IdRange::new(position.row, 1)];
    metadata.row_layout = {
        let mut map = spreadsheet_core::AxisMap::identity(SHEET_ROWS);
        let _ = map.delete(position.row, 1).expect("delete");
        map.layout()
    };
    sheet.install_opened(Some(metadata), [key]).expect("opens");

    assert_eq!(sheet.reclaim_step(), ReclaimStep::Waiting(key));
    let (_, plan) = sheet.plan_region(one_cell_region(at(0, 0)), 1);
    let plan = plan.expect("the reclaimer's chunk is requested");
    assert!(plan.keys.contains(&key));
    sheet.complete_load(
        plan.request_id,
        1,
        [LoadedChunk {
            key,
            data: Some(decoded(local, "detached")),
        }],
    );
    assert_eq!(sheet.reclaim_step(), ReclaimStep::Progress);
    assert_eq!(sheet.reclaim_step(), ReclaimStep::Idle);
    assert!(sheet.has_pending_writeback());
}

#[test]
fn content_end_uses_chunk_summaries_through_the_maps() {
    let mut sheet = clean_sheet_with(&[(100, 3, "far")]);
    assert_eq!(sheet.content_end(DimensionAxis::Row), 101);
    assert_eq!(sheet.content_end(DimensionAxis::Column), 4);
    let _ = sheet
        .delete(DimensionAxis::Row, 100, 1)
        .expect("delete")
        .expect("moves");
    assert_eq!(sheet.content_end(DimensionAxis::Row), 0);
}

#[test]
fn unknown_chunk_summaries_start_conservative_and_become_exact() {
    let (key, _) = address(at(0, 0));
    let mut sheet = VirtualSheet::opening(config(1024 * 1024));
    sheet.install_opened(None, [key]).expect("opens");
    assert_eq!(sheet.content_end(DimensionAxis::Row), 4096);
    sheet.install_chunk_summaries([(key, ChunkSummary::single(LocalCellPosition::new(2, 1)))]);
    assert_eq!(sheet.content_end(DimensionAxis::Row), 3);
    assert_eq!(sheet.content_end(DimensionAxis::Column), 2);
}

#[test]
fn restructured_maps_survive_a_reopen() {
    let mut sheet = clean_sheet_with(&[(9, 0, "b")]);
    let _ = sheet
        .insert(DimensionAxis::Row, 0, 5)
        .expect("insert")
        .expect("moves");
    let snapshot = sheet.metadata_snapshot();
    let (key, local) = address(at(9, 0));

    let mut reopened = VirtualSheet::opening(config(1024 * 1024));
    reopened
        .install_opened(Some(snapshot), [key])
        .expect("valid metadata");
    assert!(matches!(
        reopened.availability(at(14, 0)),
        CellAvailability::Loading(found) if found == key
    ));
    let (_, plan) = reopened.plan_region(one_cell_region(at(14, 0)), 1);
    reopened.complete_load(
        plan.expect("load").request_id,
        1,
        [LoadedChunk {
            key,
            data: Some(decoded(local, "b")),
        }],
    );
    assert_eq!(reopened.cell(at(14, 0)), Some(&text("b")));
}
