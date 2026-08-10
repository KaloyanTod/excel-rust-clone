//! GPU rendering and viewport geometry for the spreadsheet application.
//!
//! [`RendererController`] owns GPU resources, viewport state, prepared visible
//! layout, hit testing, and surface retry classification, but never owns the
//! sheet. The pure [`geometry`] module remains available for stateless library
//! use. [`RendererController::draw`] consumes only a cache-ready [`SheetView`]
//! and never performs or waits for storage, database, compression, or codec
//! work.

#![forbid(unsafe_code)]

mod controller;
mod error;
pub mod geometry;
mod grid;
mod text;

use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Instant,
};

use spreadsheet_core::{CellPosition, CellValue, SheetView};
use winit::window::Window;

pub use controller::{FrameMetrics, FrameOutcome, RendererController};
pub use error::RenderError;
pub use geometry::{
    AxisCellLayout, ColumnLabelError, ResizeHandle, Viewport, ViewportOrigin, VisibleLayout,
    column_label,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderLayer {
    Grid,
    Text,
    Caret,
}

const RENDER_LAYER_ORDER: [RenderLayer; 3] =
    [RenderLayer::Grid, RenderLayer::Text, RenderLayer::Caret];

use crate::{
    geometry::{Rect, grid_body_rect},
    grid::GridRenderer,
    text::{SpreadsheetText, TextItem},
};

const DEVICE_OK: u8 = 0;
const DEVICE_VALIDATION: u8 = 1;
const DEVICE_INTERNAL: u8 = 2;
const DEVICE_LOST: u8 = 3;
const DEVICE_OUT_OF_MEMORY: u8 = 4;

const HEADER_TEXT_COLOR: [u8; 3] = [54, 60, 70];
const CELL_TEXT_COLOR: [u8; 3] = [28, 32, 38];

/// Text-editor overlay rendered in the active cell for one frame.
///
/// The caret index is a byte offset into `text`. Out-of-range offsets and
/// offsets inside a UTF-8 code point are clamped to the preceding valid
/// boundary. Spreadsheet editing is single-line in this milestone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorRenderState<'a> {
    /// Editor text that replaces the active cell's stored value.
    pub text: &'a str,
    /// Byte offset at which the caret is drawn.
    pub caret_byte_index: usize,
    /// Whether the caret is visible during this blink phase.
    pub caret_visible: bool,
}

impl<'a> EditorRenderState<'a> {
    /// Creates editor render state with an explicitly positioned caret.
    #[must_use]
    pub const fn new(text: &'a str, caret_byte_index: usize, caret_visible: bool) -> Self {
        Self {
            text,
            caret_byte_index,
            caret_visible,
        }
    }

    /// Creates editor render state with the caret after all editor text.
    #[must_use]
    pub const fn caret_at_end(text: &'a str, caret_visible: bool) -> Self {
        Self::new(text, text.len(), caret_visible)
    }
}

/// Custom GPU renderer for a sparse spreadsheet view.
///
/// The renderer retains its surface, pipelines, glyph atlas, and reusable GPU
/// buffers. Each frame contains geometry and text only for the viewport's
/// visible row and column ranges.
pub(crate) struct SpreadsheetRenderer {
    instance: wgpu::Instance,
    surface: wgpu::Surface<'static>,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface_config: wgpu::SurfaceConfiguration,
    surface_active: bool,
    device_status: Arc<AtomicU8>,
    grid: GridRenderer,
    text: SpreadsheetText,
    // Keep the window last so it outlives the presentation surface.
    window: Arc<Window>,
}

impl SpreadsheetRenderer {
    /// Creates a renderer and selects a graphics backend automatically.
    ///
    /// The window's owned display handle is supplied to `wgpu`, allowing the
    /// same code to select DX12 on Windows and an appropriate native backend
    /// on other platforms.
    ///
    /// # Errors
    ///
    /// Returns [`RenderError`] when no compatible adapter, device, or surface
    /// configuration can be created.
    pub(crate) async fn new(window: Arc<Window>) -> Result<Self, RenderError> {
        let size = window.inner_size();
        let instance_descriptor =
            wgpu::InstanceDescriptor::new_with_display_handle(Box::new(window.clone()));
        #[cfg(target_os = "windows")]
        let instance_descriptor = wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12,
            ..instance_descriptor
        };
        let instance = wgpu::Instance::new(instance_descriptor.with_env());
        let surface = instance.create_surface(window.clone())?;
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::from_env()
                    .unwrap_or(wgpu::PowerPreference::HighPerformance),
                compatible_surface: Some(&surface),
                ..wgpu::RequestAdapterOptions::default()
            })
            .await?;
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("spreadsheet graphics device"),
                ..wgpu::DeviceDescriptor::default()
            })
            .await?;

        let surface_config =
            surface_configuration(&surface, &adapter, size.width.max(1), size.height.max(1))?;

        let surface_active = size.width > 0 && size.height > 0;
        if surface_active {
            surface.configure(&device, &surface_config);
        }

        let device_status = Arc::new(AtomicU8::new(DEVICE_OK));
        device.on_uncaptured_error(Arc::new({
            let status = Arc::clone(&device_status);
            let wake_window = window.clone();
            move |error| {
                let code = match error {
                    wgpu::Error::OutOfMemory { .. } => DEVICE_OUT_OF_MEMORY,
                    wgpu::Error::Validation { .. } => DEVICE_VALIDATION,
                    wgpu::Error::Internal { .. } => DEVICE_INTERNAL,
                };
                let _ = status.fetch_max(code, Ordering::Relaxed);
                wake_window.request_redraw();
            }
        }));
        device.set_device_lost_callback({
            let status = Arc::clone(&device_status);
            let wake_window = window.clone();
            move |_reason, _message| {
                let _ = status.fetch_max(DEVICE_LOST, Ordering::Relaxed);
                wake_window.request_redraw();
            }
        });

        let grid = GridRenderer::new(&device, surface_config.format);
        let text = SpreadsheetText::new(&device, &queue, surface_config.format);

        Ok(Self {
            instance,
            surface,
            adapter,
            device,
            queue,
            surface_config,
            surface_active,
            device_status,
            grid,
            text,
            window,
        })
    }

    /// Reconfigures the surface for a physical-pixel window size.
    ///
    /// A zero-sized window suspends drawing until a later non-zero resize.
    pub(crate) fn resize(&mut self, width: u32, height: u32) {
        self.surface_active = width > 0 && height > 0;
        if !self.surface_active {
            return;
        }

        self.surface_config.width = width;
        self.surface_config.height = height;
        self.surface.configure(&self.device, &self.surface_config);
    }

    /// Draws the visible sheet and optional in-cell editor buffer.
    ///
    /// `viewport` uses logical pixels. `layout` must have been prepared from
    /// the same viewport and sheet before cache preparation. `editor`, when
    /// present, replaces the active cell's stored value and draws its caret.
    ///
    /// # Errors
    ///
    /// Returns recoverable surface-state errors for Lost, Outdated, Timeout,
    /// and Occluded states. Device out-of-memory is reported explicitly so the
    /// application can exit cleanly.
    pub(crate) fn render<'a>(
        &mut self,
        sheet: &'a dyn SheetView,
        viewport: &Viewport,
        layout: &VisibleLayout,
        editor: Option<EditorRenderState<'a>>,
    ) -> Result<(), RenderError> {
        if let Some(error) = self.take_device_error() {
            return Err(error);
        }
        if !self.surface_active || viewport.width <= 0.0 || viewport.height <= 0.0 {
            return Ok(());
        }

        let (frame, reconfigure_after_present) = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => (frame, false),
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => (frame, true),
            wgpu::CurrentSurfaceTexture::Timeout => return Err(RenderError::SurfaceTimeout),
            wgpu::CurrentSurfaceTexture::Occluded => return Err(RenderError::SurfaceOccluded),
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.reconfigure_surface();
                return Err(RenderError::SurfaceOutdated);
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                self.recreate_surface()?;
                return Err(RenderError::SurfaceLost);
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err(RenderError::SurfaceValidation);
            }
        };

        let prepare_started = Instant::now();
        let text_items = collect_text_items(sheet, viewport, layout, editor);
        let caret = self.text.prepare(
            &self.device,
            &self.queue,
            self.surface_config.width,
            self.surface_config.height,
            viewport.scale_factor,
            &text_items,
        )?;
        self.grid
            .prepare(&self.device, &self.queue, sheet, viewport, layout, caret);
        tracing::trace!(
            render_prepare_time_ms = prepare_started.elapsed().as_secs_f64() * 1000.0,
            layout_rows = layout.rows.len(),
            layout_columns = layout.columns.len(),
            text_items = text_items.len(),
            "prepared spreadsheet GPU frame"
        );

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("spreadsheet frame encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("spreadsheet render pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.94,
                            g: 0.95,
                            b: 0.97,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            for layer in RENDER_LAYER_ORDER {
                match layer {
                    RenderLayer::Grid => self.grid.render(&mut pass),
                    RenderLayer::Text => self.text.render(&mut pass)?,
                    RenderLayer::Caret => self.grid.render_caret(&mut pass),
                }
            }
        }

        self.queue.submit(Some(encoder.finish()));
        self.queue.present(frame);
        let _ = self.device.poll(wgpu::PollType::Poll);
        self.text.trim();
        if reconfigure_after_present {
            self.reconfigure_surface();
        }
        if let Some(error) = self.take_device_error() {
            return Err(error);
        }

        Ok(())
    }

    fn reconfigure_surface(&self) {
        if self.surface_active {
            self.surface.configure(&self.device, &self.surface_config);
        }
    }

    fn recreate_surface(&mut self) -> Result<(), RenderError> {
        let surface = self.instance.create_surface(self.window.clone())?;
        let size = self.window.inner_size();
        let surface_config = surface_configuration(
            &surface,
            &self.adapter,
            size.width.max(1),
            size.height.max(1),
        )?;
        if surface_config.format != self.surface_config.format {
            self.grid = GridRenderer::new(&self.device, surface_config.format);
            self.text = SpreadsheetText::new(&self.device, &self.queue, surface_config.format);
        }
        self.surface_active = size.width > 0 && size.height > 0;
        self.surface = surface;
        self.surface_config = surface_config;
        self.reconfigure_surface();
        Ok(())
    }

    fn take_device_error(&self) -> Option<RenderError> {
        match self.device_status.swap(DEVICE_OK, Ordering::Relaxed) {
            DEVICE_OK => None,
            DEVICE_VALIDATION => Some(RenderError::DeviceValidation),
            DEVICE_INTERNAL => Some(RenderError::DeviceInternal),
            DEVICE_LOST => Some(RenderError::DeviceLost),
            DEVICE_OUT_OF_MEMORY => Some(RenderError::OutOfMemory),
            _ => Some(RenderError::DeviceInternal),
        }
    }
}

fn surface_configuration(
    surface: &wgpu::Surface<'_>,
    adapter: &wgpu::Adapter,
    width: u32,
    height: u32,
) -> Result<wgpu::SurfaceConfiguration, RenderError> {
    let capabilities = surface.get_capabilities(adapter);
    let format = capabilities
        .formats
        .iter()
        .copied()
        .find(wgpu::TextureFormat::is_srgb)
        .or_else(|| capabilities.formats.first().copied())
        .ok_or(RenderError::UnsupportedSurface)?;
    let mut config = surface
        .get_default_config(adapter, width, height)
        .ok_or(RenderError::UnsupportedSurface)?;
    config.format = format;
    Ok(config)
}

fn collect_text_items<'a>(
    sheet: &'a dyn SheetView,
    viewport: &Viewport,
    layout: &VisibleLayout,
    editor: Option<EditorRenderState<'a>>,
) -> Vec<TextItem<'a>> {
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
            items.push(TextItem::owned(label, rect, clip, HEADER_TEXT_COLOR));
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
            items.push(TextItem::owned(label, rect, clip, HEADER_TEXT_COLOR));
        }
    }

    let active = sheet.active_cell();
    for row in &layout.rows {
        for column in &layout.columns {
            let position = CellPosition {
                row: row.index,
                column: column.index,
            };
            let rect = Rect {
                x: column.screen_start,
                y: row.screen_start,
                width: column.size,
                height: row.size,
            };
            let Some(clip) = rect.intersection(body) else {
                continue;
            };

            let (text, caret_byte_index) = if position == active {
                if let Some(editor) = editor {
                    (
                        Some(Cow::Borrowed(editor.text)),
                        editor.caret_visible.then_some(editor.caret_byte_index),
                    )
                } else {
                    (cell_text(sheet, position), None)
                }
            } else {
                (cell_text(sheet, position), None)
            };
            if let Some(text) = text
                && (!text.is_empty() || caret_byte_index.is_some())
            {
                items.push(TextItem {
                    text,
                    rect,
                    clip,
                    color: CELL_TEXT_COLOR,
                    caret_byte_index,
                });
            }
        }
    }

    items
}

fn cell_text(sheet: &dyn SheetView, position: CellPosition) -> Option<Cow<'_, str>> {
    match &sheet.cell(position)?.value {
        CellValue::Text(text) => Some(Cow::Borrowed(text)),
        CellValue::Number(number) => Some(Cow::Owned(number.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell as Counter, collections::HashMap};

    use spreadsheet_core::{Cell, CellPosition, CellValue, SheetView};

    use super::{RENDER_LAYER_ORDER, RenderLayer, Viewport, ViewportOrigin, collect_text_items};
    use crate::geometry::visible_layout;

    struct CountingSheet {
        cells: HashMap<CellPosition, Cell>,
        row_size_queries: Counter<usize>,
        column_size_queries: Counter<usize>,
    }

    impl SheetView for CountingSheet {
        fn cell(&self, position: CellPosition) -> Option<&Cell> {
            self.cells.get(&position)
        }

        fn active_cell(&self) -> CellPosition {
            CellPosition::new(0, 0)
        }

        fn row_height(&self, _row: u64) -> f32 {
            self.row_size_queries
                .set(self.row_size_queries.get().saturating_add(1));
            20.0
        }

        fn column_width(&self, _column: u64) -> f32 {
            self.column_size_queries
                .set(self.column_size_queries.get().saturating_add(1));
            100.0
        }
    }

    #[test]
    fn text_collection_consumes_prepared_layout_without_dimension_recomputation() {
        let visible_position = CellPosition::new(0, 0);
        let hidden_position = CellPosition::new(50_000, 50_000);
        let sheet = CountingSheet {
            cells: HashMap::from([
                (
                    visible_position,
                    Cell::new(CellValue::Text("visible".to_owned())),
                ),
                (
                    hidden_position,
                    Cell::new(CellValue::Text("hidden".to_owned())),
                ),
            ]),
            row_size_queries: Counter::new(0),
            column_size_queries: Counter::new(0),
        };
        let viewport = Viewport {
            origin: ViewportOrigin::default(),
            width: 320.0,
            height: 160.0,
            scale_factor: 1.0,
        };
        let layout = visible_layout(&sheet, &viewport);
        sheet.row_size_queries.set(0);
        sheet.column_size_queries.set(0);

        let items = collect_text_items(&sheet, &viewport, &layout, None);

        assert_eq!(sheet.row_size_queries.get(), 0);
        assert_eq!(sheet.column_size_queries.get(), 0);
        assert!(items.iter().any(|item| item.text == "visible"));
        assert!(!items.iter().any(|item| item.text == "hidden"));
    }

    #[test]
    fn visual_layer_order_keeps_text_between_grid_and_caret() {
        assert_eq!(
            RENDER_LAYER_ORDER,
            [RenderLayer::Grid, RenderLayer::Text, RenderLayer::Caret]
        );
    }
}
