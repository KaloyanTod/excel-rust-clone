//! Infinite-sheet viewport geometry and custom `egui-wgpu` rendering.
//!
//! The crate never creates a window, surface, adapter, device, or queue. The
//! desktop shell supplies eframe's existing wgpu state, while each callback
//! receives an owned snapshot of only the visible spreadsheet data.

#![forbid(unsafe_code)]

mod controller;
mod error;
pub mod geometry;
mod grid;
mod text;

use std::{
    sync::{Arc, mpsc::Sender},
    time::Instant,
};

use egui::PaintCallbackInfo;
use egui_wgpu::{CallbackResources, CallbackTrait, RenderState, ScreenDescriptor, wgpu};
use spreadsheet_core::{CellPosition, CellValue, SheetView};

pub use controller::{FrameMetrics, RendererController};
pub use error::RenderError;
pub use geometry::{
    AxisCellLayout, ColumnLabelError, ResizeHandle, Viewport, ViewportOrigin, VisibleLayout,
    column_label,
};

use crate::{
    geometry::{Rect, grid_body_rect},
    grid::{GridRenderer, Vertex},
    text::{SpreadsheetText, TextItem, TextRenderScale},
};

const HEADER_TEXT_COLOR: [u8; 3] = [54, 60, 70];
const CELL_TEXT_COLOR: [u8; 3] = [28, 32, 38];

/// Fully owned cache-only snapshot consumed by one paint callback.
#[derive(Debug)]
pub struct PreparedRenderFrame {
    /// Monotonic identifier useful in traces.
    pub generation: u64,
    logical_width: f32,
    logical_height: f32,
    pixels_per_point: f32,
    spreadsheet_zoom: f32,
    vertices: Vec<Vertex>,
    text: Vec<TextItem>,
}

/// Persistent GPU state stored in egui-wgpu's callback resource map.
struct SpreadsheetGpuRenderer {
    grid: GridRenderer,
    text: SpreadsheetText,
    prepared_generation: u64,
}

impl SpreadsheetGpuRenderer {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        Self {
            grid: GridRenderer::new(device, format),
            text: SpreadsheetText::new(device, queue, format),
            prepared_generation: 0,
        }
    }

    fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &PreparedRenderFrame,
    ) -> Result<(), RenderError> {
        self.grid.prepare(device, queue, &frame.vertices);
        let width = (frame.logical_width * frame.pixels_per_point)
            .round()
            .max(1.0) as u32;
        let height = (frame.logical_height * frame.pixels_per_point)
            .round()
            .max(1.0) as u32;
        self.text.prepare(
            device,
            queue,
            TextRenderScale {
                physical_width: width,
                physical_height: height,
                pixels_per_point: frame.pixels_per_point,
                spreadsheet_zoom: frame.spreadsheet_zoom,
            },
            &frame.text,
        )?;
        self.text.trim();
        self.prepared_generation = frame.generation;
        Ok(())
    }

    fn paint(&self, pass: &mut wgpu::RenderPass<'static>) -> Result<(), RenderError> {
        self.grid.render(pass);
        self.text.render(pass)
    }
}

/// Registers persistent spreadsheet GPU resources using eframe's existing device and queue.
pub fn install_callback_renderer(render_state: &RenderState) {
    let mut renderer = render_state.renderer.write();
    renderer
        .callback_resources
        .insert(SpreadsheetGpuRenderer::new(
            &render_state.device,
            &render_state.queue,
            render_state.target_format,
        ));
}

/// One egui-wgpu callback that carries a frame snapshot and never touches storage.
pub struct SpreadsheetPaintCallback {
    frame: Arc<PreparedRenderFrame>,
    errors: Sender<RenderError>,
    repaint: egui::Context,
}

impl SpreadsheetPaintCallback {
    #[must_use]
    pub fn new(
        frame: Arc<PreparedRenderFrame>,
        errors: Sender<RenderError>,
        repaint: egui::Context,
    ) -> Self {
        Self {
            frame,
            errors,
            repaint,
        }
    }

    fn report(&self, error: RenderError) {
        if self.errors.send(error).is_ok() {
            self.repaint.request_repaint();
        }
    }
}

impl CallbackTrait for SpreadsheetPaintCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen: &ScreenDescriptor,
        _encoder: &mut wgpu::CommandEncoder,
        resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(renderer) = resources.get_mut::<SpreadsheetGpuRenderer>() else {
            self.report(RenderError::MissingCallbackResources);
            return Vec::new();
        };
        let started = Instant::now();
        if let Err(error) = renderer.prepare(device, queue, &self.frame) {
            self.report(error);
        } else {
            tracing::trace!(
                generation = self.frame.generation,
                prepare_time_ms = started.elapsed().as_secs_f64() * 1000.0,
                "prepared spreadsheet callback GPU resources"
            );
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: PaintCallbackInfo,
        pass: &mut wgpu::RenderPass<'static>,
        resources: &CallbackResources,
    ) {
        let Some(renderer) = resources.get::<SpreadsheetGpuRenderer>() else {
            self.report(RenderError::MissingCallbackResources);
            return;
        };
        if renderer.prepared_generation == self.frame.generation
            && let Err(error) = renderer.paint(pass)
        {
            self.report(error);
        }
    }
}

fn prepare_text_items(
    sheet: &dyn SheetView,
    viewport: &Viewport,
    layout: &VisibleLayout,
    editing_cell: Option<CellPosition>,
) -> Vec<TextItem> {
    let body = grid_body_rect(viewport);
    let column_header_clip = Rect {
        x: body.x,
        y: 0.0,
        width: body.width,
        height: body.y,
    };
    let row_header_clip = Rect {
        x: 0.0,
        y: body.y,
        width: body.x,
        height: body.height,
    };
    let mut items = Vec::new();

    for column in &layout.columns {
        let rect = Rect {
            x: column.screen_start,
            y: 0.0,
            width: column.size,
            height: body.y,
        };
        if let Some(clip) = rect.intersection(column_header_clip)
            && let Ok(label) = column_label(column.index)
        {
            items.push(TextItem {
                text: label,
                rect,
                clip,
                color: HEADER_TEXT_COLOR,
                zoom_with_sheet: false,
            });
        }
    }
    for row in &layout.rows {
        let rect = Rect {
            x: 0.0,
            y: row.screen_start,
            width: body.x,
            height: row.size,
        };
        if let Some(clip) = rect.intersection(row_header_clip)
            && let Some(label) = row.index.checked_add(1).map(|index| index.to_string())
        {
            items.push(TextItem {
                text: label,
                rect,
                clip,
                color: HEADER_TEXT_COLOR,
                zoom_with_sheet: false,
            });
        }
    }
    for row in &layout.rows {
        for column in &layout.columns {
            let position = CellPosition::new(row.index, column.index);
            if Some(position) == editing_cell {
                continue;
            }
            let rect = Rect {
                x: column.screen_start,
                y: row.screen_start,
                width: column.size,
                height: row.size,
            };
            let Some(clip) = rect.intersection(body) else {
                continue;
            };
            let Some(text) = cell_text(sheet, position) else {
                continue;
            };
            if !text.is_empty() {
                items.push(TextItem {
                    text,
                    rect,
                    clip,
                    color: CELL_TEXT_COLOR,
                    zoom_with_sheet: true,
                });
            }
        }
    }
    items
}

fn cell_text(sheet: &dyn SheetView, position: CellPosition) -> Option<String> {
    match &sheet.cell(position)?.value {
        CellValue::Text(text) => Some(text.clone()),
        CellValue::Number(number) => Some(number.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell as Counter, collections::HashMap};

    use spreadsheet_core::{Cell, CellPosition, CellValue, SheetView};

    use super::{Viewport, ViewportOrigin, prepare_text_items};
    use crate::geometry::visible_layout;

    struct CountingSheet {
        cells: HashMap<CellPosition, Cell>,
        dimensions: Counter<usize>,
    }

    impl SheetView for CountingSheet {
        fn cell(&self, position: CellPosition) -> Option<&Cell> {
            self.cells.get(&position)
        }
        fn active_cell(&self) -> CellPosition {
            CellPosition::new(0, 0)
        }
        fn row_height(&self, _: u64) -> f32 {
            self.dimensions.set(self.dimensions.get() + 1);
            20.0
        }
        fn column_width(&self, _: u64) -> f32 {
            self.dimensions.set(self.dimensions.get() + 1);
            100.0
        }
    }

    #[test]
    fn text_snapshot_reads_only_prepared_visible_cells() {
        let visible = CellPosition::new(0, 0);
        let hidden = CellPosition::new(50_000, 50_000);
        let sheet = CountingSheet {
            cells: HashMap::from([
                (visible, Cell::new(CellValue::Text("visible".into()))),
                (hidden, Cell::new(CellValue::Text("hidden".into()))),
            ]),
            dimensions: Counter::new(0),
        };
        let viewport = Viewport {
            origin: ViewportOrigin::default(),
            width: 320.0,
            height: 160.0,
            scale_factor: 1.0,
        };
        let layout = visible_layout(&sheet, &viewport);
        sheet.dimensions.set(0);
        let items = prepare_text_items(&sheet, &viewport, &layout, None);
        assert_eq!(sheet.dimensions.get(), 0);
        assert!(items.iter().any(|item| item.text == "visible"));
        assert!(!items.iter().any(|item| item.text == "hidden"));
    }

    #[test]
    fn edited_cell_text_is_suppressed_from_gpu_snapshot() {
        let active = CellPosition::new(0, 0);
        let sheet = CountingSheet {
            cells: HashMap::from([(
                active,
                Cell::new(CellValue::Text("edited elsewhere".into())),
            )]),
            dimensions: Counter::new(0),
        };
        let viewport = Viewport {
            origin: ViewportOrigin::default(),
            width: 320.0,
            height: 160.0,
            scale_factor: 1.0,
        };
        let layout = visible_layout(&sheet, &viewport);
        let items = prepare_text_items(&sheet, &viewport, &layout, Some(active));
        assert!(!items.iter().any(|item| item.text == "edited elsewhere"));
    }
}
