//! Unit tests of [`VirtualSheet`], grouped like its modules.

mod aggregate;
mod cache;
mod jump;
mod structure;
mod writeback;

use std::sync::Arc;

use super::*;
use spreadsheet_core::{CellValue, SheetView};

/// Chunk address of a visible position on a sheet that was never restructured.
fn address(position: CellPosition) -> (ChunkKey, LocalCellPosition) {
    ChunkShape::default().address(CellId::new(position.row, position.column))
}

fn known(key: ChunkKey) -> ChunkSummary {
    let _ = key;
    ChunkSummary::single(LocalCellPosition::new(0, 0))
}

fn config(bytes: usize) -> CacheConfig {
    CacheConfig {
        max_estimated_decoded_bytes: bytes,
        prefetch_chunk_margin: 0,
    }
}

fn text(value: &str) -> Cell {
    Cell::new(CellValue::Text(value.to_owned()))
}

fn one_cell_region(position: CellPosition) -> CellRegion {
    CellRegion::single(position).expect("valid test coordinate")
}

fn decoded(local: LocalCellPosition, value: &str) -> Arc<DecodedChunk> {
    let mut chunk = DecodedChunk::default();
    let _ = chunk.set_cell(local, text(value));
    Arc::new(chunk)
}

fn clean_sheet_with(cells: &[(u64, u64, &str)]) -> VirtualSheet {
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    for (row, column, value) in cells {
        sheet
            .commit_input(CellPosition::new(*row, *column), value)
            .expect("edit");
    }
    while let Some(plan) = sheet.take_writeback_plan() {
        sheet.acknowledge_write(plan.request_id);
    }
    sheet
}

fn at(row: u64, column: u64) -> CellPosition {
    CellPosition::new(row, column)
}

fn number(sheet: &mut VirtualSheet, row: u64, column: u64, value: f64) {
    sheet
        .set_cell(at(row, column), Cell::new(CellValue::Number(value)))
        .expect("edit");
}

fn write_all(sheet: &mut VirtualSheet) {
    while let Some(plan) = sheet.take_writeback_plan() {
        sheet.acknowledge_write(plan.request_id);
    }
}
