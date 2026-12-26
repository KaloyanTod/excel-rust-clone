//! [`RendererController`]: the visible part of the sheet, its zoom, and which
//! cell is under the pointer. It combines `geometry` and `paint`.

use std::time::Instant;

use spreadsheet_core::{Cell, CellPosition, CellRegion, SheetView};

use crate::{
    geometry::{
        Rect, ResizeHandle, Viewport, ViewportOrigin, VisibleLayout, ensure_cell_visible,
        grid_body_rect, hit_test_cell, hit_test_resize_handle, normalize_viewport_origin,
        pan_viewport, visible_cell_rect, visible_layout,
    },
    paint::{GridOverlay, paint_grid},
};

/// Read-only visible geometry needed for streaming and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameMetrics {
    /// The cells laid out, including the extra ones around the edges.
    pub region: CellRegion,
    /// Number of rows laid out.
    pub rows: usize,
    /// Number of columns laid out.
    pub columns: usize,
}

/// Viewport, zoom, hit testing, and grid painting.
///
/// It owns no window, surface, device, or sheet. Every method receives the
/// cache-only [`SheetView`] it needs.
pub struct RendererController {
    viewport: Viewport,
    layout: VisibleLayout,
    zoom: f32,
}

impl RendererController {
    /// Starts at A1 with 100% zoom. [`Self::resize`] sets the real size.
    #[must_use]
    pub fn new(sheet: &dyn SheetView) -> Self {
        let viewport = Viewport {
            origin: ViewportOrigin::default(),
            width: 1.0,
            height: 1.0,
            scale_factor: 1.0,
        };
        let layout = visible_layout(&ZoomedSheet::new(sheet, 1.0), &viewport);
        Self {
            viewport,
            layout,
            zoom: 1.0,
        }
    }

    /// Updates the grid's logical size and display scale.
    pub fn resize(
        &mut self,
        sheet: &dyn SheetView,
        logical_width: f32,
        logical_height: f32,
        pixels_per_point: f32,
    ) -> bool {
        let previous = self.viewport;
        let previous_region = self.layout.region;
        self.viewport.width = finite_non_negative(logical_width);
        self.viewport.height = finite_non_negative(logical_height);
        self.viewport.scale_factor = usable_scale_factor(pixels_per_point);
        let zoomed = ZoomedSheet::new(sheet, self.zoom);
        let _ = normalize_viewport_origin(&zoomed, &mut self.viewport);
        self.refresh_layout(sheet);
        self.viewport != previous || self.layout.region != previous_region
    }

    /// Scrolls by points; positive values go right and down. Returns whether it moved.
    pub fn pan_by(&mut self, sheet: &dyn SheetView, delta_x: f64, delta_y: f64) -> bool {
        let zoomed = ZoomedSheet::new(sheet, self.zoom);
        let changed = pan_viewport(&zoomed, &mut self.viewport, delta_x, delta_y);
        if changed {
            self.refresh_layout(sheet);
        }
        changed
    }

    /// Scrolls just far enough to show the whole cell. Returns whether it moved.
    pub fn ensure_cell_visible(&mut self, sheet: &dyn SheetView, position: CellPosition) -> bool {
        let zoomed = ZoomedSheet::new(sheet, self.zoom);
        let changed = ensure_cell_visible(&zoomed, &mut self.viewport, &self.layout, position);
        if changed {
            self.refresh_layout(sheet);
        }
        changed
    }

    /// Call after row heights, column widths or the row and column maps changed.
    /// Returns whether the visible part of the sheet did.
    pub fn sheet_geometry_changed(&mut self, sheet: &dyn SheetView) -> bool {
        let previous_origin = self.viewport.origin;
        let previous_region = self.layout.region;
        let zoomed = ZoomedSheet::new(sheet, self.zoom);
        let _ = normalize_viewport_origin(&zoomed, &mut self.viewport);
        self.refresh_layout(sheet);
        self.viewport.origin != previous_origin || self.layout.region != previous_region
    }

    /// Sets zoom in the supported 50%-200% range, keeping `anchor` at the same
    /// screen position where viewport bounds permit.
    pub fn set_zoom(&mut self, sheet: &dyn SheetView, zoom: f32, anchor: CellPosition) -> bool {
        let zoom = zoom.clamp(0.5, 2.0);
        if (zoom - self.zoom).abs() <= f32::EPSILON {
            return false;
        }
        let before = self.visible_cell_rect(anchor).map(|rect| (rect.x, rect.y));
        self.zoom = zoom;
        self.refresh_layout(sheet);
        if let (Some((anchor_x, anchor_y)), Some(zoomed_rect)) =
            (before, self.visible_cell_rect(anchor))
        {
            let zoomed = ZoomedSheet::new(sheet, self.zoom);
            let _ = pan_viewport(
                &zoomed,
                &mut self.viewport,
                f64::from(zoomed_rect.x - anchor_x),
                f64::from(zoomed_rect.y - anchor_y),
            );
            self.refresh_layout(sheet);
        }
        let _ = self.ensure_cell_visible(sheet, anchor);
        true
    }

    /// The zoom factor; 1.0 is 100%.
    #[must_use]
    pub const fn zoom(&self) -> f32 {
        self.zoom
    }

    /// Refreshes the layout and returns the region to stream.
    pub fn prepare_frame(&mut self, sheet: &dyn SheetView) -> FrameMetrics {
        self.refresh_layout(sheet);
        self.metrics()
    }

    /// Paints the visible grid into `rect`, in egui's screen coordinates.
    ///
    /// Reads only resident cells through `sheet`; it never waits for storage.
    pub fn paint(
        &mut self,
        painter: &egui::Painter,
        rect: egui::Rect,
        sheet: &dyn SheetView,
        overlay: &GridOverlay,
    ) -> FrameMetrics {
        let started = Instant::now();
        self.refresh_layout(sheet);
        paint_grid(
            painter,
            rect,
            sheet,
            &self.viewport,
            &self.layout,
            self.zoom,
            overlay,
        );
        tracing::trace!(
            region = ?self.layout.region,
            rows = self.layout.rows.len(),
            columns = self.layout.columns.len(),
            paint_time_ms = started.elapsed().as_secs_f64() * 1000.0,
            "painted visible grid"
        );
        self.metrics()
    }

    /// The cell at a point of the grid, or `None` over the headers.
    #[must_use]
    pub fn hit_test_cell(&self, x: f32, y: f32) -> Option<CellPosition> {
        hit_test_cell(&self.layout, x, y, &self.viewport)
    }

    /// The row or column whose separator is near a point.
    #[must_use]
    pub fn hit_test_resize_handle(&self, x: f32, y: f32) -> Option<ResizeHandle> {
        hit_test_resize_handle(&self.layout, x, y, &self.viewport)
    }

    /// Where the visible part of a cell is, or `None` if it is out of view.
    #[must_use]
    pub fn visible_cell_rect(&self, position: CellPosition) -> Option<Rect> {
        visible_cell_rect(&self.layout, position, &self.viewport)
    }

    /// The grid without its headers.
    #[must_use]
    pub fn grid_body_rect(&self) -> Rect {
        grid_body_rect(&self.viewport)
    }

    /// Returns whether horizontal scrolling is clamped at the first column.
    #[must_use]
    pub fn is_at_horizontal_start(&self) -> bool {
        self.viewport.origin.column == 0 && self.viewport.origin.x_inside_column <= 0.0
    }

    /// Returns whether vertical scrolling is clamped at the first row.
    #[must_use]
    pub fn is_at_vertical_start(&self) -> bool {
        self.viewport.origin.row == 0 && self.viewport.origin.y_inside_row <= 0.0
    }

    /// What the last layout shows.
    #[must_use]
    pub fn metrics(&self) -> FrameMetrics {
        FrameMetrics {
            region: self.layout.region,
            rows: self.layout.rows.len(),
            columns: self.layout.columns.len(),
        }
    }

    /// Works out again which rows and columns are visible, and where.
    fn refresh_layout(&mut self, sheet: &dyn SheetView) {
        self.layout = visible_layout(&ZoomedSheet::new(sheet, self.zoom), &self.viewport);
    }
}

/// The sheet as the geometry sees it: every size multiplied by the zoom.
struct ZoomedSheet<'a> {
    sheet: &'a dyn SheetView,
    zoom: f32,
}

impl<'a> ZoomedSheet<'a> {
    /// Wraps `sheet` for one calculation.
    const fn new(sheet: &'a dyn SheetView, zoom: f32) -> Self {
        Self { sheet, zoom }
    }
}

impl SheetView for ZoomedSheet<'_> {
    fn cell(&self, position: CellPosition) -> Option<&Cell> {
        self.sheet.cell(position)
    }

    fn row_height(&self, row: u64) -> f32 {
        self.sheet.row_height(row) * self.zoom
    }

    fn column_width(&self, column: u64) -> f32 {
        self.sheet.column_width(column) * self.zoom
    }
}

/// A display scale to divide by; nonsense becomes 1.
fn usable_scale_factor(value: f32) -> f64 {
    if value.is_finite() && value > 0.0 {
        f64::from(value)
    } else {
        1.0
    }
}

/// A length to calculate with; nonsense becomes 0.
fn finite_non_negative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use spreadsheet_core::{
        Cell, CellPosition, DEFAULT_COLUMN_WIDTH, DEFAULT_ROW_HEIGHT, SheetView,
    };

    use super::RendererController;

    /// An empty sheet with default sizes.
    struct Blank;

    impl SheetView for Blank {
        fn cell(&self, _position: CellPosition) -> Option<&Cell> {
            None
        }

        fn row_height(&self, _row: u64) -> f32 {
            DEFAULT_ROW_HEIGHT
        }

        fn column_width(&self, _column: u64) -> f32 {
            DEFAULT_COLUMN_WIDTH
        }
    }

    #[test]
    fn controller_prepares_only_a_bounded_visible_region() {
        let sheet = Blank;
        let mut controller = RendererController::new(&sheet);
        controller.resize(&sheet, 800.0, 600.0, 1.0);
        let metrics = controller.prepare_frame(&sheet);
        assert!(metrics.rows < 100);
        assert!(metrics.columns < 100);
    }

    #[test]
    fn zoom_is_clamped_and_keeps_the_anchor_visible() {
        let sheet = Blank;
        let anchor = CellPosition::new(100, 100);
        let mut controller = RendererController::new(&sheet);
        controller.resize(&sheet, 640.0, 480.0, 1.0);
        assert!(controller.set_zoom(&sheet, 9.0, anchor));
        assert_eq!(controller.zoom(), 2.0);
        assert!(controller.visible_cell_rect(anchor).is_some());
    }

    #[test]
    fn zero_sized_viewport_has_an_empty_layout() {
        let sheet = Blank;
        let mut controller = RendererController::new(&sheet);
        controller.resize(&sheet, 0.0, 0.0, 2.0);
        let metrics = controller.prepare_frame(&sheet);
        assert_eq!((metrics.rows, metrics.columns), (0, 0));
    }

    #[test]
    fn dpi_changes_do_not_change_logical_visible_region() {
        let sheet = Blank;
        let mut controller = RendererController::new(&sheet);
        controller.resize(&sheet, 800.0, 600.0, 1.0);
        let first = controller.metrics().region;
        controller.resize(&sheet, 800.0, 600.0, 2.0);
        assert_eq!(controller.metrics().region, first);
    }

    #[test]
    fn scroll_start_state_tracks_panning_and_a1_clamping() {
        let sheet = Blank;
        let mut controller = RendererController::new(&sheet);
        controller.resize(&sheet, 800.0, 600.0, 1.0);
        assert!(controller.is_at_horizontal_start());
        assert!(controller.is_at_vertical_start());

        assert!(controller.pan_by(&sheet, 100.0, 100.0));
        assert!(!controller.is_at_horizontal_start());
        assert!(!controller.is_at_vertical_start());

        assert!(controller.pan_by(&sheet, -10_000.0, -10_000.0));
        assert!(controller.is_at_horizontal_start());
        assert!(controller.is_at_vertical_start());
    }

    #[test]
    fn zoom_keeps_the_visible_anchor_in_place() {
        let sheet = Blank;
        let anchor = CellPosition::new(3, 2);
        let mut controller = RendererController::new(&sheet);
        controller.resize(&sheet, 800.0, 600.0, 1.0);
        let before = controller.visible_cell_rect(anchor).unwrap();
        controller.set_zoom(&sheet, 1.5, anchor);
        let after = controller.visible_cell_rect(anchor).unwrap();
        assert!(
            (after.x - before.x).abs() <= 1.0,
            "before={before:?}, after={after:?}"
        );
        assert!(
            (after.y - before.y).abs() <= 1.0,
            "before={before:?}, after={after:?}"
        );
    }
}
