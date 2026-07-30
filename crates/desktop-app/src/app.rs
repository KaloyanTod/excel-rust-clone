use std::{borrow::Cow, sync::Arc};

use spreadsheet_core::{CellPosition, Sheet};
use spreadsheet_renderer::{
    RenderError, SpreadsheetRenderer, Viewport,
    geometry::{cell_to_screen_rect, clamp_viewport_scroll, grid_body_rect, hit_test_cell},
};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalPosition, LogicalSize, PhysicalSize},
    event::{ElementState, Ime, MouseButton, WindowEvent},
    event_loop::ActiveEventLoop,
    keyboard::ModifiersState,
    window::{Window, WindowId},
};

use crate::input::{EditorState, KeyAction, interpret_key_event, logical_scroll_delta};

const INITIAL_WINDOW_WIDTH: f64 = 1100.0;
const INITIAL_WINDOW_HEIGHT: f64 = 720.0;
const WHEEL_LINE_PIXELS: f32 = 48.0;

/// `winit` application handler that creates and owns the spreadsheet window.
#[derive(Default)]
pub struct DesktopApplication {
    state: Option<AppState>,
}

impl ApplicationHandler for DesktopApplication {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(state) = &self.state {
            state.window.request_redraw();
            return;
        }

        let attributes = Window::default_attributes()
            .with_title("Spreadsheet — Rust + wgpu")
            .with_inner_size(LogicalSize::new(
                INITIAL_WINDOW_WIDTH,
                INITIAL_WINDOW_HEIGHT,
            ))
            .with_min_inner_size(LogicalSize::new(480.0, 320.0));
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                tracing::error!(%error, "failed to create the application window");
                event_loop.exit();
                return;
            }
        };

        match pollster::block_on(AppState::new(window)) {
            Ok(state) => {
                state.window.request_redraw();
                self.state = Some(state);
            }
            Err(error) => {
                tracing::error!(%error, "failed to initialize spreadsheet rendering");
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(state) = &mut self.state else {
            return;
        };
        if state.window.id() != window_id {
            return;
        }
        state.handle_window_event(event_loop, event);
    }
}

struct AppState {
    sheet: Sheet,
    renderer: SpreadsheetRenderer,
    viewport: Viewport,
    cursor: CursorPosition,
    modifiers: ModifiersState,
    editor: EditorState,
    // Keep the window last so all GPU surface owners are dropped first.
    window: Arc<Window>,
}

impl AppState {
    async fn new(window: Arc<Window>) -> Result<Self, RenderError> {
        let renderer = SpreadsheetRenderer::new(window.clone()).await?;
        let mut sheet = Sheet::new();
        populate_demonstration_data(&mut sheet);

        let size = window.inner_size();
        let scale_factor = usable_scale_factor(window.scale_factor());
        let viewport = viewport_for_size(size, scale_factor);

        let state = Self {
            sheet,
            renderer,
            viewport,
            cursor: CursorPosition::default(),
            modifiers: ModifiersState::default(),
            editor: EditorState::new(),
            window,
        };
        state.window.set_ime_allowed(true);
        state.update_ime_cursor_area();
        Ok(state)
    }

    fn handle_window_event(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => self.resize(size, self.window.scale_factor()),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.resize(self.window.inner_size(), scale_factor);
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = CursorPosition {
                    physical_x: position.x,
                    physical_y: position.y,
                };
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => self.select_cell_at_cursor(),
            WindowEvent::MouseWheel { delta, .. } => self.scroll(delta),
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => self.handle_key_event(&event),
            WindowEvent::Ime(ime) => self.handle_ime(ime),
            WindowEvent::Occluded(false) => self.window.request_redraw(),
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            _ => {}
        }
    }

    fn resize(&mut self, size: PhysicalSize<u32>, scale_factor: f64) {
        let scale_factor = usable_scale_factor(scale_factor);
        self.renderer.resize(size.width, size.height);
        self.viewport.width = (f64::from(size.width) / scale_factor) as f32;
        self.viewport.height = (f64::from(size.height) / scale_factor) as f32;
        self.viewport.scale_factor = scale_factor;
        clamp_viewport_scroll(&self.sheet, &mut self.viewport);
        self.update_ime_cursor_area();
        self.window.request_redraw();
    }

    fn select_cell_at_cursor(&mut self) {
        let logical_x = (self.cursor.physical_x / self.viewport.scale_factor) as f32;
        let logical_y = (self.cursor.physical_y / self.viewport.scale_factor) as f32;
        let Some(position) = hit_test_cell(&self.sheet, logical_x, logical_y, &self.viewport)
        else {
            return;
        };

        let _ = self.editor.commit(&mut self.sheet, false);
        self.sheet.set_active_cell(position);
        self.update_ime_cursor_area();
        self.window.request_redraw();
    }

    fn scroll(&mut self, delta: winit::event::MouseScrollDelta) {
        let delta = logical_scroll_delta(
            delta,
            self.modifiers.shift_key(),
            self.viewport.scale_factor,
            WHEEL_LINE_PIXELS,
        );
        self.viewport.scroll_x -= f64::from(delta.x);
        self.viewport.scroll_y -= f64::from(delta.y);
        clamp_viewport_scroll(&self.sheet, &mut self.viewport);
        self.update_ime_cursor_area();
        self.window.request_redraw();
    }

    fn handle_key_event(&mut self, event: &winit::event::KeyEvent) {
        let Some(action) = interpret_key_event(event) else {
            return;
        };

        match action {
            KeyAction::Move {
                row_delta,
                column_delta,
            } if !self.editor.is_editing() => {
                self.sheet.move_active_cell(row_delta, column_delta);
                self.ensure_active_cell_visible();
            }
            KeyAction::Enter => {
                if self.editor.is_editing() {
                    let _ = self.editor.commit(&mut self.sheet, true);
                    self.ensure_active_cell_visible();
                } else {
                    self.editor.begin_from_sheet(&self.sheet);
                    self.begin_ime();
                }
            }
            KeyAction::Backspace if self.editor.is_editing() => {
                let _ = self.editor.backspace();
            }
            KeyAction::Escape if self.editor.is_editing() => {
                self.editor.cancel();
            }
            KeyAction::Text(text) if !self.shortcut_modifier_held() => {
                if self.editor.is_editing() {
                    let _ = self.editor.append_committed_text(&text);
                } else if self.editor.begin_replacement(&text) {
                    self.begin_ime();
                }
            }
            _ => return,
        }

        self.update_ime_cursor_area();
        self.window.request_redraw();
    }

    fn handle_ime(&mut self, ime: Ime) {
        let changed = match ime {
            Ime::Preedit(text, _) if self.editor.is_editing() => {
                let canceled = text.is_empty() && self.editor.cancel_transient_ime_replacement();
                if !canceled {
                    self.editor.set_preedit(&text);
                }
                true
            }
            Ime::Preedit(text, _) if !text.is_empty() => {
                let began = self.editor.begin_ime_replacement(&text);
                if began {
                    self.begin_ime();
                }
                began
            }
            Ime::Commit(text) if self.editor.is_editing() => self.editor.append_ime_commit(&text),
            Ime::Commit(text) => {
                let began = self.editor.begin_replacement(&text);
                if began {
                    self.begin_ime();
                }
                began
            }
            Ime::Disabled => {
                let canceled = self.editor.cancel_transient_ime_replacement();
                if !canceled {
                    self.editor.clear_preedit();
                }
                canceled || self.editor.is_editing()
            }
            Ime::Enabled | Ime::Preedit(_, _) => false,
        };

        if changed {
            self.window.request_redraw();
        }
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        let editor_text = if self.editor.is_editing() {
            if self.editor.preedit().is_empty() {
                Some(Cow::Borrowed(self.editor.buffer()))
            } else {
                Some(Cow::Owned(format!(
                    "{}{}",
                    self.editor.buffer(),
                    self.editor.preedit()
                )))
            }
        } else {
            None
        };

        match self
            .renderer
            .render(&self.sheet, &self.viewport, editor_text.as_deref())
        {
            Ok(()) => {}
            Err(error) if error.is_out_of_memory() => {
                tracing::error!(%error, "unrecoverable renderer failure");
                event_loop.exit();
            }
            Err(RenderError::SurfaceOccluded) => {}
            Err(error) if error.is_recoverable() => {
                tracing::warn!(%error, "recovering from a temporary surface state");
                self.window.request_redraw();
            }
            Err(error) => {
                tracing::error!(%error, "unrecoverable renderer failure");
                event_loop.exit();
            }
        }
    }

    fn begin_ime(&self) {
        self.update_ime_cursor_area();
    }

    fn update_ime_cursor_area(&self) {
        let body = grid_body_rect(&self.viewport);
        let active = self.sheet.active_cell();
        if let Some(rect) = cell_to_screen_rect(&self.sheet, active, &self.viewport)
            .and_then(|rect| rect.intersection(body))
        {
            self.window.set_ime_cursor_area(
                LogicalPosition::new(f64::from(rect.x), f64::from(rect.y)),
                LogicalSize::new(
                    f64::from(rect.width.max(1.0)),
                    f64::from(rect.height.max(1.0)),
                ),
            );
        } else {
            self.window.set_ime_cursor_area(
                LogicalPosition::new(f64::from(body.x), f64::from(body.y)),
                LogicalSize::new(1.0, 1.0),
            );
        }
    }

    fn ensure_active_cell_visible(&mut self) {
        let body = grid_body_rect(&self.viewport);
        let active = self.sheet.active_cell();
        let left = self.sheet.column_offset(active.column);
        let right = left + f64::from(self.sheet.column_width(active.column));
        let top = self.sheet.row_offset(active.row);
        let bottom = top + f64::from(self.sheet.row_height(active.row));

        if left < self.viewport.scroll_x {
            self.viewport.scroll_x = left;
        } else if right > self.viewport.scroll_x + f64::from(body.width) {
            self.viewport.scroll_x = right - f64::from(body.width);
        }
        if top < self.viewport.scroll_y {
            self.viewport.scroll_y = top;
        } else if bottom > self.viewport.scroll_y + f64::from(body.height) {
            self.viewport.scroll_y = bottom - f64::from(body.height);
        }
        clamp_viewport_scroll(&self.sheet, &mut self.viewport);
    }

    fn shortcut_modifier_held(&self) -> bool {
        blocks_printable_text(self.modifiers)
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct CursorPosition {
    physical_x: f64,
    physical_y: f64,
}

fn populate_demonstration_data(sheet: &mut Sheet) {
    sheet.commit_input(CellPosition::new(0, 0), "Spreadsheet Renderer");
    sheet.commit_input(CellPosition::new(1, 0), "123.45");
    sheet.commit_input(CellPosition::new(1, 1), "Editable");
    sheet.commit_input(CellPosition::new(3, 2), "Rust + wgpu");
}

fn viewport_for_size(size: PhysicalSize<u32>, scale_factor: f64) -> Viewport {
    Viewport {
        scroll_x: 0.0,
        scroll_y: 0.0,
        width: (f64::from(size.width) / scale_factor) as f32,
        height: (f64::from(size.height) / scale_factor) as f32,
        scale_factor,
    }
}

fn usable_scale_factor(scale_factor: f64) -> f64 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    }
}

fn blocks_printable_text(modifiers: ModifiersState) -> bool {
    // AltGr is reported as Control+Alt on common layouts. Allow that
    // combination (and Option/Alt-produced text) while still suppressing
    // ordinary Control and platform-command shortcuts.
    modifiers.super_key() || (modifiers.control_key() && !modifiers.alt_key())
}

#[cfg(test)]
mod tests {
    use winit::keyboard::ModifiersState;

    use super::blocks_printable_text;

    #[test]
    fn command_modifiers_block_printable_text() {
        assert!(blocks_printable_text(ModifiersState::CONTROL));
        assert!(blocks_printable_text(ModifiersState::SUPER));
    }

    #[test]
    fn altgr_and_option_text_remain_available() {
        assert!(!blocks_printable_text(ModifiersState::ALT));
        assert!(!blocks_printable_text(
            ModifiersState::CONTROL | ModifiersState::ALT
        ));
    }
}
