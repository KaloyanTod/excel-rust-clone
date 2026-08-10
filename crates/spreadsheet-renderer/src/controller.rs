use std::sync::Arc;

use spreadsheet_core::{CellPosition, CellRegion, SheetView};
use winit::window::Window;

use crate::{
    EditorRenderState, RenderError, SpreadsheetRenderer,
    geometry::{
        Rect, ResizeHandle, Viewport, ViewportOrigin, VisibleLayout, ensure_cell_visible,
        grid_body_rect, hit_test_cell, hit_test_resize_handle, normalize_viewport_origin,
        pan_viewport, visible_cell_rect, visible_layout,
    },
};

/// Read-only visible geometry needed for frame preparation and tracing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameMetrics {
    /// Half-open sheet region covered by the prepared visible layout.
    pub region: CellRegion,
    /// Number of prepared visible and overscan rows.
    pub rows: usize,
    /// Number of prepared visible and overscan columns.
    pub columns: usize,
}

/// Tells the application whether drawing completed or needs another attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameOutcome {
    /// Drawing completed, drawing is inactive for a zero-sized viewport, or
    /// the surface is occluded and should wait for a visibility event instead
    /// of entering a redraw loop.
    Complete,
    /// A temporary surface condition requires another redraw attempt.
    Retry,
}

/// Application-facing facade for spreadsheet rendering and viewport geometry.
///
/// The controller preserves these invariants after every public operation:
///
/// - the prepared layout matches the viewport and the most recently supplied
///   [`SheetView`] geometry;
/// - the viewport scale factor is finite and greater than zero;
/// - logical viewport dimensions match the last physical size and sanitized
///   scale factor supplied by the application;
/// - the raw GPU renderer and presentation surface remain private to this
///   crate;
/// - drawing performs no storage, compression, codec, or blocking work;
/// - the sheet is borrowed as `dyn SheetView` and is never stored or owned;
/// - workbook mutation, shutdown policy, and redraw scheduling remain the
///   application's responsibility.
pub struct RendererController {
    renderer: SpreadsheetRenderer,
    viewport: Viewport,
    layout: VisibleLayout,
}

impl RendererController {
    /// Creates GPU state and prepares an initial layout for `window` and
    /// `sheet`.
    ///
    /// # Errors
    ///
    /// Returns [`RenderError`] when no compatible graphics adapter, device,
    /// surface, or surface configuration can be created.
    pub async fn new(window: Arc<Window>, sheet: &dyn SheetView) -> Result<Self, RenderError> {
        let size = window.inner_size();
        let scale_factor = usable_scale_factor(window.scale_factor());
        let viewport = Viewport {
            origin: ViewportOrigin::default(),
            width: (f64::from(size.width) / scale_factor) as f32,
            height: (f64::from(size.height) / scale_factor) as f32,
            scale_factor,
        };
        let layout = visible_layout(sheet, &viewport);
        let renderer = SpreadsheetRenderer::new(window).await?;

        Ok(Self {
            renderer,
            viewport,
            layout,
        })
    }

    /// Updates the physical surface and logical viewport together.
    ///
    /// A zero width or height suspends drawing until a later non-zero resize.
    /// The return value is `true` when the size, scale, origin, or visible
    /// region changed.
    pub fn resize(
        &mut self,
        sheet: &dyn SheetView,
        physical_width: u32,
        physical_height: u32,
        scale_factor: f64,
    ) -> bool {
        let scale_factor = usable_scale_factor(scale_factor);
        let previous_viewport = self.viewport;
        let previous_region = self.layout.region;

        self.renderer.resize(physical_width, physical_height);
        self.viewport.width = (f64::from(physical_width) / scale_factor) as f32;
        self.viewport.height = (f64::from(physical_height) / scale_factor) as f32;
        self.viewport.scale_factor = scale_factor;
        let _ = normalize_viewport_origin(sheet, &mut self.viewport);
        self.refresh_layout(sheet);

        self.viewport != previous_viewport || self.layout.region != previous_region
    }

    /// Pans by logical pixels and refreshes the layout when the origin changes.
    ///
    /// Returns whether the viewport origin changed.
    pub fn pan_by(&mut self, sheet: &dyn SheetView, delta_x: f64, delta_y: f64) -> bool {
        let changed = pan_viewport(sheet, &mut self.viewport, delta_x, delta_y);
        if changed {
            self.refresh_layout(sheet);
        }
        changed
    }

    /// Makes `position` fully visible where possible and refreshes the layout
    /// when the viewport changes.
    ///
    /// Returns whether the viewport changed.
    pub fn ensure_cell_visible(&mut self, sheet: &dyn SheetView, position: CellPosition) -> bool {
        let changed = ensure_cell_visible(sheet, &mut self.viewport, &self.layout, position);
        if changed {
            self.refresh_layout(sheet);
        }
        changed
    }

    /// Re-normalizes the origin and rebuilds layout after sheet dimensions
    /// change.
    ///
    /// Call this immediately after a successful row-height or column-width
    /// mutation. The return value reports whether the origin or visible region
    /// changed; layout is rebuilt even when it returns `false`.
    pub fn sheet_geometry_changed(&mut self, sheet: &dyn SheetView) -> bool {
        let previous_origin = self.viewport.origin;
        let previous_region = self.layout.region;

        let _ = normalize_viewport_origin(sheet, &mut self.viewport);
        self.refresh_layout(sheet);

        self.viewport.origin != previous_origin || self.layout.region != previous_region
    }

    /// Rebuilds layout at the start of a frame and returns the geometry needed
    /// for storage planning and tracing.
    pub fn prepare_frame(&mut self, sheet: &dyn SheetView) -> FrameMetrics {
        self.refresh_layout(sheet);
        self.metrics()
    }

    /// Draws `sheet` and an optional in-cell editor using the internally
    /// matched viewport and layout.
    ///
    /// Surface occlusion is reported as [`FrameOutcome::Complete`] so the
    /// application can wait for a visibility event. Temporary surface loss,
    /// timeout, and outdated configuration are reported as
    /// [`FrameOutcome::Retry`].
    ///
    /// # Errors
    ///
    /// Returns fatal initialization, validation, device, text, unsupported
    /// surface, and out-of-memory failures for application-level shutdown
    /// policy.
    pub fn draw<'a>(
        &mut self,
        sheet: &'a dyn SheetView,
        editor: Option<EditorRenderState<'a>>,
    ) -> Result<FrameOutcome, RenderError> {
        match self
            .renderer
            .render(sheet, &self.viewport, &self.layout, editor)
        {
            Ok(()) => Ok(FrameOutcome::Complete),
            Err(error) => classify_render_error(error),
        }
    }

    /// Returns the cell at a logical viewport coordinate.
    #[must_use]
    pub fn hit_test_cell(&self, logical_x: f32, logical_y: f32) -> Option<CellPosition> {
        hit_test_cell(&self.layout, logical_x, logical_y, &self.viewport)
    }

    /// Returns the resize handle at a logical viewport coordinate.
    #[must_use]
    pub fn hit_test_resize_handle(&self, logical_x: f32, logical_y: f32) -> Option<ResizeHandle> {
        hit_test_resize_handle(&self.layout, logical_x, logical_y, &self.viewport)
    }

    /// Returns the visible portion of `position` in logical viewport
    /// coordinates.
    #[must_use]
    pub fn visible_cell_rect(&self, position: CellPosition) -> Option<Rect> {
        visible_cell_rect(&self.layout, position, &self.viewport)
    }

    /// Returns the drawable grid body in logical viewport coordinates.
    #[must_use]
    pub fn grid_body_rect(&self) -> Rect {
        grid_body_rect(&self.viewport)
    }

    /// Converts physical window coordinates to logical viewport coordinates.
    #[must_use]
    pub fn physical_to_logical(&self, physical_x: f64, physical_y: f64) -> (f32, f32) {
        physical_to_logical_coordinates(physical_x, physical_y, self.viewport.scale_factor)
    }

    /// Returns the sanitized number of physical pixels per logical pixel.
    #[must_use]
    pub fn scale_factor(&self) -> f64 {
        self.viewport.scale_factor
    }

    /// Returns whether the logical viewport has a non-zero drawable area.
    #[must_use]
    pub fn is_drawable(&self) -> bool {
        self.viewport.width > 0.0 && self.viewport.height > 0.0
    }

    /// Returns the currently prepared visible geometry metrics.
    #[must_use]
    pub fn metrics(&self) -> FrameMetrics {
        FrameMetrics {
            region: self.layout.region,
            rows: self.layout.rows.len(),
            columns: self.layout.columns.len(),
        }
    }

    fn refresh_layout(&mut self, sheet: &dyn SheetView) {
        self.layout = visible_layout(sheet, &self.viewport);
    }
}

fn usable_scale_factor(scale_factor: f64) -> f64 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    }
}

fn physical_to_logical_coordinates(
    physical_x: f64,
    physical_y: f64,
    scale_factor: f64,
) -> (f32, f32) {
    let scale_factor = usable_scale_factor(scale_factor);
    (
        (physical_x / scale_factor) as f32,
        (physical_y / scale_factor) as f32,
    )
}

fn classify_render_error(error: RenderError) -> Result<FrameOutcome, RenderError> {
    match error {
        RenderError::SurfaceOccluded => Ok(FrameOutcome::Complete),
        error if error.is_recoverable() => Ok(FrameOutcome::Retry),
        error => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FrameOutcome, classify_render_error, physical_to_logical_coordinates, usable_scale_factor,
    };
    use crate::RenderError;

    #[test]
    fn scale_factor_accepts_finite_positive_values() {
        for scale_factor in [f64::MIN_POSITIVE, 0.5, 1.0, 2.0, f64::MAX] {
            assert_eq!(usable_scale_factor(scale_factor), scale_factor);
        }
    }

    #[test]
    fn scale_factor_maps_invalid_values_to_one() {
        for scale_factor in [0.0, -0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(usable_scale_factor(scale_factor), 1.0);
        }
    }

    #[test]
    fn physical_to_logical_conversion_uses_a_sanitized_factor() {
        assert_eq!(
            physical_to_logical_coordinates(24.0, 10.0, 2.0),
            (12.0, 5.0)
        );
        assert_eq!(
            physical_to_logical_coordinates(24.0, 10.0, f64::NAN),
            (24.0, 10.0)
        );
    }

    #[test]
    fn temporary_surface_errors_request_retry() {
        for error in [
            RenderError::SurfaceTimeout,
            RenderError::SurfaceOutdated,
            RenderError::SurfaceLost,
        ] {
            assert_eq!(
                classify_render_error(error).expect("temporary error is classified"),
                FrameOutcome::Retry
            );
        }
    }

    #[test]
    fn occluded_surface_completes_without_retry() {
        assert_eq!(
            classify_render_error(RenderError::SurfaceOccluded).expect("occlusion is classified"),
            FrameOutcome::Complete
        );
    }

    #[test]
    fn fatal_render_error_remains_an_error() {
        assert!(matches!(
            classify_render_error(RenderError::OutOfMemory),
            Err(RenderError::OutOfMemory)
        ));
    }
}
