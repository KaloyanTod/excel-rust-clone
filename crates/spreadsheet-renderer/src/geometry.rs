//! Pure spreadsheet viewport geometry.
//!
//! The viewport is anchored to a logical cell rather than an absolute pixel
//! offset. Geometry is prepared once per frame as a [`VisibleLayout`], then
//! shared by rendering, hit testing, selection, resizing, and IME placement.
//! Logical coordinate arithmetic is checked or saturating and never wraps.

use core::fmt;

pub use spreadsheet_core::CellRegion;
use spreadsheet_core::{CellPosition, SheetView};

/// Width of the row-number header in logical pixels.
pub const ROW_HEADER_WIDTH: f32 = 56.0;

/// Height of the column-label header in logical pixels.
pub const COLUMN_HEADER_HEIGHT: f32 = 24.0;

/// Number of cells included beyond each edge of the visible body.
pub const OVERSCAN_CELLS: u32 = 1;

/// Distance on either side of a separator that starts a resize drag.
pub const RESIZE_HIT_TOLERANCE: f32 = 4.0;

const LAST_CELL_INDEX: u64 = u64::MAX - 1;
const AXIS_WALK_LIMIT: usize = 4_096;
const LAYOUT_CELL_LIMIT: usize = 65_536;
const MAX_LEADING_OVERSCAN: u32 = 4_096;

/// The default layout used by the convenience geometry functions.
pub const DEFAULT_GRID_LAYOUT: GridLayout = GridLayout {
    row_header_width: ROW_HEADER_WIDTH,
    column_header_height: COLUMN_HEADER_HEIGHT,
    overscan_rows: OVERSCAN_CELLS,
    overscan_columns: OVERSCAN_CELLS,
};

/// A viewport origin anchored inside one logical cell.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ViewportOrigin {
    /// Row containing the top edge of the grid body.
    pub row: u64,
    /// Column containing the left edge of the grid body.
    pub column: u64,
    /// Logical pixels hidden at the left of `column`.
    pub x_inside_column: f64,
    /// Logical pixels hidden above `row`.
    pub y_inside_row: f64,
}

/// The scrollable viewport, expressed in logical device-independent pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    /// Cell-anchored scroll origin.
    pub origin: ViewportOrigin,
    /// Total window width, including row headers.
    pub width: f32,
    /// Total window height, including column headers.
    pub height: f32,
    /// Number of physical pixels in one logical pixel.
    pub scale_factor: f64,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            origin: ViewportOrigin::default(),
            width: 0.0,
            height: 0.0,
            scale_factor: 1.0,
        }
    }
}

/// Header sizes and overscan used when preparing a visible layout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridLayout {
    /// Width reserved for row headers.
    pub row_header_width: f32,
    /// Height reserved for column headers.
    pub column_header_height: f32,
    /// Number of rows generated before and after the visible rows.
    pub overscan_rows: u32,
    /// Number of columns generated before and after the visible columns.
    pub overscan_columns: u32,
}

impl GridLayout {
    /// Creates a layout with supplied header sizes and symmetric overscan.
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

/// Prepared screen geometry for one visible or overscanned axis cell.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AxisCellLayout {
    /// Logical row or column index.
    pub index: u64,
    /// Leading edge in logical viewport coordinates.
    pub screen_start: f32,
    /// Cell extent in logical pixels.
    pub size: f32,
}

impl AxisCellLayout {
    /// Returns the trailing screen edge of this axis cell.
    #[must_use]
    pub fn screen_end(self) -> f32 {
        self.screen_start + self.size
    }

    fn contains(self, coordinate: f32) -> bool {
        coordinate >= self.screen_start && coordinate < self.screen_end()
    }
}

/// Screen geometry prepared for the visible rows and columns of one frame.
#[derive(Debug, Clone, PartialEq)]
pub struct VisibleLayout {
    /// Visible and one-cell-overscanned rows.
    pub rows: Vec<AxisCellLayout>,
    /// Visible and one-cell-overscanned columns.
    pub columns: Vec<AxisCellLayout>,
    /// Half-open logical region covered by `rows` and `columns`.
    pub region: CellRegion,
}

impl VisibleLayout {
    /// Returns the prepared row entry for `row`.
    #[must_use]
    pub fn row(&self, row: u64) -> Option<&AxisCellLayout> {
        self.rows.iter().find(|entry| entry.index == row)
    }

    /// Returns the prepared column entry for `column`.
    #[must_use]
    pub fn column(&self, column: u64) -> Option<&AxisCellLayout> {
        self.columns.iter().find(|entry| entry.index == column)
    }

    /// Returns a cell rectangle only when both axes are in this layout.
    #[must_use]
    pub fn cell_rect(&self, position: CellPosition) -> Option<Rect> {
        let row = self.row(position.row)?;
        let column = self.column(position.column)?;
        Some(Rect {
            x: column.screen_start,
            y: row.screen_start,
            width: column.size,
            height: row.size,
        })
    }
}

/// A row or column whose trailing separator can be dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeHandle {
    /// Resize the height of the zero-based row.
    Row(u64),
    /// Resize the width of the zero-based column.
    Column(u64),
}

/// Error returned when a coordinate cannot be represented as a column label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnLabelError {
    /// The exclusive coordinate boundary was supplied.
    CoordinateOverflow,
}

impl fmt::Display for ColumnLabelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CoordinateOverflow => formatter.write_str("column coordinate overflow"),
        }
    }
}

impl std::error::Error for ColumnLabelError {}

#[derive(Clone, Copy)]
enum Axis {
    Row,
    Column,
}

impl Axis {
    fn size(self, sheet: &dyn SheetView, index: u64) -> Option<f32> {
        let size = match self {
            Self::Row => sheet.row_height(index),
            Self::Column => sheet.column_width(index),
        };
        (size.is_finite() && size > 0.0).then_some(size)
    }
}

/// Returns the rectangle in which cells can be drawn.
#[must_use]
pub fn grid_body_rect(viewport: &Viewport) -> Rect {
    grid_body_rect_with_grid_layout(viewport, DEFAULT_GRID_LAYOUT)
}

/// Returns the cell drawing rectangle for a particular grid layout.
#[must_use]
pub fn grid_body_rect_with_grid_layout(viewport: &Viewport, layout: GridLayout) -> Rect {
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
    corner_header_rect_with_grid_layout(DEFAULT_GRID_LAYOUT)
}

/// Returns the top-left header corner for a particular grid layout.
#[must_use]
pub fn corner_header_rect_with_grid_layout(layout: GridLayout) -> Rect {
    Rect {
        x: 0.0,
        y: 0.0,
        width: layout.usable_row_header_width(),
        height: layout.usable_column_header_height(),
    }
}

/// Prepares the visible axes using the default header sizes and one-cell overscan.
#[must_use]
pub fn visible_layout(sheet: &dyn SheetView, viewport: &Viewport) -> VisibleLayout {
    visible_layout_with_grid_layout(sheet, viewport, DEFAULT_GRID_LAYOUT)
}

/// Prepares visible axes for a particular header and overscan configuration.
#[must_use]
pub fn visible_layout_with_grid_layout(
    sheet: &dyn SheetView,
    viewport: &Viewport,
    grid_layout: GridLayout,
) -> VisibleLayout {
    let body = grid_body_rect_with_grid_layout(viewport, grid_layout);
    let (column, x_inside_column) = normalized_axis_copy(
        sheet,
        Axis::Column,
        viewport.origin.column,
        viewport.origin.x_inside_column,
    );
    let (row, y_inside_row) = normalized_axis_copy(
        sheet,
        Axis::Row,
        viewport.origin.row,
        viewport.origin.y_inside_row,
    );

    let columns = visible_axis_layout(
        sheet,
        Axis::Column,
        column,
        x_inside_column,
        body.x,
        body.width,
        grid_layout.overscan_columns,
    );
    let rows = visible_axis_layout(
        sheet,
        Axis::Row,
        row,
        y_inside_row,
        body.y,
        body.height,
        grid_layout.overscan_rows,
    );

    let (start_row, end_row) = region_axis(&rows, row);
    let (start_column, end_column) = region_axis(&columns, column);
    VisibleLayout {
        rows,
        columns,
        region: CellRegion {
            start_row,
            end_row,
            start_column,
            end_column,
        },
    }
}

/// Returns a prepared cell rectangle without recalculating sheet geometry.
#[must_use]
pub fn cell_to_screen_rect(layout: &VisibleLayout, position: CellPosition) -> Option<Rect> {
    layout.cell_rect(position)
}

/// Returns the visible portion of a prepared cell, suitable for IME placement.
#[must_use]
pub fn visible_cell_rect(
    layout: &VisibleLayout,
    position: CellPosition,
    viewport: &Viewport,
) -> Option<Rect> {
    layout
        .cell_rect(position)?
        .intersection(grid_body_rect(viewport))
}

/// Returns the rectangle for a prepared row header.
#[must_use]
pub fn row_header_rect(layout: &VisibleLayout, row: u64, viewport: &Viewport) -> Option<Rect> {
    row_header_rect_with_grid_layout(layout, row, viewport, DEFAULT_GRID_LAYOUT)
}

/// Returns a prepared row header rectangle for a particular grid layout.
#[must_use]
pub fn row_header_rect_with_grid_layout(
    layout: &VisibleLayout,
    row: u64,
    _viewport: &Viewport,
    grid_layout: GridLayout,
) -> Option<Rect> {
    let row = layout.row(row)?;
    Some(Rect {
        x: 0.0,
        y: row.screen_start,
        width: grid_layout.usable_row_header_width(),
        height: row.size,
    })
}

/// Returns the rectangle for a prepared column header.
#[must_use]
pub fn column_header_rect(
    layout: &VisibleLayout,
    column: u64,
    viewport: &Viewport,
) -> Option<Rect> {
    column_header_rect_with_grid_layout(layout, column, viewport, DEFAULT_GRID_LAYOUT)
}

/// Returns a prepared column header rectangle for a particular grid layout.
#[must_use]
pub fn column_header_rect_with_grid_layout(
    layout: &VisibleLayout,
    column: u64,
    _viewport: &Viewport,
    grid_layout: GridLayout,
) -> Option<Rect> {
    let column = layout.column(column)?;
    Some(Rect {
        x: column.screen_start,
        y: 0.0,
        width: column.size,
        height: grid_layout.usable_column_header_height(),
    })
}

/// Converts a logical mouse position to a cell from a prepared layout.
#[must_use]
pub fn hit_test_cell(
    layout: &VisibleLayout,
    mouse_x: f32,
    mouse_y: f32,
    viewport: &Viewport,
) -> Option<CellPosition> {
    hit_test_cell_with_grid_layout(layout, mouse_x, mouse_y, viewport, DEFAULT_GRID_LAYOUT)
}

/// Converts a logical mouse position to a cell for a particular grid layout.
#[must_use]
pub fn hit_test_cell_with_grid_layout(
    layout: &VisibleLayout,
    mouse_x: f32,
    mouse_y: f32,
    viewport: &Viewport,
    grid_layout: GridLayout,
) -> Option<CellPosition> {
    let body = grid_body_rect_with_grid_layout(viewport, grid_layout);
    if !body.contains(mouse_x, mouse_y) {
        return None;
    }

    Some(CellPosition {
        row: layout.rows.iter().find(|row| row.contains(mouse_y))?.index,
        column: layout
            .columns
            .iter()
            .find(|column| column.contains(mouse_x))?
            .index,
    })
}

/// Finds a resize handle near a separator in a prepared layout.
#[must_use]
pub fn hit_test_resize_handle(
    layout: &VisibleLayout,
    mouse_x: f32,
    mouse_y: f32,
    viewport: &Viewport,
) -> Option<ResizeHandle> {
    hit_test_resize_handle_with_grid_layout(
        layout,
        mouse_x,
        mouse_y,
        viewport,
        DEFAULT_GRID_LAYOUT,
        RESIZE_HIT_TOLERANCE,
    )
}

/// Finds a resize handle for a particular grid layout and hit tolerance.
#[must_use]
pub fn hit_test_resize_handle_with_grid_layout(
    layout: &VisibleLayout,
    mouse_x: f32,
    mouse_y: f32,
    viewport: &Viewport,
    grid_layout: GridLayout,
    tolerance: f32,
) -> Option<ResizeHandle> {
    let body = grid_body_rect_with_grid_layout(viewport, grid_layout);
    let tolerance = finite_non_negative(tolerance);
    let column_header = Rect {
        x: body.x,
        y: 0.0,
        width: body.width,
        height: body.y,
    };
    if column_header.contains(mouse_x, mouse_y) {
        return resize_boundary(&layout.columns, mouse_x, tolerance)
            .map(|hit| ResizeHandle::Column(hit.resized_index));
    }

    let row_header = Rect {
        x: 0.0,
        y: body.y,
        width: body.x,
        height: body.height,
    };
    if row_header.contains(mouse_x, mouse_y) {
        return resize_boundary(&layout.rows, mouse_y, tolerance)
            .map(|hit| ResizeHandle::Row(hit.resized_index));
    }

    if body.contains(mouse_x, mouse_y) {
        let column = resize_boundary(&layout.columns, mouse_x, tolerance);
        let row = resize_boundary(&layout.rows, mouse_y, tolerance);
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

/// Pans the viewport by logical pixels; positive values move forward.
///
/// Normal wheel deltas walk exact custom dimensions. An iteration guard and
/// bounded fast path prevent unusual deltas from monopolizing the UI thread.
pub fn pan_viewport(
    sheet: &dyn SheetView,
    viewport: &mut Viewport,
    delta_x: f64,
    delta_y: f64,
) -> bool {
    let before = viewport.origin;
    pan_axis(
        sheet,
        Axis::Column,
        &mut viewport.origin.column,
        &mut viewport.origin.x_inside_column,
        delta_x,
    );
    pan_axis(
        sheet,
        Axis::Row,
        &mut viewport.origin.row,
        &mut viewport.origin.y_inside_row,
        delta_y,
    );
    viewport.origin != before
}

/// Re-normalizes inside-cell offsets after dimension changes.
pub fn normalize_viewport_origin(sheet: &dyn SheetView, viewport: &mut Viewport) -> bool {
    pan_viewport(sheet, viewport, 0.0, 0.0)
}

/// Adjusts a viewport so `position` is fully visible where possible.
///
/// The supplied layout must have been prepared from the viewport's current
/// origin. The caller should prepare a fresh layout when this returns `true`.
pub fn ensure_cell_visible(
    sheet: &dyn SheetView,
    viewport: &mut Viewport,
    layout: &VisibleLayout,
    position: CellPosition,
) -> bool {
    ensure_cell_visible_with_grid_layout(sheet, viewport, layout, position, DEFAULT_GRID_LAYOUT)
}

/// Adjusts a viewport for a cell using a particular grid layout.
pub fn ensure_cell_visible_with_grid_layout(
    sheet: &dyn SheetView,
    viewport: &mut Viewport,
    layout: &VisibleLayout,
    position: CellPosition,
    grid_layout: GridLayout,
) -> bool {
    if position.row == u64::MAX || position.column == u64::MAX {
        return false;
    }
    let body = grid_body_rect_with_grid_layout(viewport, grid_layout);
    let before = viewport.origin;
    ensure_axis_visible(
        sheet,
        Axis::Column,
        &layout.columns,
        position.column,
        body.x,
        body.width,
        &mut viewport.origin.column,
        &mut viewport.origin.x_inside_column,
    );
    ensure_axis_visible(
        sheet,
        Axis::Row,
        &layout.rows,
        position.row,
        body.y,
        body.height,
        &mut viewport.origin.row,
        &mut viewport.origin.y_inside_row,
    );
    viewport.origin != before
}

/// Converts a zero-based column index to a spreadsheet column label.
///
/// The exclusive `u64::MAX` boundary returns a typed error instead of wrapping.
pub fn column_label(column: u64) -> Result<String, ColumnLabelError> {
    let mut value = column
        .checked_add(1)
        .ok_or(ColumnLabelError::CoordinateOverflow)?;
    let mut reversed = Vec::with_capacity(14);
    while value > 0 {
        value -= 1;
        let remainder = u8::try_from(value % 26).expect("base-26 remainder fits in u8");
        reversed.push(b'A' + remainder);
        value /= 26;
    }
    reversed.reverse();
    Ok(reversed.into_iter().map(char::from).collect())
}

fn visible_axis_layout(
    sheet: &dyn SheetView,
    axis: Axis,
    anchor_index: u64,
    inside: f64,
    body_start: f32,
    body_extent: f32,
    overscan: u32,
) -> Vec<AxisCellLayout> {
    if body_extent <= 0.0 || !body_extent.is_finite() {
        return Vec::new();
    }

    let anchor_index = anchor_index.min(LAST_CELL_INDEX);
    let mut cells = Vec::new();
    let anchor_start = f64::from(body_start) - inside;
    let mut leading = Vec::new();
    let mut leading_index = anchor_index;
    let mut leading_start = anchor_start;
    for _ in 0..overscan.min(MAX_LEADING_OVERSCAN) {
        if leading_index == 0 {
            break;
        }
        let previous = leading_index.saturating_sub(1);
        let Some(size) = axis.size(sheet, previous) else {
            break;
        };
        leading_start -= f64::from(size);
        leading.push(AxisCellLayout {
            index: previous,
            screen_start: finite_f64_to_f32(leading_start),
            size,
        });
        leading_index = previous;
    }
    leading.reverse();
    cells.extend(leading);

    let body_end = f64::from(body_start) + f64::from(body_extent);
    let mut index = anchor_index;
    let mut screen_start = anchor_start;
    let mut trailing_left = overscan.min(MAX_LEADING_OVERSCAN);
    while cells.len() < LAYOUT_CELL_LIMIT {
        let Some(size) = axis.size(sheet, index) else {
            break;
        };
        cells.push(AxisCellLayout {
            index,
            screen_start: finite_f64_to_f32(screen_start),
            size,
        });
        screen_start += f64::from(size);

        let Some(next) = index.checked_add(1).filter(|next| *next < u64::MAX) else {
            break;
        };
        index = next;
        if screen_start < body_end {
            continue;
        }
        if trailing_left == 0 {
            break;
        }
        trailing_left -= 1;
    }
    cells
}

fn region_axis(cells: &[AxisCellLayout], fallback: u64) -> (u64, u64) {
    let Some(first) = cells.first() else {
        let boundary = fallback.min(LAST_CELL_INDEX);
        return (boundary, boundary);
    };
    let last = cells.last().expect("a first axis cell implies a last cell");
    (first.index, last.index.saturating_add(1))
}

#[derive(Debug, Clone, Copy)]
struct ResizeBoundaryHit {
    resized_index: u64,
    distance: f32,
}

fn resize_boundary(
    cells: &[AxisCellLayout],
    coordinate: f32,
    tolerance: f32,
) -> Option<ResizeBoundaryHit> {
    cells
        .iter()
        .map(|cell| ResizeBoundaryHit {
            resized_index: cell.index,
            distance: (cell.screen_end() - coordinate).abs(),
        })
        .filter(|hit| hit.distance <= tolerance)
        .min_by(|left, right| left.distance.total_cmp(&right.distance))
}

fn normalized_axis_copy(
    sheet: &dyn SheetView,
    axis: Axis,
    mut index: u64,
    mut inside: f64,
) -> (u64, f64) {
    pan_axis(sheet, axis, &mut index, &mut inside, 0.0);
    (index, inside)
}

fn pan_axis(sheet: &dyn SheetView, axis: Axis, index: &mut u64, inside: &mut f64, delta: f64) {
    *index = (*index).min(LAST_CELL_INDEX);
    if !inside.is_finite() {
        *inside = 0.0;
    }
    if !delta.is_finite() {
        return;
    }
    *inside += delta;
    if !inside.is_finite() {
        if delta.is_sign_positive() {
            *index = LAST_CELL_INDEX;
            *inside = axis
                .size(sheet, axis_index(*index))
                .map_or(0.0, |size| maximum_inside(f64::from(size)));
        } else {
            *index = 0;
            *inside = 0.0;
        }
        return;
    }

    for _ in 0..AXIS_WALK_LIMIT {
        let Some(size) = axis.size(sheet, axis_index(*index)).map(f64::from) else {
            *inside = 0.0;
            return;
        };
        if *inside >= size {
            if *index == LAST_CELL_INDEX {
                *inside = maximum_inside(size);
                return;
            }
            *inside -= size;
            *index = index.saturating_add(1).min(LAST_CELL_INDEX);
        } else if *inside < 0.0 {
            if *index == 0 {
                *inside = 0.0;
                return;
            }
            *index = index.saturating_sub(1);
            let Some(previous_size) = axis.size(sheet, axis_index(*index)).map(f64::from) else {
                *inside = 0.0;
                return;
            };
            *inside += previous_size;
        } else {
            return;
        }
    }

    fast_normalize_axis(sheet, axis, index, inside);
}

fn fast_normalize_axis(sheet: &dyn SheetView, axis: Axis, index: &mut u64, inside: &mut f64) {
    let Some(step) = axis.size(sheet, axis_index(*index)).map(f64::from) else {
        *inside = 0.0;
        return;
    };
    if *inside >= step && *index < LAST_CELL_INDEX {
        let estimated = f64_to_u64_saturating((*inside / step).floor()).max(1);
        let jump = estimated.min(LAST_CELL_INDEX.saturating_sub(*index));
        *index = index.saturating_add(jump).min(LAST_CELL_INDEX);
        *inside -= (jump as f64) * step;
    } else if *inside < 0.0 && *index > 0 {
        let estimated = f64_to_u64_saturating(((-*inside) / step).ceil()).max(1);
        let jump = estimated.min(*index);
        *index = index.saturating_sub(jump);
        *inside += (jump as f64) * step;
    }

    for _ in 0..AXIS_WALK_LIMIT {
        let Some(size) = axis.size(sheet, axis_index(*index)).map(f64::from) else {
            *inside = 0.0;
            return;
        };
        if *inside >= size && *index < LAST_CELL_INDEX {
            *inside -= size;
            *index = index.saturating_add(1).min(LAST_CELL_INDEX);
        } else if *inside < 0.0 && *index > 0 {
            *index = index.saturating_sub(1);
            *inside += axis.size(sheet, axis_index(*index)).map_or(0.0, f64::from);
        } else {
            if *index == 0 && *inside < 0.0 {
                *inside = 0.0;
            } else if *index == LAST_CELL_INDEX && *inside >= size {
                *inside = maximum_inside(size);
            }
            return;
        }
    }

    // A pathological SheetView cannot keep normalization unbounded.
    let size = axis.size(sheet, axis_index(*index)).map_or(1.0, f64::from);
    *inside = inside.clamp(0.0, maximum_inside(size));
}

#[allow(clippy::too_many_arguments)]
fn ensure_axis_visible(
    sheet: &dyn SheetView,
    axis: Axis,
    cells: &[AxisCellLayout],
    target: u64,
    body_start: f32,
    body_extent: f32,
    origin_index: &mut u64,
    inside: &mut f64,
) {
    if body_extent <= 0.0 || !body_extent.is_finite() {
        return;
    }
    if let Some(cell) = cells.iter().find(|cell| cell.index == target) {
        let body_end = body_start + body_extent;
        if cell.screen_start < body_start {
            *origin_index = target;
            *inside = 0.0;
        } else if cell.screen_end() > body_end {
            pan_axis(
                sheet,
                axis,
                origin_index,
                inside,
                f64::from(cell.screen_end() - body_end),
            );
        }
        return;
    }

    if target < *origin_index {
        *origin_index = target;
        *inside = 0.0;
        return;
    }
    let (aligned_index, aligned_inside) =
        align_target_trailing_edge(sheet, axis, target, f64::from(body_extent));
    *origin_index = aligned_index;
    *inside = aligned_inside;
}

fn align_target_trailing_edge(
    sheet: &dyn SheetView,
    axis: Axis,
    target: u64,
    extent: f64,
) -> (u64, f64) {
    let mut index = target.min(LAST_CELL_INDEX);
    let Some(target_size) = axis.size(sheet, index).map(f64::from) else {
        return (index, 0.0);
    };
    let mut accumulated = target_size;
    for _ in 0..AXIS_WALK_LIMIT {
        if accumulated >= extent || index == 0 {
            return (index, (accumulated - extent).max(0.0));
        }
        index = index.saturating_sub(1);
        let Some(size) = axis.size(sheet, index).map(f64::from) else {
            return (target, 0.0);
        };
        accumulated += size;
    }
    (target, (target_size - extent).max(0.0))
}

fn axis_index(index: u64) -> u64 {
    index.min(LAST_CELL_INDEX)
}

fn maximum_inside(size: f64) -> f64 {
    (size - (size.abs() * f64::EPSILON).max(f64::EPSILON)).max(0.0)
}

fn finite_non_negative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

fn finite_f64_to_f32(value: f64) -> f32 {
    if value.is_nan() {
        0.0
    } else if value >= f64::from(f32::MAX) {
        f32::MAX
    } else if value <= f64::from(f32::MIN) {
        f32::MIN
    } else {
        value as f32
    }
}

fn f64_to_u64_saturating(value: f64) -> u64 {
    if !value.is_finite() || value >= u64::MAX as f64 {
        u64::MAX
    } else if value <= 0.0 {
        0
    } else {
        value as u64
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use spreadsheet_core::Cell;

    use super::*;

    struct MockSheet {
        active: CellPosition,
        default_row_height: f32,
        default_column_width: f32,
        row_heights: BTreeMap<u64, f32>,
        column_widths: BTreeMap<u64, f32>,
    }

    impl MockSheet {
        fn uniform() -> Self {
            Self {
                active: CellPosition::new(0, 0),
                default_row_height: 20.0,
                default_column_width: 100.0,
                row_heights: BTreeMap::new(),
                column_widths: BTreeMap::new(),
            }
        }
    }

    impl SheetView for MockSheet {
        fn cell(&self, _position: CellPosition) -> Option<&Cell> {
            None
        }

        fn active_cell(&self) -> CellPosition {
            self.active
        }

        fn row_height(&self, row: u64) -> f32 {
            self.row_heights
                .get(&row)
                .copied()
                .unwrap_or(self.default_row_height)
        }

        fn column_width(&self, column: u64) -> f32 {
            self.column_widths
                .get(&column)
                .copied()
                .unwrap_or(self.default_column_width)
        }
    }

    fn viewport(origin: ViewportOrigin, width: f32, height: f32) -> Viewport {
        Viewport {
            origin,
            width,
            height,
            scale_factor: 1.0,
        }
    }

    fn indices(cells: &[AxisCellLayout]) -> Vec<u64> {
        cells.iter().map(|cell| cell.index).collect()
    }

    #[test]
    fn visible_layout_has_exactly_one_trailing_overscan_cell() {
        let sheet = MockSheet::uniform();
        let view = viewport(ViewportOrigin::default(), ROW_HEADER_WIDTH + 250.0, 84.0);
        let layout = visible_layout(&sheet, &view);

        assert_eq!(indices(&layout.columns), vec![0, 1, 2, 3]);
        assert_eq!(indices(&layout.rows), vec![0, 1, 2, 3]);
        assert_eq!(layout.region.start_column, 0);
        assert_eq!(layout.region.end_column, 4);
    }

    #[test]
    fn anchored_custom_sizes_and_leading_overscan_are_preserved() {
        let mut sheet = MockSheet::uniform();
        sheet.column_widths.insert(7, 120.0);
        sheet.column_widths.insert(6, 80.0);
        sheet.row_heights.insert(5, 35.0);
        sheet.row_heights.insert(4, 15.0);
        let view = viewport(
            ViewportOrigin {
                row: 5,
                column: 7,
                x_inside_column: 25.0,
                y_inside_row: 5.0,
            },
            300.0,
            120.0,
        );
        let layout = visible_layout(&sheet, &view);

        assert_eq!(layout.columns[0].index, 6);
        assert_eq!(layout.columns[1].index, 7);
        assert_eq!(layout.columns[1].screen_start, ROW_HEADER_WIDTH - 25.0);
        assert_eq!(layout.columns[1].size, 120.0);
        assert_eq!(layout.rows[0].index, 4);
        assert_eq!(layout.rows[1].screen_start, COLUMN_HEADER_HEIGHT - 5.0);
        assert_eq!(layout.rows[1].size, 35.0);
    }

    #[test]
    fn layout_near_u64_boundary_never_wraps() {
        let sheet = MockSheet::uniform();
        let view = viewport(
            ViewportOrigin {
                row: u64::MAX - 2,
                column: u64::MAX - 2,
                x_inside_column: 0.0,
                y_inside_row: 0.0,
            },
            500.0,
            200.0,
        );
        let layout = visible_layout(&sheet, &view);

        assert_eq!(
            indices(&layout.columns),
            vec![u64::MAX - 3, u64::MAX - 2, u64::MAX - 1]
        );
        assert_eq!(
            indices(&layout.rows),
            vec![u64::MAX - 3, u64::MAX - 2, u64::MAX - 1]
        );
        assert_eq!(layout.region.end_row, u64::MAX);
        assert_eq!(layout.region.end_column, u64::MAX);
    }

    #[test]
    fn exact_grid_boundary_hits_the_following_cell() {
        let sheet = MockSheet::uniform();
        let view = viewport(ViewportOrigin::default(), 400.0, 200.0);
        let layout = visible_layout(&sheet, &view);

        assert_eq!(
            hit_test_cell(
                &layout,
                ROW_HEADER_WIDTH + 100.0,
                COLUMN_HEADER_HEIGHT + 20.0,
                &view
            ),
            Some(CellPosition::new(1, 1))
        );
    }

    #[test]
    fn hit_testing_rejects_headers_and_window_edges() {
        let sheet = MockSheet::uniform();
        let view = viewport(ViewportOrigin::default(), 400.0, 200.0);
        let layout = visible_layout(&sheet, &view);

        assert_eq!(hit_test_cell(&layout, 20.0, 50.0, &view), None);
        assert_eq!(hit_test_cell(&layout, 100.0, 10.0, &view), None);
        assert_eq!(hit_test_cell(&layout, view.width, 50.0, &view), None);
    }

    #[test]
    fn resize_handles_use_the_same_custom_layout_boundaries() {
        let mut sheet = MockSheet::uniform();
        sheet.column_widths.insert(10, 135.0);
        sheet.row_heights.insert(20, 33.0);
        let view = viewport(
            ViewportOrigin {
                row: 20,
                column: 10,
                x_inside_column: 5.0,
                y_inside_row: 3.0,
            },
            500.0,
            300.0,
        );
        let layout = visible_layout(&sheet, &view);
        let cell = layout.cell_rect(CellPosition::new(20, 10)).unwrap();

        assert_eq!(
            hit_test_resize_handle(&layout, cell.right(), 12.0, &view),
            Some(ResizeHandle::Column(10))
        );
        assert_eq!(
            hit_test_resize_handle(&layout, 20.0, cell.bottom(), &view),
            Some(ResizeHandle::Row(20))
        );
    }

    #[test]
    fn cell_selection_headers_and_ime_share_prepared_axis_geometry() {
        let sheet = MockSheet::uniform();
        let view = viewport(
            ViewportOrigin {
                row: 50,
                column: 60,
                x_inside_column: 10.0,
                y_inside_row: 2.0,
            },
            500.0,
            300.0,
        );
        let layout = visible_layout(&sheet, &view);
        let position = CellPosition::new(50, 60);
        let cell = cell_to_screen_rect(&layout, position).unwrap();
        let row = row_header_rect(&layout, position.row, &view).unwrap();
        let column = column_header_rect(&layout, position.column, &view).unwrap();
        let ime = visible_cell_rect(&layout, position, &view).unwrap();

        assert_eq!((cell.y, cell.height), (row.y, row.height));
        assert_eq!((cell.x, cell.width), (column.x, column.width));
        assert_eq!(ime, cell.intersection(grid_body_rect(&view)).unwrap());
    }

    #[test]
    fn panning_normalizes_custom_sizes_and_clamps_at_a1() {
        let mut sheet = MockSheet::uniform();
        sheet.column_widths.insert(0, 40.0);
        sheet.column_widths.insert(1, 70.0);
        sheet.row_heights.insert(0, 10.0);
        sheet.row_heights.insert(1, 30.0);
        let mut view = viewport(ViewportOrigin::default(), 400.0, 200.0);

        assert!(pan_viewport(&sheet, &mut view, 50.0, 25.0));
        assert_eq!(view.origin.column, 1);
        assert_eq!(view.origin.x_inside_column, 10.0);
        assert_eq!(view.origin.row, 1);
        assert_eq!(view.origin.y_inside_row, 15.0);

        assert!(pan_viewport(&sheet, &mut view, -1_000.0, -1_000.0));
        assert_eq!(view.origin, ViewportOrigin::default());
    }

    #[test]
    fn panning_at_the_exclusive_boundary_saturates_without_wrapping() {
        let sheet = MockSheet::uniform();
        let mut view = viewport(
            ViewportOrigin {
                row: u64::MAX - 1,
                column: u64::MAX - 1,
                x_inside_column: 90.0,
                y_inside_row: 10.0,
            },
            400.0,
            200.0,
        );

        assert!(pan_viewport(&sheet, &mut view, 10_000.0, 10_000.0));
        assert_eq!(view.origin.column, u64::MAX - 1);
        assert_eq!(view.origin.row, u64::MAX - 1);
        assert!(view.origin.x_inside_column < 100.0);
        assert!(view.origin.y_inside_row < 20.0);
    }

    #[test]
    fn ensure_visible_uses_prepared_layout_then_requests_rebuild() {
        let sheet = MockSheet::uniform();
        let mut view = viewport(ViewportOrigin::default(), ROW_HEADER_WIDTH + 250.0, 84.0);
        let layout = visible_layout(&sheet, &view);

        assert!(ensure_cell_visible(
            &sheet,
            &mut view,
            &layout,
            CellPosition::new(100, 200)
        ));
        let rebuilt = visible_layout(&sheet, &view);
        let rect = rebuilt.cell_rect(CellPosition::new(100, 200)).unwrap();
        let body = grid_body_rect(&view);
        assert!(rect.x >= body.x && rect.right() <= body.right());
        assert!(rect.y >= body.y && rect.bottom() <= body.bottom());
    }

    #[test]
    fn zero_sized_grid_body_has_empty_axes_and_region() {
        let sheet = MockSheet::uniform();
        let view = viewport(
            ViewportOrigin::default(),
            ROW_HEADER_WIDTH,
            COLUMN_HEADER_HEIGHT,
        );
        let layout = visible_layout(&sheet, &view);

        assert!(layout.rows.is_empty());
        assert!(layout.columns.is_empty());
        assert_eq!(layout.region.start_row, layout.region.end_row);
        assert_eq!(layout.region.start_column, layout.region.end_column);
    }

    #[test]
    fn column_labels_use_u64_and_report_the_exclusive_boundary() {
        assert_eq!(column_label(0).unwrap(), "A");
        assert_eq!(column_label(25).unwrap(), "Z");
        assert_eq!(column_label(26).unwrap(), "AA");
        assert!(!column_label(u64::MAX - 1).unwrap().is_empty());
        assert_eq!(
            column_label(u64::MAX),
            Err(ColumnLabelError::CoordinateOverflow)
        );
    }
}
