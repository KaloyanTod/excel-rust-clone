//! Renderer-facing sheet view and a fully resident compatibility model.

use crate::{CacheConfig, Cell, CellPosition, SheetDimensions, SheetError, VirtualSheet};

/// Cache-only data and dimensions needed by rendering and geometry.
///
/// Implementations must never perform storage, codec, or blocking work from
/// any method in this trait.
pub trait SheetView {
    /// Returns a ready populated cell. Missing and loading cells both render
    /// visually empty; editing code must use `VirtualSheet::availability`.
    fn cell(&self, position: CellPosition) -> Option<&Cell>;
    /// Returns the selected cell.
    fn active_cell(&self) -> CellPosition;
    /// Returns the effective row height.
    fn row_height(&self, row: u64) -> f32;
    /// Returns the effective column width.
    fn column_width(&self, column: u64) -> f32;
}

/// Fully resident compatibility wrapper used by focused model/input tests.
///
/// The desktop application owns [`VirtualSheet`] directly. This wrapper keeps
/// the small synchronous API useful for callers that deliberately need no
/// persistence, while using the same sparse chunk implementation underneath.
#[derive(Debug)]
pub struct Sheet {
    inner: VirtualSheet,
}

impl Sheet {
    /// Creates an empty fully resident sparse sheet.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: VirtualSheet::new(CacheConfig {
                max_estimated_decoded_bytes: usize::MAX,
                prefetch_chunk_margin: 0,
            }),
        }
    }

    /// Returns the underlying virtual implementation.
    #[must_use]
    pub const fn as_virtual(&self) -> &VirtualSheet {
        &self.inner
    }

    /// Returns the underlying virtual implementation mutably.
    pub fn as_virtual_mut(&mut self) -> &mut VirtualSheet {
        &mut self.inner
    }

    /// Inserts or replaces a populated cell.
    pub fn set_cell(&mut self, position: CellPosition, cell: Cell) {
        self.inner
            .set_cell(position, cell)
            .expect("a fully resident in-memory sheet accepts valid coordinates");
        self.acknowledge_in_memory_changes();
    }

    /// Removes a cell, leaving all implicit empty cells unallocated.
    pub fn clear_cell(&mut self, position: CellPosition) {
        self.inner
            .clear_cell(position)
            .expect("a fully resident in-memory sheet accepts valid coordinates");
        self.acknowledge_in_memory_changes();
    }

    /// Returns the total populated record count.
    #[must_use]
    pub const fn stored_cell_count(&self) -> usize {
        let count = self.inner.populated_cell_count();
        if count > usize::MAX as u64 {
            usize::MAX
        } else {
            count as usize
        }
    }

    /// Parses input as a number or text, clearing on an empty string.
    pub fn commit_input(&mut self, position: CellPosition, input: &str) {
        self.inner
            .commit_input(position, input)
            .expect("a fully resident in-memory sheet accepts valid coordinates");
        self.acknowledge_in_memory_changes();
    }

    /// Changes the active cell, saturating invalid exclusive-boundary input.
    pub fn set_active_cell(&mut self, position: CellPosition) {
        let valid = CellPosition::new(
            position.row.min(u64::MAX - 1),
            position.column.min(u64::MAX - 1),
        );
        self.inner
            .set_active_cell(valid)
            .expect("the compatibility sheet is open");
        self.acknowledge_in_memory_changes();
    }

    /// Moves by signed deltas without wrapping either coordinate.
    pub fn move_active_cell(&mut self, row_delta: i64, column_delta: i64) {
        let _ = self.inner.move_active_cell(row_delta, column_delta);
        self.acknowledge_in_memory_changes();
    }

    /// Stores a sparse row-height override.
    pub fn set_row_height(&mut self, row: u64, size: f32) -> Result<(), SheetError> {
        self.inner.set_row_height(row, size)?;
        self.acknowledge_in_memory_changes();
        Ok(())
    }

    /// Stores a sparse column-width override.
    pub fn set_column_width(&mut self, column: u64, size: f32) -> Result<(), SheetError> {
        self.inner.set_column_width(column, size)?;
        self.acknowledge_in_memory_changes();
        Ok(())
    }

    /// Returns all resident dimension metadata.
    #[must_use]
    pub const fn dimensions(&self) -> &SheetDimensions {
        self.inner.dimensions()
    }

    /// Convenience inherent cache-only cell lookup.
    #[must_use]
    pub fn cell(&self, position: CellPosition) -> Option<&Cell> {
        SheetView::cell(self, position)
    }

    /// Convenience inherent active-cell lookup.
    #[must_use]
    pub fn active_cell(&self) -> CellPosition {
        SheetView::active_cell(self)
    }

    /// Convenience inherent row-height lookup.
    #[must_use]
    pub fn row_height(&self, row: u64) -> f32 {
        SheetView::row_height(self, row)
    }

    /// Convenience inherent column-width lookup.
    #[must_use]
    pub fn column_width(&self, column: u64) -> f32 {
        SheetView::column_width(self, column)
    }

    fn acknowledge_in_memory_changes(&mut self) {
        while let Some(plan) = self.inner.take_writeback_plan() {
            self.inner.acknowledge_write(plan.request_id);
        }
    }
}

impl Default for Sheet {
    fn default() -> Self {
        Self::new()
    }
}

impl SheetView for Sheet {
    fn cell(&self, position: CellPosition) -> Option<&Cell> {
        self.inner.cell(position)
    }

    fn active_cell(&self) -> CellPosition {
        self.inner.active_cell()
    }

    fn row_height(&self, row: u64) -> f32 {
        self.inner.row_height(row)
    }

    fn column_width(&self, column: u64) -> f32 {
        self.inner.column_width(column)
    }
}

#[cfg(test)]
mod tests {
    use crate::{Cell, CellPosition, CellValue, Sheet, SheetView};

    #[test]
    fn compatibility_sheet_is_sparse_across_distant_chunks() {
        let mut sheet = Sheet::new();
        let a1 = CellPosition::new(0, 0);
        let distant = CellPosition::new(5_000_000, 0);
        sheet.set_cell(a1, Cell::new(CellValue::Text("A1".to_owned())));
        sheet.set_cell(distant, Cell::new(CellValue::Number(5_000_000.0)));

        assert_eq!(sheet.stored_cell_count(), 2);
        assert_eq!(sheet.as_virtual().directory().len(), 2);
        assert!(sheet.cell(CellPosition::new(2_500_000, 0)).is_none());
        sheet.clear_cell(a1);
        assert_eq!(sheet.stored_cell_count(), 1);
        assert_eq!(sheet.as_virtual().directory().len(), 1);
        assert_eq!(sheet.as_virtual().cache_stats().resident_chunks, 1);
    }

    #[test]
    fn movement_saturates_at_representation_boundaries() {
        let mut sheet = Sheet::new();
        sheet.set_active_cell(CellPosition::new(u64::MAX - 1, u64::MAX - 1));
        sheet.move_active_cell(1, 1);
        assert_eq!(
            sheet.active_cell(),
            CellPosition::new(u64::MAX - 1, u64::MAX - 1)
        );
        sheet.move_active_cell(i64::MIN, i64::MIN);
        assert_eq!(
            sheet.active_cell(),
            CellPosition::new(u64::MAX - 1 - (1_u64 << 63), u64::MAX - 1 - (1_u64 << 63))
        );
        sheet.set_active_cell(CellPosition::default());
        sheet.move_active_cell(-1, -1);
        assert_eq!(sheet.active_cell(), CellPosition::default());
    }

    #[test]
    fn dimensions_use_u64_sparse_keys_and_validate_sizes() {
        let mut sheet = Sheet::new();
        sheet.set_row_height(5_000_000, 33.0).expect("valid height");
        sheet
            .set_column_width(u64::MAX - 1, 144.0)
            .expect("valid width");
        assert_eq!(sheet.row_height(5_000_000), 33.0);
        assert_eq!(sheet.column_width(u64::MAX - 1), 144.0);
        assert!(sheet.set_row_height(1, f32::NAN).is_err());
    }

    #[test]
    fn sheet_view_is_object_safe() {
        let sheet = Sheet::new();
        let view: &dyn SheetView = &sheet;
        assert_eq!(view.active_cell(), CellPosition::default());
    }
}
