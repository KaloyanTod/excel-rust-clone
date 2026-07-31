//! GPU rendering and viewport geometry for the spreadsheet application.
//!
//! [`SpreadsheetRenderer`] owns GPU resources but never owns the sheet. The
//! pure [`geometry`] module is shared with the desktop input layer so rendered
//! cells and mouse hit testing follow exactly the same rules.

#![forbid(unsafe_code)]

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
};

use spreadsheet_core::{CellPosition, CellValue, SheetView};
use winit::window::Window;

pub use error::RenderError;
pub use geometry::{Viewport, column_label};

use crate::{
    geometry::{
        Rect, VisibleRange, cell_to_screen_rect, column_header_rect, grid_body_rect,
        row_header_rect, visible_range,
    },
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
pub struct SpreadsheetRenderer {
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
    pub async fn new(window: Arc<Window>) -> Result<Self, RenderError> {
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
    pub fn resize(&mut self, width: u32, height: u32) {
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
    /// `viewport` uses logical pixels; `editor`, when present, replaces the
    /// stored value drawn in the active cell and optionally draws its caret.
    ///
    /// # Errors
    ///
    /// Returns recoverable surface-state errors for Lost, Outdated, Timeout,
    /// and Occluded states. Device out-of-memory is reported explicitly so the
    /// application can exit cleanly.
    pub fn render<'a>(
        &mut self,
        sheet: &'a dyn SheetView,
        viewport: &Viewport,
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

        let visible = visible_range(sheet, viewport);
        let text_items = collect_text_items(sheet, viewport, visible, editor);
        let caret = self.text.prepare(
            &self.device,
            &self.queue,
            self.surface_config.width,
            self.surface_config.height,
            viewport.scale_factor,
            &text_items,
        )?;
        self.grid
            .prepare(&self.device, &self.queue, sheet, viewport, visible, caret);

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
            self.grid.render(&mut pass);
            self.text.render(&mut pass)?;
            self.grid.render_caret(&mut pass);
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
    visible: VisibleRange,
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

    for column in visible.columns.as_range() {
        if let Some(rect) = column_header_rect(sheet, column, viewport)
            && let Some(clip) = rect.intersection(column_header_clip)
        {
            items.push(TextItem::owned(
                column_label(column),
                rect,
                clip,
                HEADER_TEXT_COLOR,
            ));
        }
    }

    for row in visible.rows.as_range() {
        if let Some(rect) = row_header_rect(sheet, row, viewport)
            && let Some(clip) = rect.intersection(row_header_clip)
        {
            items.push(TextItem::owned(
                (u64::from(row) + 1).to_string(),
                rect,
                clip,
                HEADER_TEXT_COLOR,
            ));
        }
    }

    let active = sheet.active_cell();
    for row in visible.rows.as_range() {
        for column in visible.columns.as_range() {
            let position = CellPosition { row, column };
            let Some(rect) = cell_to_screen_rect(sheet, position, viewport) else {
                continue;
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
