//! Pure spreadsheet viewport geometry.
//!
//! All coordinates in this module are logical device-independent pixels.  The
//! desktop application should convert physical pointer coordinates to logical
//! coordinates before calling the hit-testing functions.

use spreadsheet_core::{CellPosition, MAX_COLUMNS, MAX_ROWS, SheetView};

/// Width of the row-number header in logical pixels.
pub const ROW_HEADER_WIDTH: f32 = 56.0;

/// Height of the column-label header in logical pixels.
pub const COLUMN_HEADER_HEIGHT: f32 = 24.0;

/// Number of cells included beyond each edge of an otherwise visible range.
pub const OVERSCAN_CELLS: u32 = 1;

/// Distance on either side of a header separator that starts a resize drag.
pub const RESIZE_HIT_TOLERANCE: f32 = 4.0;

/// The default layout used by the convenience geometry functions.
pub const DEFAULT_GRID_LAYOUT: GridLayout = GridLayout {
    row_header_width: ROW_HEADER_WIDTH,
    column_header_height: COLUMN_HEADER_HEIGHT,
    overscan_rows: OVERSCAN_CELLS,
    overscan_columns: OVERSCAN_CELLS,
};

/// The scrollable viewport, expressed in logical device-independent pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    /// Horizontal distance from the left edge of the sheet content.
    pub scroll_x: f64,
    /// Vertical distance from the top edge of the sheet content.
    pub scroll_y: f64,
    /// Total window width, including row headers.
    pub width: f32,
    /// Total window height, including column headers.
    pub height: f32,
    /// Number of physical pixels in one logical pixel.
    pub scale_factor: f64,
}

/// Sizes and overscan used when laying out the grid.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridLayout {
    /// Width reserved for row headers.
    pub row_header_width: f32,
    /// Height reserved for column headers.
    pub column_header_height: f32,
    /// Number of rows generated above and below the visible rows.
    pub overscan_rows: u32,
    /// Number of columns generated to the left and right of visible columns.
    pub overscan_columns: u32,
}

impl GridLayout {
    /// Creates a layout with the supplied header sizes and symmetric overscan.
    #[must_use]
    pub const fn new(
        row_header_width: f32,
        column_header_height: f32,
        overscan_cells: u32,
    ) -> Self {
        Self {
            row_header_width,
            column_header_height,
            overscan_rows: overscan_cells,
            overscan_columns: overscan_cells,
        }
    }

    fn usable_row_header_width(self) -> f32 {
        finite_non_negative(self.row_header_width)
    }

    fn usable_column_header_height(self) -> f32 {
        finite_non_negative(self.column_header_height)
    }
}

impl Default for GridLayout {
    fn default() -> Self {
        DEFAULT_GRID_LAYOUT
    }
}

/// An axis-aligned rectangle in logical viewport coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    /// Horizontal position of the rectangle's left edge.
    pub x: f32,
    /// Vertical position of the rectangle's top edge.
    pub y: f32,
    /// Rectangle width.
    pub width: f32,
    /// Rectangle height.
    pub height: f32,
}

impl Rect {
    /// Returns the horizontal position of the right edge.
    #[must_use]
    pub fn right(self) -> f32 {
        self.x + self.width
    }

    /// Returns the vertical position of the bottom edge.
    #[must_use]
    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    /// Returns whether a point is inside this rectangle.
    ///
    /// Left and top edges are inclusive; right and bottom edges are exclusive.
    #[must_use]
    pub fn contains(self, x: f32, y: f32) -> bool {
        self.width > 0.0
            && self.height > 0.0
            && x >= self.x
            && x < self.right()
            && y >= self.y
            && y < self.bottom()
    }

    /// Returns the non-empty intersection of two rectangles.
    #[must_use]
    pub fn intersection(self, other: Self) -> Option<Self> {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());

        (right > left && bottom > top).then_some(Self {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        })
    }
}

/// A half-open range of zero-based row or column indices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AxisRange {
    /// First included index.
    pub start: u32,
    /// First index after the range.
    pub end: u32,
}

impl AxisRange {
    /// An empty range at the beginning of an axis.
    pub const EMPTY: Self = Self { start: 0, end: 0 };

    /// Returns the number of indices in the range.
    #[must_use]
    pub const fn len(self) -> u32 {
        self.end.saturating_sub(self.start)
    }

    /// Returns whether the range contains no indices.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }

    /// Returns an iterator-compatible standard range.
    #[must_use]
    pub const fn as_range(&self) -> core::ops::Range<u32> {
        self.start..self.end
    }
}

/// The rows and columns needed to render a viewport.
///
/// Both axis ranges are half-open and already include the configured overscan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisibleRange {
    /// Visible and overscanned rows.
    pub rows: AxisRange,
    /// Visible and overscanned columns.
    pub columns: AxisRange,
}

/// A logical two-dimensional scroll offset.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ScrollOffset {
    /// Horizontal scroll offset.
    pub x: f64,
    /// Vertical scroll offset.
    pub y: f64,
}

/// A row or column whose trailing header separator can be dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeHandle {
    /// Resize the height of the zero-based row.
    Row(u32),
    /// Resize the width of the zero-based column.
    Column(u32),
}

#[derive(Clone, Copy)]
enum Axis {
    Row,
    Column,
}

impl Axis {
    const fn count(self) -> u32 {
        match self {
            Self::Row => MAX_ROWS,
            Self::Column => MAX_COLUMNS,
        }
    }

    fn offset(self, sheet: &dyn SheetView, boundary: u32) -> f64 {
        match self {
            Self::Row => sheet.row_offset(boundary),
            Self::Column => sheet.column_offset(boundary),
        }
    }
}

/// Returns the rectangle in which cells can be drawn.
#[must_use]
pub fn grid_body_rect(viewport: &Viewport) -> Rect {
    grid_body_rect_with_layout(viewport, DEFAULT_GRID_LAYOUT)
}

/// Returns the cell drawing rectangle for a particular grid layout.
#[must_use]
pub fn grid_body_rect_with_layout(viewport: &Viewport, layout: GridLayout) -> Rect {
    let row_header_width = layout.usable_row_header_width();
    let column_header_height = layout.usable_column_header_height();

    Rect {
        x: row_header_width,
        y: column_header_height,
        width: finite_non_negative(viewport.width - row_header_width),
        height: finite_non_negative(viewport.height - column_header_height),
    }
}

/// Returns the rectangle occupied by the top-left header corner.
#[must_use]
pub fn corner_header_rect() -> Rect {
    corner_header_rect_with_layout(DEFAULT_GRID_LAYOUT)
}

/// Returns the top-left header corner for a particular grid layout.
#[must_use]
pub fn corner_header_rect_with_layout(layout: GridLayout) -> Rect {
    Rect {
        x: 0.0,
        y: 0.0,
        width: layout.usable_row_header_width(),
        height: layout.usable_column_header_height(),
    }
}

/// Calculates the visible row and column ranges using the default grid layout.
///
/// The lookup is logarithmic in the row and column limits.  It relies on the
/// sheet view's cumulative offsets, so sparse custom dimensions are handled
/// without scanning from the beginning of the sheet.
#[must_use]
pub fn visible_range(sheet: &dyn SheetView, viewport: &Viewport) -> VisibleRange {
    visible_range_with_layout(sheet, viewport, DEFAULT_GRID_LAYOUT)
}

/// Calculates the visible row and column ranges for a particular grid layout.
#[must_use]
pub fn visible_range_with_layout(
    sheet: &dyn SheetView,
    viewport: &Viewport,
    layout: GridLayout,
) -> VisibleRange {
    VisibleRange {
        rows: visible_row_range_with_layout(sheet, viewport, layout),
        columns: visible_column_range_with_layout(sheet, viewport, layout),
    }
}

/// Calculates the visible row range using the default grid layout.
#[must_use]
pub fn visible_row_range(sheet: &dyn SheetView, viewport: &Viewport) -> AxisRange {
    visible_row_range_with_layout(sheet, viewport, DEFAULT_GRID_LAYOUT)
}

/// Calculates the visible row range for a particular grid layout.
#[must_use]
pub fn visible_row_range_with_layout(
    sheet: &dyn SheetView,
    viewport: &Viewport,
    layout: GridLayout,
) -> AxisRange {
    let body = grid_body_rect_with_layout(viewport, layout);
    visible_axis_range(
        sheet,
        Axis::Row,
        usable_scroll(viewport.scroll_y),
        body.height,
        layout.overscan_rows,
    )
}

/// Calculates the visible column range using the default grid layout.
#[must_use]
pub fn visible_column_range(sheet: &dyn SheetView, viewport: &Viewport) -> AxisRange {
    visible_column_range_with_layout(sheet, viewport, DEFAULT_GRID_LAYOUT)
}

/// Calculates the visible column range for a particular grid layout.
#[must_use]
pub fn visible_column_range_with_layout(
    sheet: &dyn SheetView,
    viewport: &Viewport,
    layout: GridLayout,
) -> AxisRange {
    let body = grid_body_rect_with_layout(viewport, layout);
    visible_axis_range(
        sheet,
        Axis::Column,
        usable_scroll(viewport.scroll_x),
        body.width,
        layout.overscan_columns,
    )
}

/// Converts a cell position to its rectangle using the default grid layout.
///
/// The rectangle may lie partially or completely outside the viewport.  `None`
/// is returned only when the cell position is outside the finite sheet limits.
#[must_use]
pub fn cell_to_screen_rect(
    sheet: &dyn SheetView,
    position: CellPosition,
    viewport: &Viewport,
) -> Option<Rect> {
    cell_to_screen_rect_with_layout(sheet, position, viewport, DEFAULT_GRID_LAYOUT)
}

/// Converts a cell position to its rectangle for a particular grid layout.
#[must_use]
pub fn cell_to_screen_rect_with_layout(
    sheet: &dyn SheetView,
    position: CellPosition,
    viewport: &Viewport,
    layout: GridLayout,
) -> Option<Rect> {
    if position.row >= MAX_ROWS || position.column >= MAX_COLUMNS {
        return None;
    }

    Some(Rect {
        x: layout.usable_row_header_width()
            + (sheet.column_offset(position.column) - usable_scroll(viewport.scroll_x)) as f32,
        y: layout.usable_column_header_height()
            + (sheet.row_offset(position.row) - usable_scroll(viewport.scroll_y)) as f32,
        width: finite_non_negative(sheet.column_width(position.column)),
        height: finite_non_negative(sheet.row_height(position.row)),
    })
}

/// Returns the rectangle for a row header using the default grid layout.
#[must_use]
pub fn row_header_rect(sheet: &dyn SheetView, row: u32, viewport: &Viewport) -> Option<Rect> {
    row_header_rect_with_layout(sheet, row, viewport, DEFAULT_GRID_LAYOUT)
}

/// Returns the rectangle for a row header using a particular grid layout.
#[must_use]
pub fn row_header_rect_with_layout(
    sheet: &dyn SheetView,
    row: u32,
    viewport: &Viewport,
    layout: GridLayout,
) -> Option<Rect> {
    if row >= MAX_ROWS {
        return None;
    }

    Some(Rect {
        x: 0.0,
        y: layout.usable_column_header_height()
            + (sheet.row_offset(row) - usable_scroll(viewport.scroll_y)) as f32,
        width: layout.usable_row_header_width(),
        height: finite_non_negative(sheet.row_height(row)),
    })
}

/// Returns the rectangle for a column header using the default grid layout.
#[must_use]
pub fn column_header_rect(sheet: &dyn SheetView, column: u32, viewport: &Viewport) -> Option<Rect> {
    column_header_rect_with_layout(sheet, column, viewport, DEFAULT_GRID_LAYOUT)
}

/// Returns the rectangle for a column header using a particular grid layout.
#[must_use]
pub fn column_header_rect_with_layout(
    sheet: &dyn SheetView,
    column: u32,
    viewport: &Viewport,
    layout: GridLayout,
) -> Option<Rect> {
    if column >= MAX_COLUMNS {
        return None;
    }

    Some(Rect {
        x: layout.usable_row_header_width()
            + (sheet.column_offset(column) - usable_scroll(viewport.scroll_x)) as f32,
        y: 0.0,
        width: finite_non_negative(sheet.column_width(column)),
        height: layout.usable_column_header_height(),
    })
}

/// Converts a logical mouse position to a cell using the default grid layout.
///
/// Points in either header or outside the viewport return `None`.
#[must_use]
pub fn hit_test_cell(
    sheet: &dyn SheetView,
    mouse_x: f32,
    mouse_y: f32,
    viewport: &Viewport,
) -> Option<CellPosition> {
    hit_test_cell_with_layout(sheet, mouse_x, mouse_y, viewport, DEFAULT_GRID_LAYOUT)
}

/// Converts a logical mouse position to a cell for a particular grid layout.
#[must_use]
pub fn hit_test_cell_with_layout(
    sheet: &dyn SheetView,
    mouse_x: f32,
    mouse_y: f32,
    viewport: &Viewport,
    layout: GridLayout,
) -> Option<CellPosition> {
    let body = grid_body_rect_with_layout(viewport, layout);
    if !body.contains(mouse_x, mouse_y) {
        return None;
    }

    let sheet_x = usable_scroll(viewport.scroll_x) + f64::from(mouse_x) - f64::from(body.x);
    let sheet_y = usable_scroll(viewport.scroll_y) + f64::from(mouse_y) - f64::from(body.y);

    Some(CellPosition {
        row: cell_at_offset(sheet, Axis::Row, sheet_y)?,
        column: cell_at_offset(sheet, Axis::Column, sheet_x)?,
    })
}

/// Finds a resize handle near a visible row or column separator.
///
/// Separators are interactive in both the headers and the main cell grid. The
/// returned index identifies the row above a horizontal separator or the
/// column to the left of a vertical separator.
#[must_use]
pub fn hit_test_resize_handle(
    sheet: &dyn SheetView,
    mouse_x: f32,
    mouse_y: f32,
    viewport: &Viewport,
) -> Option<ResizeHandle> {
    hit_test_resize_handle_with_layout(
        sheet,
        mouse_x,
        mouse_y,
        viewport,
        DEFAULT_GRID_LAYOUT,
        RESIZE_HIT_TOLERANCE,
    )
}

/// Finds a resize handle using a particular grid layout and hit tolerance.
#[must_use]
pub fn hit_test_resize_handle_with_layout(
    sheet: &dyn SheetView,
    mouse_x: f32,
    mouse_y: f32,
    viewport: &Viewport,
    layout: GridLayout,
    tolerance: f32,
) -> Option<ResizeHandle> {
    let body = grid_body_rect_with_layout(viewport, layout);
    let tolerance = finite_non_negative(tolerance);

    let column_header = Rect {
        x: body.x,
        y: 0.0,
        width: body.width,
        height: body.y,
    };
    if column_header.contains(mouse_x, mouse_y) {
        let sheet_x = usable_scroll(viewport.scroll_x) + f64::from(mouse_x) - f64::from(body.x);
        return resize_boundary_at_offset(sheet, Axis::Column, sheet_x, tolerance)
            .map(|hit| ResizeHandle::Column(hit.resized_index));
    }

    let row_header = Rect {
        x: 0.0,
        y: body.y,
        width: body.x,
        height: body.height,
    };
    if row_header.contains(mouse_x, mouse_y) {
        let sheet_y = usable_scroll(viewport.scroll_y) + f64::from(mouse_y) - f64::from(body.y);
        return resize_boundary_at_offset(sheet, Axis::Row, sheet_y, tolerance)
            .map(|hit| ResizeHandle::Row(hit.resized_index));
    }

    if body.contains(mouse_x, mouse_y) {
        let sheet_x = usable_scroll(viewport.scroll_x) + f64::from(mouse_x) - f64::from(body.x);
        let sheet_y = usable_scroll(viewport.scroll_y) + f64::from(mouse_y) - f64::from(body.y);
        let column = resize_boundary_at_offset(sheet, Axis::Column, sheet_x, tolerance);
        let row = resize_boundary_at_offset(sheet, Axis::Row, sheet_y, tolerance);

        return match (column, row) {
            (Some(column), Some(row)) if row.distance < column.distance => {
                Some(ResizeHandle::Row(row.resized_index))
            }
            (Some(column), _) => Some(ResizeHandle::Column(column.resized_index)),
            (None, Some(row)) => Some(ResizeHandle::Row(row.resized_index)),
            (None, None) => None,
        };
    }

    None
}

/// Returns the largest useful scroll offsets for the default grid layout.
#[must_use]
pub fn max_scroll_offsets(sheet: &dyn SheetView, viewport: &Viewport) -> ScrollOffset {
    max_scroll_offsets_with_layout(sheet, viewport, DEFAULT_GRID_LAYOUT)
}

/// Returns the largest useful scroll offsets for a particular grid layout.
#[must_use]
pub fn max_scroll_offsets_with_layout(
    sheet: &dyn SheetView,
    viewport: &Viewport,
    layout: GridLayout,
) -> ScrollOffset {
    let body = grid_body_rect_with_layout(viewport, layout);
    let sheet_width = finite_non_negative_f64(sheet.column_offset(MAX_COLUMNS));
    let sheet_height = finite_non_negative_f64(sheet.row_offset(MAX_ROWS));

    ScrollOffset {
        x: (sheet_width - f64::from(body.width)).max(0.0),
        y: (sheet_height - f64::from(body.height)).max(0.0),
    }
}

/// Returns the viewport's scroll values clamped to the default grid layout.
#[must_use]
pub fn clamped_scroll_offsets(sheet: &dyn SheetView, viewport: &Viewport) -> ScrollOffset {
    clamped_scroll_offsets_with_layout(sheet, viewport, DEFAULT_GRID_LAYOUT)
}

/// Returns the viewport's scroll values clamped for a particular grid layout.
#[must_use]
pub fn clamped_scroll_offsets_with_layout(
    sheet: &dyn SheetView,
    viewport: &Viewport,
    layout: GridLayout,
) -> ScrollOffset {
    let maximum = max_scroll_offsets_with_layout(sheet, viewport, layout);
    ScrollOffset {
        x: clamp_scroll_component(viewport.scroll_x, maximum.x),
        y: clamp_scroll_component(viewport.scroll_y, maximum.y),
    }
}

/// Clamps the viewport's scroll values and returns the resulting offsets.
pub fn clamp_viewport_scroll(sheet: &dyn SheetView, viewport: &mut Viewport) -> ScrollOffset {
    clamp_viewport_scroll_with_layout(sheet, viewport, DEFAULT_GRID_LAYOUT)
}

/// Clamps the viewport's scroll values for a particular grid layout.
pub fn clamp_viewport_scroll_with_layout(
    sheet: &dyn SheetView,
    viewport: &mut Viewport,
    layout: GridLayout,
) -> ScrollOffset {
    let clamped = clamped_scroll_offsets_with_layout(sheet, viewport, layout);
    viewport.scroll_x = clamped.x;
    viewport.scroll_y = clamped.y;
    clamped
}

/// Converts a zero-based column index to a spreadsheet column label.
///
/// For example, columns `0`, `25`, and `26` become `A`, `Z`, and `AA`.
#[must_use]
pub fn column_label(column: u32) -> String {
    let mut value = u64::from(column) + 1;
    let mut reversed = Vec::with_capacity(7);

    while value > 0 {
        value -= 1;
        reversed.push(b'A' + (value % 26) as u8);
        value /= 26;
    }

    reversed.reverse();
    reversed.into_iter().map(char::from).collect()
}

fn visible_axis_range(
    sheet: &dyn SheetView,
    axis: Axis,
    scroll: f64,
    viewport_extent: f32,
    overscan: u32,
) -> AxisRange {
    if viewport_extent <= 0.0 {
        return AxisRange::EMPTY;
    }

    let count = axis.count();
    let start = first_cell_intersecting_offset(sheet, axis, scroll);
    if start >= count {
        return AxisRange {
            start: count,
            end: count,
        };
    }

    let end_offset = scroll + f64::from(viewport_extent);
    let mut end = first_boundary_at_or_after(sheet, axis, end_offset);

    // At very large offsets, adding an extremely small viewport extent can
    // round back to the same value.  A non-empty viewport still intersects the
    // starting cell.
    if end <= start {
        end = start.saturating_add(1).min(count);
    }

    AxisRange {
        start: start.saturating_sub(overscan),
        end: end.saturating_add(overscan).min(count),
    }
}

fn first_cell_intersecting_offset(sheet: &dyn SheetView, axis: Axis, offset: f64) -> u32 {
    let mut low = 0;
    let mut high = axis.count();

    // Find the first cell whose trailing boundary is strictly after `offset`.
    // Strictness makes a point exactly on a grid line belong to the cell after
    // that line, which also matches Rect's half-open containment rule.
    while low < high {
        let middle = low + (high - low) / 2;
        if axis.offset(sheet, middle + 1) <= offset {
            low = middle + 1;
        } else {
            high = middle;
        }
    }

    low
}

fn first_boundary_at_or_after(sheet: &dyn SheetView, axis: Axis, offset: f64) -> u32 {
    let mut low = 0;
    let mut high = axis.count();

    while low < high {
        let middle = low + (high - low) / 2;
        if axis.offset(sheet, middle) < offset {
            low = middle + 1;
        } else {
            high = middle;
        }
    }

    low
}

fn cell_at_offset(sheet: &dyn SheetView, axis: Axis, offset: f64) -> Option<u32> {
    if !offset.is_finite() || offset < 0.0 {
        return None;
    }

    let index = first_cell_intersecting_offset(sheet, axis, offset);
    (index < axis.count()).then_some(index)
}

#[derive(Debug, Clone, Copy)]
struct ResizeBoundaryHit {
    resized_index: u32,
    distance: f64,
}

fn resize_boundary_at_offset(
    sheet: &dyn SheetView,
    axis: Axis,
    offset: f64,
    tolerance: f32,
) -> Option<ResizeBoundaryHit> {
    if !offset.is_finite() || offset < 0.0 {
        return None;
    }

    // Search only the resizable trailing boundaries 1..=count. This also
    // keeps the final separator hittable from the blank side when an entire
    // unusually small sheet fits inside the viewport.
    let count = axis.count();
    let mut low = 1;
    let mut high = count + 1;
    while low < high {
        let middle = low + (high - low) / 2;
        if middle <= count && axis.offset(sheet, middle) < offset {
            low = middle + 1;
        } else {
            high = middle;
        }
    }

    let tolerance = f64::from(tolerance);
    let mut nearest = (low <= count).then(|| (low, (axis.offset(sheet, low) - offset).abs()));
    if low > 1 {
        let boundary = (low - 1).min(count);
        let distance = (offset - axis.offset(sheet, boundary)).abs();
        if nearest.is_none_or(|(_, nearest_distance)| distance < nearest_distance) {
            nearest = Some((boundary, distance));
        }
    }

    nearest
        .filter(|(_, distance)| *distance <= tolerance)
        .map(|(boundary, distance)| ResizeBoundaryHit {
            resized_index: boundary - 1,
            distance,
        })
}

fn finite_non_negative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

fn finite_non_negative_f64(value: f64) -> f64 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

fn usable_scroll(value: f64) -> f64 {
    if value.is_nan() || value <= 0.0 {
        0.0
    } else {
        value
    }
}

fn clamp_scroll_component(value: f64, maximum: f64) -> f64 {
    if value.is_nan() || value <= 0.0 {
        0.0
    } else if !value.is_finite() || value >= maximum {
        maximum
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use spreadsheet_core::{Cell, DEFAULT_COLUMN_WIDTH, Sheet};

    use super::*;

    struct MockSheet {
        active: CellPosition,
        default_row_height: f32,
        default_column_width: f32,
        row_heights: BTreeMap<u32, f32>,
        column_widths: BTreeMap<u32, f32>,
    }

    impl MockSheet {
        fn uniform() -> Self {
            Self {
                active: CellPosition { row: 0, column: 0 },
                default_row_height: 20.0,
                default_column_width: 100.0,
                row_heights: BTreeMap::new(),
                column_widths: BTreeMap::new(),
            }
        }

        fn axis_offset(boundary: u32, default_size: f32, overrides: &BTreeMap<u32, f32>) -> f64 {
            let base = f64::from(boundary) * f64::from(default_size);
            overrides
                .range(..boundary)
                .fold(base, |offset, (_, custom_size)| {
                    offset + f64::from(*custom_size) - f64::from(default_size)
                })
        }
    }

    impl SheetView for MockSheet {
        fn cell(&self, _position: CellPosition) -> Option<&Cell> {
            None
        }

        fn active_cell(&self) -> CellPosition {
            self.active
        }

        fn row_height(&self, row: u32) -> f32 {
            self.row_heights
                .get(&row)
                .copied()
                .unwrap_or(self.default_row_height)
        }

        fn column_width(&self, column: u32) -> f32 {
            self.column_widths
                .get(&column)
                .copied()
                .unwrap_or(self.default_column_width)
        }

        fn row_offset(&self, row: u32) -> f64 {
            Self::axis_offset(row, self.default_row_height, &self.row_heights)
        }

        fn column_offset(&self, column: u32) -> f64 {
            Self::axis_offset(column, self.default_column_width, &self.column_widths)
        }
    }

    fn viewport(scroll_x: f64, scroll_y: f64) -> Viewport {
        Viewport {
            scroll_x,
            scroll_y,
            width: ROW_HEADER_WIDTH + 300.0,
            height: COLUMN_HEADER_HEIGHT + 60.0,
            scale_factor: 1.0,
        }
    }

    fn no_overscan_layout() -> GridLayout {
        GridLayout {
            overscan_rows: 0,
            overscan_columns: 0,
            ..DEFAULT_GRID_LAYOUT
        }
    }

    #[test]
    fn column_labels_follow_spreadsheet_notation() {
        assert_eq!(column_label(0), "A");
        assert_eq!(column_label(25), "Z");
        assert_eq!(column_label(26), "AA");
        assert_eq!(column_label(27), "AB");
        assert_eq!(column_label(701), "ZZ");
        assert_eq!(column_label(702), "AAA");
    }

    #[test]
    fn column_labels_support_the_last_sheet_column() {
        assert_eq!(column_label(MAX_COLUMNS - 1), "XFD");
    }

    #[test]
    fn visible_range_without_scrolling_matches_body_extent() {
        let sheet = MockSheet::uniform();
        let range = visible_range_with_layout(&sheet, &viewport(0.0, 0.0), no_overscan_layout());

        assert_eq!(range.rows, AxisRange { start: 0, end: 3 });
        assert_eq!(range.columns, AxisRange { start: 0, end: 3 });
    }

    #[test]
    fn visible_range_uses_half_open_grid_boundaries() {
        let sheet = MockSheet::uniform();
        let range = visible_range_with_layout(&sheet, &viewport(100.0, 20.0), no_overscan_layout());

        assert_eq!(range.rows, AxisRange { start: 1, end: 4 });
        assert_eq!(range.columns, AxisRange { start: 1, end: 4 });
    }

    #[test]
    fn visible_range_includes_partially_visible_cells() {
        let sheet = MockSheet::uniform();
        let range = visible_range_with_layout(&sheet, &viewport(50.0, 10.0), no_overscan_layout());

        assert_eq!(range.rows, AxisRange { start: 0, end: 4 });
        assert_eq!(range.columns, AxisRange { start: 0, end: 4 });
    }

    #[test]
    fn visible_range_accounts_for_variable_dimensions() {
        let mut sheet = MockSheet::uniform();
        sheet.row_heights.insert(1, 40.0);
        sheet.column_widths.insert(0, 50.0);
        sheet.column_widths.insert(1, 150.0);
        let mut view = viewport(60.0, 25.0);
        view.width = ROW_HEADER_WIDTH + 100.0;
        view.height = COLUMN_HEADER_HEIGHT + 40.0;

        let range = visible_range_with_layout(&sheet, &view, no_overscan_layout());

        assert_eq!(range.rows, AxisRange { start: 1, end: 3 });
        assert_eq!(range.columns, AxisRange { start: 1, end: 2 });
    }

    #[test]
    fn visible_range_can_jump_near_finite_sheet_limits() {
        let sheet = MockSheet::uniform();
        let first_row = MAX_ROWS - 10;
        let first_column = MAX_COLUMNS - 5;
        let view = viewport(
            f64::from(first_column) * f64::from(sheet.default_column_width),
            f64::from(first_row) * f64::from(sheet.default_row_height),
        );

        let range = visible_range_with_layout(&sheet, &view, no_overscan_layout());

        assert_eq!(
            range.rows,
            AxisRange {
                start: first_row,
                end: first_row + 3,
            }
        );
        assert_eq!(
            range.columns,
            AxisRange {
                start: first_column,
                end: first_column + 3,
            }
        );
    }

    #[test]
    fn default_visible_range_adds_bounded_overscan() {
        let sheet = MockSheet::uniform();
        let at_origin = visible_range(&sheet, &viewport(0.0, 0.0));
        let scrolled = visible_range(&sheet, &viewport(100.0, 20.0));

        assert_eq!(at_origin.rows, AxisRange { start: 0, end: 4 });
        assert_eq!(at_origin.columns, AxisRange { start: 0, end: 4 });
        assert_eq!(scrolled.rows, AxisRange { start: 0, end: 5 });
        assert_eq!(scrolled.columns, AxisRange { start: 0, end: 5 });
    }

    #[test]
    fn zero_sized_grid_body_has_empty_visible_axes() {
        let sheet = MockSheet::uniform();
        let view = Viewport {
            scroll_x: 0.0,
            scroll_y: 0.0,
            width: ROW_HEADER_WIDTH,
            height: COLUMN_HEADER_HEIGHT,
            scale_factor: 2.0,
        };

        let range = visible_range(&sheet, &view);

        assert!(range.rows.is_empty());
        assert!(range.columns.is_empty());
    }

    #[test]
    fn cell_rectangle_accounts_for_headers_and_scroll() {
        let sheet = MockSheet::uniform();
        let rect = cell_to_screen_rect(
            &sheet,
            CellPosition { row: 2, column: 3 },
            &viewport(50.0, 10.0),
        );

        assert_eq!(
            rect,
            Some(Rect {
                x: ROW_HEADER_WIDTH + 250.0,
                y: COLUMN_HEADER_HEIGHT + 30.0,
                width: 100.0,
                height: 20.0,
            })
        );
    }

    #[test]
    fn cell_rectangle_rejects_positions_beyond_sheet_limits() {
        let sheet = MockSheet::uniform();

        assert_eq!(
            cell_to_screen_rect(
                &sheet,
                CellPosition {
                    row: MAX_ROWS,
                    column: 0,
                },
                &viewport(0.0, 0.0),
            ),
            None
        );
        assert_eq!(
            cell_to_screen_rect(
                &sheet,
                CellPosition {
                    row: 0,
                    column: MAX_COLUMNS,
                },
                &viewport(0.0, 0.0),
            ),
            None
        );
    }

    #[test]
    fn last_row_custom_height_matches_boundary_rectangle_and_hit_testing() {
        let mut sheet = Sheet::new();
        let last_row = MAX_ROWS - 1;
        assert!(sheet.set_row_height(last_row, 25.0).is_ok());
        let row_start = sheet.row_offset(last_row);
        let row_end = sheet.row_offset(MAX_ROWS);
        let view = Viewport {
            scroll_x: 0.0,
            scroll_y: row_start,
            width: ROW_HEADER_WIDTH + 100.0,
            height: COLUMN_HEADER_HEIGHT + 30.0,
            scale_factor: 1.0,
        };

        assert_eq!(row_end - row_start, 25.0);
        assert_eq!(
            cell_to_screen_rect(&sheet, CellPosition::new(last_row, 0), &view),
            Some(Rect {
                x: ROW_HEADER_WIDTH,
                y: COLUMN_HEADER_HEIGHT,
                width: DEFAULT_COLUMN_WIDTH,
                height: 25.0,
            })
        );
        assert_eq!(
            hit_test_cell(
                &sheet,
                ROW_HEADER_WIDTH + 1.0,
                COLUMN_HEADER_HEIGHT + 24.5,
                &view,
            ),
            Some(CellPosition::new(last_row, 0))
        );
        assert_eq!(
            hit_test_cell(
                &sheet,
                ROW_HEADER_WIDTH + 1.0,
                COLUMN_HEADER_HEIGHT + 25.0,
                &view,
            ),
            None
        );
    }

    #[test]
    fn hit_test_without_scrolling_selects_expected_cell() {
        let sheet = MockSheet::uniform();
        let view = viewport(0.0, 0.0);

        assert_eq!(
            hit_test_cell(
                &sheet,
                ROW_HEADER_WIDTH + 250.0,
                COLUMN_HEADER_HEIGHT + 45.0,
                &view,
            ),
            Some(CellPosition { row: 2, column: 2 })
        );
    }

    #[test]
    fn hit_test_accounts_for_horizontal_scrolling() {
        let sheet = MockSheet::uniform();
        let view = viewport(110.0, 0.0);

        assert_eq!(
            hit_test_cell(
                &sheet,
                ROW_HEADER_WIDTH + 5.0,
                COLUMN_HEADER_HEIGHT + 5.0,
                &view,
            ),
            Some(CellPosition { row: 0, column: 1 })
        );
    }

    #[test]
    fn hit_test_accounts_for_vertical_scrolling() {
        let sheet = MockSheet::uniform();
        let view = viewport(0.0, 45.0);

        assert_eq!(
            hit_test_cell(
                &sheet,
                ROW_HEADER_WIDTH + 5.0,
                COLUMN_HEADER_HEIGHT + 1.0,
                &view,
            ),
            Some(CellPosition { row: 2, column: 0 })
        );
    }

    #[test]
    fn hit_test_rejects_headers_and_window_edges() {
        let sheet = MockSheet::uniform();
        let view = viewport(0.0, 0.0);

        assert_eq!(
            hit_test_cell(
                &sheet,
                ROW_HEADER_WIDTH - 1.0,
                COLUMN_HEADER_HEIGHT + 1.0,
                &view,
            ),
            None
        );
        assert_eq!(
            hit_test_cell(
                &sheet,
                ROW_HEADER_WIDTH + 1.0,
                COLUMN_HEADER_HEIGHT - 1.0,
                &view,
            ),
            None
        );
        assert_eq!(
            hit_test_cell(&sheet, view.width, COLUMN_HEADER_HEIGHT + 1.0, &view),
            None
        );
        assert_eq!(
            hit_test_cell(&sheet, ROW_HEADER_WIDTH + 1.0, view.height, &view),
            None
        );
    }

    #[test]
    fn hit_test_honors_custom_header_offsets() {
        let sheet = MockSheet::uniform();
        let layout = GridLayout::new(80.0, 30.0, 0);
        let mut view = viewport(0.0, 0.0);
        view.width = 380.0;
        view.height = 90.0;

        assert_eq!(
            hit_test_cell_with_layout(&sheet, 80.0, 30.0, &view, layout),
            Some(CellPosition { row: 0, column: 0 })
        );
        assert_eq!(
            hit_test_cell_with_layout(&sheet, 79.999, 30.0, &view, layout),
            None
        );
        assert_eq!(
            hit_test_cell_with_layout(&sheet, 80.0, 29.999, &view, layout),
            None
        );
    }

    #[test]
    fn exact_cell_boundary_hits_the_following_cell() {
        let sheet = MockSheet::uniform();
        let view = viewport(0.0, 0.0);

        assert_eq!(
            hit_test_cell(
                &sheet,
                ROW_HEADER_WIDTH + 100.0,
                COLUMN_HEADER_HEIGHT + 20.0,
                &view,
            ),
            Some(CellPosition { row: 1, column: 1 })
        );
    }

    #[test]
    fn resize_hit_testing_finds_column_and_row_separators() {
        let sheet = MockSheet::uniform();
        let view = viewport(0.0, 0.0);

        assert_eq!(
            hit_test_resize_handle(
                &sheet,
                ROW_HEADER_WIDTH + 98.0,
                COLUMN_HEADER_HEIGHT / 2.0,
                &view,
            ),
            Some(ResizeHandle::Column(0))
        );
        assert_eq!(
            hit_test_resize_handle(
                &sheet,
                ROW_HEADER_WIDTH / 2.0,
                COLUMN_HEADER_HEIGHT + 22.0,
                &view,
            ),
            Some(ResizeHandle::Row(0))
        );
    }

    #[test]
    fn resize_hit_testing_accounts_for_scroll_and_custom_dimensions() {
        let mut sheet = MockSheet::uniform();
        sheet.column_widths.insert(1, 150.0);
        sheet.row_heights.insert(2, 35.0);
        let view = viewport(110.0, 45.0);

        // Column 1 ends at sheet offset 250, which is x=196 in this viewport.
        assert_eq!(
            hit_test_resize_handle(&sheet, 196.0, 10.0, &view),
            Some(ResizeHandle::Column(1))
        );
        // Row 2 ends at sheet offset 75, which is y=54 in this viewport.
        assert_eq!(
            hit_test_resize_handle(&sheet, 20.0, 54.0, &view),
            Some(ResizeHandle::Row(2))
        );
    }

    #[test]
    fn resize_hit_testing_works_on_cell_borders_and_rejects_interiors() {
        let sheet = MockSheet::uniform();
        let view = viewport(0.0, 0.0);

        assert_eq!(hit_test_resize_handle(&sheet, 20.0, 10.0, &view), None);
        assert_eq!(
            hit_test_resize_handle(
                &sheet,
                ROW_HEADER_WIDTH + 98.0,
                COLUMN_HEADER_HEIGHT + 10.0,
                &view,
            ),
            Some(ResizeHandle::Column(0))
        );
        assert_eq!(
            hit_test_resize_handle(
                &sheet,
                ROW_HEADER_WIDTH + 50.0,
                COLUMN_HEADER_HEIGHT + 18.0,
                &view,
            ),
            Some(ResizeHandle::Row(0))
        );
        assert_eq!(
            hit_test_resize_handle(
                &sheet,
                ROW_HEADER_WIDTH + 50.0,
                COLUMN_HEADER_HEIGHT + 10.0,
                &view,
            ),
            None
        );
        assert_eq!(
            hit_test_resize_handle(
                &sheet,
                ROW_HEADER_WIDTH + 50.0,
                COLUMN_HEADER_HEIGHT / 2.0,
                &view,
            ),
            None
        );
        assert_eq!(
            hit_test_resize_handle(
                &sheet,
                ROW_HEADER_WIDTH / 2.0,
                COLUMN_HEADER_HEIGHT + 10.0,
                &view,
            ),
            None
        );
    }

    #[test]
    fn cell_border_intersections_choose_the_nearest_axis() {
        let sheet = MockSheet::uniform();
        let view = viewport(0.0, 0.0);

        assert_eq!(
            hit_test_resize_handle(
                &sheet,
                ROW_HEADER_WIDTH + 99.0,
                COLUMN_HEADER_HEIGHT + 18.0,
                &view,
            ),
            Some(ResizeHandle::Column(0))
        );
        assert_eq!(
            hit_test_resize_handle(
                &sheet,
                ROW_HEADER_WIDTH + 97.0,
                COLUMN_HEADER_HEIGHT + 19.0,
                &view,
            ),
            Some(ResizeHandle::Row(0))
        );
        // Exact ties consistently favor the vertical separator.
        assert_eq!(
            hit_test_resize_handle(
                &sheet,
                ROW_HEADER_WIDTH + 100.0,
                COLUMN_HEADER_HEIGHT + 20.0,
                &view,
            ),
            Some(ResizeHandle::Column(0))
        );
    }

    #[test]
    fn cell_border_resize_hit_testing_accounts_for_scrolling() {
        let sheet = MockSheet::uniform();
        let view = viewport(110.0, 45.0);

        // Column 1 ends at sheet offset 200 and appears at body x + 90.
        assert_eq!(
            hit_test_resize_handle(
                &sheet,
                ROW_HEADER_WIDTH + 90.0,
                COLUMN_HEADER_HEIGHT + 8.0,
                &view,
            ),
            Some(ResizeHandle::Column(1))
        );
        // Row 2 ends at sheet offset 60 and appears at body y + 15.
        assert_eq!(
            hit_test_resize_handle(
                &sheet,
                ROW_HEADER_WIDTH + 40.0,
                COLUMN_HEADER_HEIGHT + 15.0,
                &view,
            ),
            Some(ResizeHandle::Row(2))
        );
    }

    #[test]
    fn resize_hit_testing_honors_custom_layout_and_tolerance() {
        let sheet = MockSheet::uniform();
        let layout = GridLayout::new(80.0, 30.0, 0);
        let mut view = viewport(0.0, 0.0);
        view.width = 380.0;
        view.height = 90.0;

        assert_eq!(
            hit_test_resize_handle_with_layout(&sheet, 181.0, 15.0, &view, layout, 1.0,),
            Some(ResizeHandle::Column(0))
        );
        assert_eq!(
            hit_test_resize_handle_with_layout(&sheet, 182.0, 15.0, &view, layout, 1.0,),
            None
        );
    }

    #[test]
    fn final_resize_separator_is_hittable_from_the_blank_side() {
        let sheet = Sheet::with_default_dimensions(0.000_01, 0.01);
        assert!(sheet.is_ok());
        let sheet = sheet.unwrap_or_default();
        let view = viewport(0.0, 0.0);
        let final_column_x = ROW_HEADER_WIDTH + sheet.column_offset(MAX_COLUMNS) as f32 + 1.0;
        let final_row_y = COLUMN_HEADER_HEIGHT + sheet.row_offset(MAX_ROWS) as f32 + 1.0;

        assert_eq!(
            hit_test_resize_handle(&sheet, final_column_x, 10.0, &view),
            Some(ResizeHandle::Column(MAX_COLUMNS - 1))
        );
        assert_eq!(
            hit_test_resize_handle(&sheet, 20.0, final_row_y, &view),
            Some(ResizeHandle::Row(MAX_ROWS - 1))
        );
    }

    #[test]
    fn scroll_limits_reserve_the_grid_body_extent() {
        let sheet = MockSheet::uniform();
        let view = viewport(0.0, 0.0);

        let limits = max_scroll_offsets(&sheet, &view);

        assert_eq!(
            limits.x,
            f64::from(MAX_COLUMNS) * f64::from(sheet.default_column_width) - 300.0
        );
        assert_eq!(
            limits.y,
            f64::from(MAX_ROWS) * f64::from(sheet.default_row_height) - 60.0
        );
    }

    #[test]
    fn scroll_limits_remain_finite_for_largest_f32_dimensions() {
        let sheet = Sheet::with_default_dimensions(f32::MAX, f32::MAX);
        assert!(sheet.is_ok());
        let sheet = sheet.unwrap_or_default();
        let limits = max_scroll_offsets(&sheet, &viewport(0.0, 0.0));

        assert!(limits.x.is_finite());
        assert!(limits.y.is_finite());
        assert!(limits.x > f64::from(f32::MAX));
        assert!(limits.y > f64::from(f32::MAX));
    }

    #[test]
    fn scroll_clamping_handles_negative_and_non_finite_input() {
        let sheet = MockSheet::uniform();
        let mut negative = viewport(-20.0, f64::NAN);
        assert_eq!(
            clamp_viewport_scroll(&sheet, &mut negative),
            ScrollOffset { x: 0.0, y: 0.0 }
        );

        let mut infinite = viewport(f64::INFINITY, f64::INFINITY);
        let limits = max_scroll_offsets(&sheet, &infinite);
        assert_eq!(clamp_viewport_scroll(&sheet, &mut infinite), limits);
    }

    #[test]
    fn rectangle_intersection_produces_a_clip_rectangle() {
        let left = Rect {
            x: 10.0,
            y: 20.0,
            width: 50.0,
            height: 40.0,
        };
        let right = Rect {
            x: 40.0,
            y: 10.0,
            width: 30.0,
            height: 30.0,
        };

        assert_eq!(
            left.intersection(right),
            Some(Rect {
                x: 40.0,
                y: 20.0,
                width: 20.0,
                height: 20.0,
            })
        );
    }
}
