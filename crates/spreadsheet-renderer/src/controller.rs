use std::{sync::Arc, time::Instant};

use spreadsheet_core::{Cell, CellPosition, CellRegion, SheetView};

use crate::{
    PreparedRenderFrame,
    geometry::{
        Rect, ResizeHandle, Viewport, ViewportOrigin, VisibleLayout, ensure_cell_visible,
        grid_body_rect, hit_test_cell, hit_test_resize_handle, normalize_viewport_origin,
        pan_viewport, visible_cell_rect, visible_layout,
    },
    grid::prepare_grid_vertices,
    prepare_text_items,
};

/// Read-only visible geometry needed for streaming and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameMetrics {
    pub region: CellRegion,
    pub rows: usize,
    pub columns: usize,
}

/// CPU-only viewport, hit-testing, and visible-frame preparation.
///
/// It owns no window, surface, device, queue, or presentation state.
pub struct RendererController {
    viewport: Viewport,
    layout: VisibleLayout,
    zoom: f32,
    generation: u64,
}

impl RendererController {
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
            generation: 0,
        }
    }

    /// Updates the callback's logical size and display scale.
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

    pub fn pan_by(&mut self, sheet: &dyn SheetView, delta_x: f64, delta_y: f64) -> bool {
        let zoomed = ZoomedSheet::new(sheet, self.zoom);
        let changed = pan_viewport(&zoomed, &mut self.viewport, delta_x, delta_y);
        if changed {
            self.refresh_layout(sheet);
        }
        changed
    }

    pub fn ensure_cell_visible(&mut self, sheet: &dyn SheetView, position: CellPosition) -> bool {
        let zoomed = ZoomedSheet::new(sheet, self.zoom);
        let changed = ensure_cell_visible(&zoomed, &mut self.viewport, &self.layout, position);
        if changed {
            self.refresh_layout(sheet);
        }
        changed
    }

    pub fn sheet_geometry_changed(&mut self, sheet: &dyn SheetView) -> bool {
        let previous_origin = self.viewport.origin;
        let previous_region = self.layout.region;
        let zoomed = ZoomedSheet::new(sheet, self.zoom);
        let _ = normalize_viewport_origin(&zoomed, &mut self.viewport);
        self.refresh_layout(sheet);
        self.viewport.origin != previous_origin || self.layout.region != previous_region
    }

    /// Sets zoom in the supported 50%-200% range.
    pub fn set_zoom(&mut self, sheet: &dyn SheetView, zoom: f32) -> bool {
        let zoom = zoom.clamp(0.5, 2.0);
        if (zoom - self.zoom).abs() <= f32::EPSILON {
            return false;
        }
        let active = sheet.active_cell();
        let anchor = self.visible_cell_rect(active).map(|rect| (rect.x, rect.y));
        self.zoom = zoom;
        self.refresh_layout(sheet);
        if let (Some((anchor_x, anchor_y)), Some(zoomed_rect)) =
            (anchor, self.visible_cell_rect(active))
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
        let _ = self.ensure_cell_visible(sheet, active);
        true
    }

    #[must_use]
    pub const fn zoom(&self) -> f32 {
        self.zoom
    }

    pub fn prepare_frame(&mut self, sheet: &dyn SheetView) -> FrameMetrics {
        self.refresh_layout(sheet);
        self.metrics()
    }

    /// Snapshots all visible CPU data into an owned frame for the callback.
    #[must_use]
    pub fn build_frame(
        &mut self,
        sheet: &dyn SheetView,
        editing_cell: Option<CellPosition>,
    ) -> Arc<PreparedRenderFrame> {
        let started = Instant::now();
        self.refresh_layout(sheet);
        self.generation = self.generation.saturating_add(1);
        let zoomed = ZoomedSheet::new(sheet, self.zoom);
        let frame = Arc::new(PreparedRenderFrame {
            generation: self.generation,
            logical_width: self.viewport.width,
            logical_height: self.viewport.height,
            pixels_per_point: self.viewport.scale_factor as f32,
            spreadsheet_zoom: self.zoom,
            vertices: prepare_grid_vertices(&zoomed, &self.viewport, &self.layout),
            text: prepare_text_items(&zoomed, &self.viewport, &self.layout, editing_cell),
        });
        tracing::trace!(
            generation = frame.generation,
            region = ?self.layout.region,
            rows = self.layout.rows.len(),
            columns = self.layout.columns.len(),
            grid_vertices = frame.vertices.len(),
            text_items = frame.text.len(),
            build_time_ms = started.elapsed().as_secs_f64() * 1000.0,
            "built owned visible render frame"
        );
        frame
    }

    #[must_use]
    pub fn hit_test_cell(&self, x: f32, y: f32) -> Option<CellPosition> {
        hit_test_cell(&self.layout, x, y, &self.viewport)
    }

    #[must_use]
    pub fn hit_test_resize_handle(&self, x: f32, y: f32) -> Option<ResizeHandle> {
        hit_test_resize_handle(&self.layout, x, y, &self.viewport)
    }

    #[must_use]
    pub fn visible_cell_rect(&self, position: CellPosition) -> Option<Rect> {
        visible_cell_rect(&self.layout, position, &self.viewport)
    }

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

    #[must_use]
    pub fn metrics(&self) -> FrameMetrics {
        FrameMetrics {
            region: self.layout.region,
            rows: self.layout.rows.len(),
            columns: self.layout.columns.len(),
        }
    }

    fn refresh_layout(&mut self, sheet: &dyn SheetView) {
        self.layout = visible_layout(&ZoomedSheet::new(sheet, self.zoom), &self.viewport);
    }
}

struct ZoomedSheet<'a> {
    sheet: &'a dyn SheetView,
    zoom: f32,
}

impl<'a> ZoomedSheet<'a> {
    const fn new(sheet: &'a dyn SheetView, zoom: f32) -> Self {
        Self { sheet, zoom }
    }
}

impl SheetView for ZoomedSheet<'_> {
    fn cell(&self, position: CellPosition) -> Option<&Cell> {
        self.sheet.cell(position)
    }

    fn active_cell(&self) -> CellPosition {
        self.sheet.active_cell()
    }

    fn row_height(&self, row: u64) -> f32 {
        self.sheet.row_height(row) * self.zoom
    }

    fn column_width(&self, column: u64) -> f32 {
        self.sheet.column_width(column) * self.zoom
    }
}

fn usable_scale_factor(value: f32) -> f64 {
    if value.is_finite() && value > 0.0 {
        f64::from(value)
    } else {
        1.0
    }
}

fn finite_non_negative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use spreadsheet_core::{CellPosition, Sheet};

    use super::RendererController;

    #[test]
    fn controller_prepares_only_a_bounded_visible_region() {
        let sheet = Sheet::new();
        let mut controller = RendererController::new(&sheet);
        controller.resize(&sheet, 800.0, 600.0, 1.0);
        let metrics = controller.prepare_frame(&sheet);
        assert!(metrics.rows < 100);
        assert!(metrics.columns < 100);
    }

    #[test]
    fn zoom_is_clamped_and_keeps_active_cell_visible() {
        let mut sheet = Sheet::new();
        sheet.set_active_cell(CellPosition::new(100, 100));
        let mut controller = RendererController::new(&sheet);
        controller.resize(&sheet, 640.0, 480.0, 1.0);
        assert!(controller.set_zoom(&sheet, 9.0));
        assert_eq!(controller.zoom(), 2.0);
        assert!(controller.visible_cell_rect(sheet.active_cell()).is_some());
    }

    #[test]
    fn zero_sized_viewport_builds_an_empty_safe_frame() {
        let sheet = Sheet::new();
        let mut controller = RendererController::new(&sheet);
        controller.resize(&sheet, 0.0, 0.0, 2.0);
        let frame = controller.build_frame(&sheet, None);
        assert!(frame.vertices.is_empty());
        assert!(frame.text.is_empty());
    }

    #[test]
    fn dpi_changes_do_not_change_logical_visible_region() {
        let sheet = Sheet::new();
        let mut controller = RendererController::new(&sheet);
        controller.resize(&sheet, 800.0, 600.0, 1.0);
        let first = controller.metrics().region;
        controller.resize(&sheet, 800.0, 600.0, 2.0);
        assert_eq!(controller.metrics().region, first);
    }

    #[test]
    fn scroll_start_state_tracks_panning_and_a1_clamping() {
        let sheet = Sheet::new();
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
    fn owned_frame_generations_increase_monotonically() {
        let sheet = Sheet::new();
        let mut controller = RendererController::new(&sheet);
        controller.resize(&sheet, 320.0, 200.0, 1.0);
        let first = controller.build_frame(&sheet, None);
        let second = controller.build_frame(&sheet, None);
        assert!(second.generation > first.generation);
    }

    #[test]
    fn zoom_keeps_the_visible_active_cell_anchored() {
        let mut sheet = Sheet::new();
        sheet.set_active_cell(CellPosition::new(3, 2));
        let mut controller = RendererController::new(&sheet);
        controller.resize(&sheet, 800.0, 600.0, 1.0);
        let before = controller.visible_cell_rect(sheet.active_cell()).unwrap();
        controller.set_zoom(&sheet, 1.5);
        let after = controller.visible_cell_rect(sheet.active_cell()).unwrap();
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
