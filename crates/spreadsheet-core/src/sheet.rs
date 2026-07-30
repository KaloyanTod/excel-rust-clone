use std::collections::{BTreeMap, HashMap};

use crate::{
    Cell, CellPosition, CellValue, DEFAULT_COLUMN_WIDTH, DEFAULT_ROW_HEIGHT, DimensionAxis,
    MAX_COLUMNS, MAX_ROWS, SheetError,
    dimensions::{validate_dimension_index, validate_dimension_size},
};

/// Read-only spreadsheet data needed by a renderer.
///
/// The trait is object-safe so renderers can accept `&dyn SheetView` without
/// knowing whether cells are backed by [`Sheet`] or another storage strategy.
pub trait SheetView {
    /// Returns a populated cell, or `None` when the position is empty.
    fn cell(&self, position: CellPosition) -> Option<&Cell>;

    /// Returns the currently active cell.
    fn active_cell(&self) -> CellPosition;

    /// Returns a row's height in logical pixels.
    fn row_height(&self, row: u32) -> f32;

    /// Returns a column's width in logical pixels.
    fn column_width(&self, column: u32) -> f32;

    /// Returns the logical vertical offset at the start of `row`.
    ///
    /// Passing [`MAX_ROWS`] returns the sheet's total logical height.
    fn row_offset(&self, row: u32) -> f64;

    /// Returns the logical horizontal offset at the start of `column`.
    ///
    /// Passing [`MAX_COLUMNS`] returns the sheet's total logical width.
    fn column_offset(&self, column: u32) -> f64;
}

/// A finite spreadsheet with sparse cell and dimension storage.
#[derive(Debug, Clone)]
pub struct Sheet {
    cells: HashMap<CellPosition, Cell>,
    active_cell: CellPosition,
    default_row_height: f32,
    default_column_width: f32,
    row_heights: BTreeMap<u32, f32>,
    column_widths: BTreeMap<u32, f32>,
}

impl Sheet {
    /// Creates an empty sheet with the standard row height and column width.
    #[must_use]
    pub fn new() -> Self {
        Self {
            cells: HashMap::new(),
            active_cell: CellPosition::default(),
            default_row_height: DEFAULT_ROW_HEIGHT,
            default_column_width: DEFAULT_COLUMN_WIDTH,
            row_heights: BTreeMap::new(),
            column_widths: BTreeMap::new(),
        }
    }

    /// Creates an empty sheet with custom default dimensions.
    pub fn with_default_dimensions(row_height: f32, column_width: f32) -> Result<Self, SheetError> {
        validate_dimension_size(DimensionAxis::Row, row_height)?;
        validate_dimension_size(DimensionAxis::Column, column_width)?;

        Ok(Self {
            default_row_height: row_height,
            default_column_width: column_width,
            ..Self::new()
        })
    }

    /// Returns a populated cell, or `None` when the position is empty.
    #[must_use]
    pub fn cell(&self, position: CellPosition) -> Option<&Cell> {
        self.cells.get(&position)
    }

    /// Stores a cell at `position`.
    ///
    /// Positions beyond the finite sheet bounds are ignored. Interactive
    /// positions are normally produced through the clamped active-cell APIs.
    pub fn set_cell(&mut self, position: CellPosition, cell: Cell) {
        if Self::contains_position(position) {
            let _ = self.cells.insert(position, cell);
        }
    }

    /// Removes a populated cell, making the position empty.
    pub fn clear_cell(&mut self, position: CellPosition) {
        let _ = self.cells.remove(&position);
    }

    /// Returns the number of populated cells held in sparse storage.
    #[must_use]
    pub fn stored_cell_count(&self) -> usize {
        self.cells.len()
    }

    /// Commits an editor buffer to a position.
    ///
    /// Empty input clears the cell. Otherwise, a complete valid `f64` is
    /// stored as a number and all other input is retained verbatim as text.
    pub fn commit_input(&mut self, position: CellPosition, input: &str) {
        if input.is_empty() {
            self.clear_cell(position);
        } else {
            self.set_cell(position, Cell::new(CellValue::parse_editor_input(input)));
        }
    }

    /// Returns the currently active cell.
    #[must_use]
    pub const fn active_cell(&self) -> CellPosition {
        self.active_cell
    }

    /// Changes the active cell, clamping both coordinates to sheet bounds.
    pub fn set_active_cell(&mut self, position: CellPosition) {
        self.active_cell = CellPosition {
            row: position.row.min(MAX_ROWS - 1),
            column: position.column.min(MAX_COLUMNS - 1),
        };
    }

    /// Moves the active cell by signed row and column deltas.
    ///
    /// Movement saturates at all four sheet boundaries.
    pub fn move_active_cell(&mut self, row_delta: i32, column_delta: i32) {
        self.active_cell = CellPosition {
            row: move_axis(self.active_cell.row, row_delta, MAX_ROWS),
            column: move_axis(self.active_cell.column, column_delta, MAX_COLUMNS),
        };
    }

    /// Returns the default row height in logical pixels.
    #[must_use]
    pub const fn default_row_height(&self) -> f32 {
        self.default_row_height
    }

    /// Changes the default row height inherited by rows without an override.
    pub fn set_default_row_height(&mut self, height: f32) -> Result<(), SheetError> {
        validate_dimension_size(DimensionAxis::Row, height)?;
        self.default_row_height = height;
        self.row_heights
            .retain(|_, custom_height| *custom_height != height);
        Ok(())
    }

    /// Returns the default column width in logical pixels.
    #[must_use]
    pub const fn default_column_width(&self) -> f32 {
        self.default_column_width
    }

    /// Changes the default width inherited by columns without an override.
    pub fn set_default_column_width(&mut self, width: f32) -> Result<(), SheetError> {
        validate_dimension_size(DimensionAxis::Column, width)?;
        self.default_column_width = width;
        self.column_widths
            .retain(|_, custom_width| *custom_width != width);
        Ok(())
    }

    /// Returns a row's effective height in logical pixels.
    #[must_use]
    pub fn row_height(&self, row: u32) -> f32 {
        self.row_heights
            .get(&row)
            .copied()
            .unwrap_or(self.default_row_height)
    }

    /// Sets a sparse height override for one row.
    pub fn set_row_height(&mut self, row: u32, height: f32) -> Result<(), SheetError> {
        validate_dimension_index(DimensionAxis::Row, row, MAX_ROWS)?;
        validate_dimension_size(DimensionAxis::Row, height)?;

        if height == self.default_row_height {
            let _ = self.row_heights.remove(&row);
        } else {
            let _ = self.row_heights.insert(row, height);
        }
        Ok(())
    }

    /// Removes a row's custom height so it inherits the default.
    pub fn reset_row_height(&mut self, row: u32) -> Result<(), SheetError> {
        validate_dimension_index(DimensionAxis::Row, row, MAX_ROWS)?;
        let _ = self.row_heights.remove(&row);
        Ok(())
    }

    /// Returns a row's custom height, if one is stored.
    #[must_use]
    pub fn custom_row_height(&self, row: u32) -> Option<f32> {
        self.row_heights.get(&row).copied()
    }

    /// Returns a column's effective width in logical pixels.
    #[must_use]
    pub fn column_width(&self, column: u32) -> f32 {
        self.column_widths
            .get(&column)
            .copied()
            .unwrap_or(self.default_column_width)
    }

    /// Sets a sparse width override for one column.
    pub fn set_column_width(&mut self, column: u32, width: f32) -> Result<(), SheetError> {
        validate_dimension_index(DimensionAxis::Column, column, MAX_COLUMNS)?;
        validate_dimension_size(DimensionAxis::Column, width)?;

        if width == self.default_column_width {
            let _ = self.column_widths.remove(&column);
        } else {
            let _ = self.column_widths.insert(column, width);
        }
        Ok(())
    }

    /// Removes a column's custom width so it inherits the default.
    pub fn reset_column_width(&mut self, column: u32) -> Result<(), SheetError> {
        validate_dimension_index(DimensionAxis::Column, column, MAX_COLUMNS)?;
        let _ = self.column_widths.remove(&column);
        Ok(())
    }

    /// Returns a column's custom width, if one is stored.
    #[must_use]
    pub fn custom_column_width(&self, column: u32) -> Option<f32> {
        self.column_widths.get(&column).copied()
    }

    /// Returns the vertical logical offset at the start of `row`.
    ///
    /// Indices beyond [`MAX_ROWS`] are treated as the end boundary.
    #[must_use]
    pub fn row_offset(&self, row: u32) -> f64 {
        sparse_offset(
            row.min(MAX_ROWS),
            self.default_row_height,
            &self.row_heights,
        )
    }

    /// Returns the horizontal logical offset at the start of `column`.
    ///
    /// Indices beyond [`MAX_COLUMNS`] are treated as the end boundary.
    #[must_use]
    pub fn column_offset(&self, column: u32) -> f64 {
        sparse_offset(
            column.min(MAX_COLUMNS),
            self.default_column_width,
            &self.column_widths,
        )
    }

    const fn contains_position(position: CellPosition) -> bool {
        position.row < MAX_ROWS && position.column < MAX_COLUMNS
    }
}

impl Default for Sheet {
    fn default() -> Self {
        Self::new()
    }
}

impl SheetView for Sheet {
    fn cell(&self, position: CellPosition) -> Option<&Cell> {
        self.cell(position)
    }

    fn active_cell(&self) -> CellPosition {
        self.active_cell()
    }

    fn row_height(&self, row: u32) -> f32 {
        self.row_height(row)
    }

    fn column_width(&self, column: u32) -> f32 {
        self.column_width(column)
    }

    fn row_offset(&self, row: u32) -> f64 {
        self.row_offset(row)
    }

    fn column_offset(&self, column: u32) -> f64 {
        self.column_offset(column)
    }
}

fn move_axis(current: u32, delta: i32, exclusive_limit: u32) -> u32 {
    let moved = i64::from(current) + i64::from(delta);
    moved.clamp(0, i64::from(exclusive_limit - 1)) as u32
}

fn sparse_offset(boundary: u32, default_size: f32, overrides: &BTreeMap<u32, f32>) -> f64 {
    let base = f64::from(boundary) * f64::from(default_size);
    overrides
        .range(..boundary)
        .fold(base, |offset, (_, custom_size)| {
            offset + f64::from(*custom_size) - f64::from(default_size)
        })
}

#[cfg(test)]
mod tests {
    use super::{Sheet, SheetView};
    use crate::{
        Cell, CellPosition, CellValue, DEFAULT_COLUMN_WIDTH, DEFAULT_ROW_HEIGHT, MAX_COLUMNS,
        MAX_ROWS, SheetError,
    };

    #[test]
    fn cells_are_sparse_and_clearing_removes_storage() {
        let mut sheet = Sheet::new();
        let position = CellPosition::new(3, 2);

        assert_eq!(sheet.stored_cell_count(), 0);
        assert_eq!(sheet.cell(position), None);

        sheet.set_cell(position, Cell::new(CellValue::Text("value".to_owned())));
        assert_eq!(sheet.stored_cell_count(), 1);
        assert_eq!(
            sheet.cell(position),
            Some(&Cell::new(CellValue::Text("value".to_owned())))
        );

        sheet.clear_cell(position);
        assert_eq!(sheet.stored_cell_count(), 0);
        assert_eq!(sheet.cell(position), None);
    }

    #[test]
    fn cells_outside_finite_sheet_are_not_stored() {
        let mut sheet = Sheet::new();
        sheet.set_cell(
            CellPosition::new(MAX_ROWS, 0),
            Cell::new(CellValue::Number(1.0)),
        );
        sheet.set_cell(
            CellPosition::new(0, MAX_COLUMNS),
            Cell::new(CellValue::Number(2.0)),
        );

        assert_eq!(sheet.stored_cell_count(), 0);
    }

    #[test]
    fn editor_input_is_committed_as_number_or_text() {
        let mut sheet = Sheet::new();
        let integer = CellPosition::new(0, 0);
        let decimal = CellPosition::new(0, 1);
        let text = CellPosition::new(0, 2);

        sheet.commit_input(integer, "123");
        sheet.commit_input(decimal, "123.45");
        sheet.commit_input(text, "123abc");

        assert_eq!(
            sheet.cell(integer),
            Some(&Cell::new(CellValue::Number(123.0)))
        );
        assert_eq!(
            sheet.cell(decimal),
            Some(&Cell::new(CellValue::Number(123.45)))
        );
        assert_eq!(
            sheet.cell(text),
            Some(&Cell::new(CellValue::Text("123abc".to_owned())))
        );
    }

    #[test]
    fn empty_editor_input_clears_the_cell() {
        let mut sheet = Sheet::new();
        let position = CellPosition::new(0, 0);
        sheet.commit_input(position, "temporary");
        assert_eq!(sheet.stored_cell_count(), 1);

        sheet.commit_input(position, "");

        assert_eq!(sheet.cell(position), None);
        assert_eq!(sheet.stored_cell_count(), 0);
    }

    #[test]
    fn active_cell_movement_clamps_to_all_boundaries() {
        let mut sheet = Sheet::new();

        sheet.move_active_cell(-1, -1);
        assert_eq!(sheet.active_cell(), CellPosition::new(0, 0));

        sheet.set_active_cell(CellPosition::new(u32::MAX, u32::MAX));
        assert_eq!(
            sheet.active_cell(),
            CellPosition::new(MAX_ROWS - 1, MAX_COLUMNS - 1)
        );

        sheet.move_active_cell(1, 1);
        assert_eq!(
            sheet.active_cell(),
            CellPosition::new(MAX_ROWS - 1, MAX_COLUMNS - 1)
        );

        sheet.move_active_cell(-2, -3);
        assert_eq!(
            sheet.active_cell(),
            CellPosition::new(MAX_ROWS - 3, MAX_COLUMNS - 4)
        );
    }

    #[test]
    fn custom_dimensions_are_sparse_and_affect_offsets() {
        let mut sheet = Sheet::new();
        assert!(sheet.set_row_height(1, 40.0).is_ok());
        assert!(sheet.set_column_width(2, 150.0).is_ok());

        assert_eq!(sheet.row_height(0), DEFAULT_ROW_HEIGHT);
        assert_eq!(sheet.row_height(1), 40.0);
        assert_eq!(sheet.column_width(1), DEFAULT_COLUMN_WIDTH);
        assert_eq!(sheet.column_width(2), 150.0);
        assert_eq!(sheet.row_offset(1), f64::from(DEFAULT_ROW_HEIGHT));
        assert_eq!(sheet.row_offset(2), f64::from(DEFAULT_ROW_HEIGHT) + 40.0);
        assert_eq!(
            sheet.column_offset(3),
            f64::from(DEFAULT_COLUMN_WIDTH) * 2.0 + 150.0
        );

        assert!(sheet.set_row_height(1, DEFAULT_ROW_HEIGHT).is_ok());
        assert!(sheet.set_column_width(2, DEFAULT_COLUMN_WIDTH).is_ok());
        assert_eq!(sheet.custom_row_height(1), None);
        assert_eq!(sheet.custom_column_width(2), None);
    }

    #[test]
    fn total_extent_includes_sparse_overrides() {
        let mut sheet = Sheet::new();
        assert!(sheet.set_row_height(MAX_ROWS - 1, 48.0).is_ok());
        assert!(sheet.set_column_width(MAX_COLUMNS - 1, 125.0).is_ok());

        let expected_height = f64::from(MAX_ROWS - 1) * f64::from(DEFAULT_ROW_HEIGHT) + 48.0;
        let expected_width = f64::from(MAX_COLUMNS - 1) * f64::from(DEFAULT_COLUMN_WIDTH) + 125.0;
        assert_eq!(sheet.row_offset(MAX_ROWS), expected_height);
        assert_eq!(sheet.column_offset(MAX_COLUMNS), expected_width);
        assert_eq!(sheet.row_offset(u32::MAX), expected_height);
        assert_eq!(sheet.column_offset(u32::MAX), expected_width);
    }

    #[test]
    fn large_finite_default_dimensions_keep_finite_extents() {
        let sheet = Sheet::with_default_dimensions(f32::MAX, f32::MAX);
        assert!(sheet.is_ok());
        let sheet = sheet.unwrap_or_default();

        let expected_height = f64::from(MAX_ROWS) * f64::from(f32::MAX);
        let expected_width = f64::from(MAX_COLUMNS) * f64::from(f32::MAX);
        assert!(sheet.row_offset(MAX_ROWS).is_finite());
        assert!(sheet.column_offset(MAX_COLUMNS).is_finite());
        assert_eq!(sheet.row_offset(MAX_ROWS), expected_height);
        assert_eq!(sheet.column_offset(MAX_COLUMNS), expected_width);
    }

    #[test]
    fn last_row_custom_height_preserves_its_adjacent_boundary_distance() {
        let mut sheet = Sheet::new();
        let last_row = MAX_ROWS - 1;
        assert!(sheet.set_row_height(last_row, 25.0).is_ok());

        assert_eq!(
            sheet.row_offset(MAX_ROWS) - sheet.row_offset(last_row),
            25.0
        );
    }

    #[test]
    fn invalid_dimension_sizes_are_rejected() {
        let mut sheet = Sheet::new();

        for invalid in [0.0, -1.0, f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
            assert!(matches!(
                sheet.set_row_height(0, invalid),
                Err(SheetError::InvalidDimensionSize { .. })
            ));
            assert!(matches!(
                sheet.set_column_width(0, invalid),
                Err(SheetError::InvalidDimensionSize { .. })
            ));
        }

        assert_eq!(sheet.row_height(0), DEFAULT_ROW_HEIGHT);
        assert_eq!(sheet.column_width(0), DEFAULT_COLUMN_WIDTH);
    }

    #[test]
    fn dimension_indices_are_checked() {
        let mut sheet = Sheet::new();

        assert!(matches!(
            sheet.set_row_height(MAX_ROWS, 30.0),
            Err(SheetError::DimensionIndexOutOfBounds { .. })
        ));
        assert!(matches!(
            sheet.set_column_width(MAX_COLUMNS, 120.0),
            Err(SheetError::DimensionIndexOutOfBounds { .. })
        ));
    }

    #[test]
    fn sheet_view_is_object_safe() {
        fn read_active_cell(view: &dyn SheetView) -> CellPosition {
            view.active_cell()
        }

        assert_eq!(read_active_cell(&Sheet::new()), CellPosition::new(0, 0));
    }
}
