use std::{borrow::Cow, path::PathBuf, sync::Arc, time::Instant};

use spreadsheet_core::{
    CacheConfig, CellAvailability, CellPosition, CellRegion, SheetError, SheetView, VirtualSheet,
};
use spreadsheet_renderer::{
    EditorRenderState, RenderError, SpreadsheetRenderer, Viewport,
    geometry::{
        ResizeHandle, ViewportOrigin, VisibleLayout, ensure_cell_visible, grid_body_rect,
        hit_test_cell, hit_test_resize_handle, normalize_viewport_origin, pan_viewport,
        visible_cell_rect, visible_layout,
    },
};
use spreadsheet_storage::{
    FlushId, LoadedChunk, NativeStorage, NativeWorkerHandle, OpenedWorkbook, RequestId,
    StorageCommand, StorageError, StorageEvent, StoragePort, StorageSubmitError,
    spawn_native_worker_for_path,
};
use thiserror::Error;
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalPosition, LogicalSize, PhysicalSize},
    event::{ElementState, Ime, MouseButton, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy},
    keyboard::ModifiersState,
    window::{CursorIcon, Window, WindowId},
};

use crate::input::{
    CaretBlink, ClickKind, ClickTracker, EditorState, KeyAction, ResizeDrag, interpret_key_event,
    logical_scroll_delta,
};

const INITIAL_WINDOW_WIDTH: f64 = 1100.0;
const INITIAL_WINDOW_HEIGHT: f64 = 720.0;
const WHEEL_LINE_PIXELS: f32 = 48.0;
const DEFAULT_WORKBOOK_FILE: &str = "workbook.redb";
const WORKBOOK_PATH_ENV: &str = "EXCEL_RUST_WORKBOOK";

/// `winit` application handler that creates and owns the spreadsheet window.
#[derive(Debug, Clone)]
pub enum AppEvent {
    /// Completion emitted by the off-thread workbook storage worker.
    Storage(StorageEvent),
}

pub struct DesktopApplication {
    state: Option<AppState>,
    event_proxy: EventLoopProxy<AppEvent>,
}

impl DesktopApplication {
    /// Creates the handler with the proxy used by the storage worker to wake
    /// the UI thread without polling or blocking it.
    pub const fn new(event_proxy: EventLoopProxy<AppEvent>) -> Self {
        Self {
            state: None,
            event_proxy,
        }
    }
}

impl ApplicationHandler<AppEvent> for DesktopApplication {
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

        match pollster::block_on(AppState::new(window, self.event_proxy.clone())) {
            Ok(state) => {
                state.window.request_redraw();
                self.state = Some(state);
            }
            Err(error) => {
                tracing::error!(%error, "failed to initialize the spreadsheet application");
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        let Some(state) = &mut self.state else {
            return;
        };
        state.handle_app_event(event_loop, event);
        state.exit_if_storage_disconnected(event_loop);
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
        state.exit_if_storage_disconnected(event_loop);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(state) = &mut self.state {
            if state.exit_if_storage_disconnected(event_loop) {
                return;
            }
            state.schedule_caret_blink(event_loop);
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

struct AppState {
    sheet: VirtualSheet,
    storage: NativeStorage,
    worker: Option<NativeWorkerHandle>,
    storage_disconnected: bool,
    close_state: CloseState,
    view_epoch: u64,
    planned_region: Option<CellRegion>,
    interaction_token: u64,
    pending_interaction: Option<PendingInteractionState>,
    renderer: SpreadsheetRenderer,
    viewport: Viewport,
    layout: VisibleLayout,
    cursor: CursorPosition,
    modifiers: ModifiersState,
    editor: EditorState,
    click_tracker: ClickTracker,
    resize_drag: Option<ResizeDrag>,
    caret_blink: CaretBlink,
    window_focused: bool,
    window_occluded: bool,
    // Keep the window last so all GPU surface owners are dropped first.
    window: Arc<Window>,
}

impl AppState {
    async fn new(
        window: Arc<Window>,
        event_proxy: EventLoopProxy<AppEvent>,
    ) -> Result<Self, AppInitError> {
        let renderer = SpreadsheetRenderer::new(window.clone()).await?;
        let sheet = VirtualSheet::opening(CacheConfig::default());
        let completion_proxy = event_proxy.clone();
        let (storage, worker) = spawn_native_worker_for_path(workbook_path(), move |event| {
            if completion_proxy
                .send_event(AppEvent::Storage(event))
                .is_err()
            {
                tracing::debug!("storage completion dropped after event-loop shutdown");
            }
        })?;

        let size = window.inner_size();
        let scale_factor = usable_scale_factor(window.scale_factor());
        let viewport = viewport_for_size(size, scale_factor);
        let layout = visible_layout(&sheet, &viewport);
        let window_focused = window.has_focus();

        let state = Self {
            sheet,
            storage,
            worker: Some(worker),
            storage_disconnected: false,
            close_state: CloseState::Open,
            view_epoch: 0,
            planned_region: None,
            interaction_token: 0,
            pending_interaction: None,
            renderer,
            viewport,
            layout,
            cursor: CursorPosition::default(),
            modifiers: ModifiersState::default(),
            editor: EditorState::new(),
            click_tracker: ClickTracker::default(),
            resize_drag: None,
            caret_blink: CaretBlink::default(),
            window_focused,
            window_occluded: false,
            window,
        };
        state.window.set_ime_allowed(true);
        state.update_ime_cursor_area();
        Ok(state)
    }

    fn handle_app_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        if self.close_state == CloseState::Stopping
            && !matches!(&event, AppEvent::Storage(StorageEvent::WorkerStopped))
        {
            return;
        }
        match event {
            AppEvent::Storage(StorageEvent::Opened(opened)) => self.workbook_opened(opened.result),
            AppEvent::Storage(StorageEvent::ChunksLoaded(loaded)) => {
                self.chunks_loaded(loaded.request_id, loaded.view_epoch, loaded.result);
            }
            AppEvent::Storage(StorageEvent::ChunksWritten(written)) => {
                self.chunks_written(written.request_id, written.result);
            }
            AppEvent::Storage(StorageEvent::Flushed { flush_id, result }) => {
                self.handle_flush_completion(flush_id, result);
            }
            AppEvent::Storage(StorageEvent::WorkerStopped) => self.worker_stopped(event_loop),
        }
    }

    fn workbook_opened(&mut self, result: Result<OpenedWorkbook, StorageError>) {
        let opened = match result {
            Ok(opened) => opened,
            Err(error) => {
                tracing::error!(%error, "failed to open workbook");
                self.request_worker_stop();
                return;
            }
        };
        let is_new = opened.metadata.is_none();
        if let Err(error) = self
            .sheet
            .install_opened(opened.metadata, opened.allocated_chunks)
        {
            tracing::error!(%error, "rejected invalid workbook metadata");
            self.request_worker_stop();
            return;
        }
        if is_new && let Err(error) = populate_demonstration_data(&mut self.sheet) {
            tracing::error!(%error, "failed to initialize demonstration cells");
        }
        self.refresh_layout();
        self.resume_pending_interaction();
        self.schedule_writeback();
        self.window.request_redraw();
    }

    fn chunks_loaded(
        &mut self,
        request_id: RequestId,
        view_epoch: u64,
        result: Result<Vec<LoadedChunk>, StorageError>,
    ) {
        match result {
            Ok(chunks) => {
                let loaded_count = chunks.len();
                let stale_chunks = if view_epoch < self.view_epoch {
                    loaded_count
                } else {
                    0
                };
                self.sheet.complete_load(request_id, view_epoch, chunks);
                tracing::debug!(
                    request_id,
                    view_epoch,
                    current_view_epoch = self.view_epoch,
                    loaded_count,
                    stale_chunks,
                    "merged loaded chunks"
                );
                self.resume_pending_interaction();
            }
            Err(error) => {
                self.sheet.fail_load(request_id);
                tracing::error!(%error, request_id, view_epoch, "chunk load failed");
            }
        }
        self.window.request_redraw();
    }

    fn chunks_written(&mut self, request_id: RequestId, result: Result<(), StorageError>) {
        match result {
            Ok(()) => self.sheet.acknowledge_write(request_id),
            Err(error) => {
                self.sheet.fail_write(request_id);
                if self.close_state != CloseState::Open {
                    self.close_state = CloseState::Open;
                    self.sheet.cancel_closing();
                    tracing::error!(%error, request_id, "writeback failed; close canceled");
                } else {
                    tracing::error!(%error, request_id, "chunk writeback failed");
                }
            }
        }
        self.schedule_writeback();
    }

    fn schedule_writeback(&mut self) {
        while let Some(plan) = self.sheet.take_writeback_plan() {
            let request_id = plan.request_id;
            if let Err(error) = self.storage.submit(StorageCommand::WriteChunks {
                request_id,
                chunks: plan.chunks,
                metadata: plan.metadata,
            }) {
                self.sheet.fail_write(request_id);
                if self.close_state != CloseState::Open {
                    self.close_state = CloseState::Open;
                    self.sheet.cancel_closing();
                    tracing::error!(%error, request_id, "failed to submit writeback; close canceled");
                } else {
                    tracing::error!(%error, request_id, "failed to submit writeback");
                }
                self.storage_disconnected = true;
                break;
            }
        }
        self.maybe_start_close_flush();
    }

    fn maybe_start_close_flush(&mut self) {
        if let Err(error) =
            submit_close_flush_if_ready(&self.sheet, &self.storage, &mut self.close_state)
        {
            self.close_state = CloseState::Open;
            self.sheet.restore_after_flush_failure();
            self.storage_disconnected = true;
            tracing::error!(%error, "could not start workbook flush; close canceled");
        }
    }

    fn handle_window_event(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => self.begin_close(),
            WindowEvent::Resized(size) => self.resize(size, self.window.scale_factor()),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.resize(self.window.inner_size(), scale_factor);
            }
            WindowEvent::CursorMoved { position, .. } => self.cursor_moved(position.x, position.y),
            WindowEvent::CursorLeft { .. } => self.cursor_left(),
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => self.primary_button_pressed(),
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => self.primary_button_released(),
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
            WindowEvent::Focused(focused) => self.focus_changed(focused),
            WindowEvent::Occluded(occluded) => self.occlusion_changed(occluded),
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            _ => {}
        }
    }

    fn resize(&mut self, size: PhysicalSize<u32>, scale_factor: f64) {
        // A drag origin is stored in logical coordinates. End the interaction
        // before a window or DPI change can mix coordinate spaces.
        self.resize_drag = None;
        self.click_tracker.reset();
        let scale_factor = usable_scale_factor(scale_factor);
        self.renderer.resize(size.width, size.height);
        self.viewport.width = (f64::from(size.width) / scale_factor) as f32;
        self.viewport.height = (f64::from(size.height) / scale_factor) as f32;
        self.viewport.scale_factor = scale_factor;
        let _ = normalize_viewport_origin(&self.sheet, &mut self.viewport);
        self.refresh_layout();
        self.update_ime_cursor_area();
        self.update_pointer_cursor();
        self.window.request_redraw();
    }

    fn cursor_moved(&mut self, physical_x: f64, physical_y: f64) {
        self.cursor = CursorPosition {
            physical_x,
            physical_y,
        };

        if self.resize_drag.is_some() {
            self.update_resize_drag();
        }
        self.update_pointer_cursor();
    }

    fn cursor_left(&mut self) {
        self.click_tracker.reset();
        if self.resize_drag.is_none() {
            self.window.set_cursor(CursorIcon::Default);
        }
    }

    fn primary_button_pressed(&mut self) {
        if self.close_state != CloseState::Open {
            return;
        }
        let (logical_x, logical_y) = self.logical_cursor_position();
        if let Some(handle) =
            hit_test_resize_handle(&self.layout, logical_x, logical_y, &self.viewport)
        {
            let _ = self.commit_editor(false);
            self.caret_blink.stop();
            self.click_tracker.reset();
            let initial_size = match handle {
                ResizeHandle::Row(row) => self.sheet.row_height(row),
                ResizeHandle::Column(column) => self.sheet.column_width(column),
            };
            self.resize_drag = Some(ResizeDrag::new(handle, logical_x, logical_y, initial_size));
            self.update_pointer_cursor();
            self.window.request_redraw();
            return;
        }

        let Some(position) = hit_test_cell(&self.layout, logical_x, logical_y, &self.viewport)
        else {
            self.click_tracker.reset();
            return;
        };
        let click = self
            .click_tracker
            .register(position, logical_x, logical_y, Instant::now());

        self.cancel_pending_interaction();
        let _ = self.commit_editor(false);
        self.caret_blink.stop();
        if let Err(error) = self.sheet.set_active_cell(position) {
            tracing::error!(%error, "failed to select cell");
            return;
        }
        if click == ClickKind::Double {
            self.begin_preserving_edit();
        }
        self.update_ime_cursor_area();
        self.window.request_redraw();
    }

    fn primary_button_released(&mut self) {
        if self.resize_drag.take().is_some() {
            let _ = normalize_viewport_origin(&self.sheet, &mut self.viewport);
            self.refresh_layout();
            self.update_ime_cursor_area();
            self.update_pointer_cursor();
            self.window.request_redraw();
        }
    }

    fn pointer_interaction_lost(&mut self) {
        let was_resizing = self.resize_drag.take().is_some();
        self.click_tracker.reset();
        self.window.set_cursor(CursorIcon::Default);
        if was_resizing {
            let _ = normalize_viewport_origin(&self.sheet, &mut self.viewport);
            self.refresh_layout();
            self.update_ime_cursor_area();
            self.window.request_redraw();
        }
    }

    fn focus_changed(&mut self, focused: bool) {
        self.window_focused = focused;
        if focused {
            if self.editor.is_editing() {
                self.caret_blink.reset(Instant::now());
            }
            self.window.request_redraw();
        } else {
            self.pointer_interaction_lost();
            self.caret_blink.stop();
            self.window.request_redraw();
        }
    }

    fn occlusion_changed(&mut self, occluded: bool) {
        self.window_occluded = occluded;
        if occluded {
            self.caret_blink.stop();
        } else {
            if self.editor.is_editing() {
                self.caret_blink.reset(Instant::now());
            }
            self.window.request_redraw();
        }
    }

    fn update_resize_drag(&mut self) {
        let Some(drag) = self.resize_drag else {
            return;
        };
        let (logical_x, logical_y) = self.logical_cursor_position();
        let size = drag.size_at(logical_x, logical_y);
        let changed = match drag.handle() {
            ResizeHandle::Row(row) if self.sheet.row_height(row) != size => {
                self.sheet.set_row_height(row, size)
            }
            ResizeHandle::Column(column) if self.sheet.column_width(column) != size => {
                self.sheet.set_column_width(column, size)
            }
            ResizeHandle::Row(_) | ResizeHandle::Column(_) => return,
        };

        match changed {
            Ok(_) => {
                let _ = normalize_viewport_origin(&self.sheet, &mut self.viewport);
                self.refresh_layout();
                self.update_ime_cursor_area();
                self.window.request_redraw();
            }
            Err(error) => {
                tracing::warn!(%error, "ignored an invalid pointer resize");
            }
        }
    }

    fn update_pointer_cursor(&self) {
        let handle = self.resize_drag.map(ResizeDrag::handle).or_else(|| {
            let (logical_x, logical_y) = self.logical_cursor_position();
            hit_test_resize_handle(&self.layout, logical_x, logical_y, &self.viewport)
        });
        let icon = match handle {
            Some(ResizeHandle::Row(_)) => CursorIcon::RowResize,
            Some(ResizeHandle::Column(_)) => CursorIcon::ColResize,
            None => CursorIcon::Default,
        };
        self.window.set_cursor(icon);
    }

    fn logical_cursor_position(&self) -> (f32, f32) {
        (
            (self.cursor.physical_x / self.viewport.scale_factor) as f32,
            (self.cursor.physical_y / self.viewport.scale_factor) as f32,
        )
    }

    fn scroll(&mut self, delta: winit::event::MouseScrollDelta) {
        if self.resize_drag.is_some() {
            return;
        }
        self.click_tracker.reset();
        let delta = logical_scroll_delta(
            delta,
            self.modifiers.shift_key(),
            self.viewport.scale_factor,
            WHEEL_LINE_PIXELS,
        );
        let _ = pan_viewport(
            &self.sheet,
            &mut self.viewport,
            -f64::from(delta.x),
            -f64::from(delta.y),
        );
        self.refresh_layout();
        self.update_ime_cursor_area();
        self.update_pointer_cursor();
        self.window.request_redraw();
    }

    fn handle_key_event(&mut self, event: &winit::event::KeyEvent) {
        if self.close_state != CloseState::Open {
            return;
        }
        let Some(action) = interpret_key_event(event) else {
            return;
        };
        if self.resize_drag.is_some() {
            if matches!(action, KeyAction::Escape) {
                self.cancel_resize_drag();
            }
            return;
        }
        self.click_tracker.reset();

        match action {
            KeyAction::Move {
                row_delta,
                column_delta,
            } if !self.editor.is_editing() => {
                self.cancel_pending_interaction();
                self.sheet.move_active_cell(row_delta, column_delta);
                self.ensure_active_cell_visible();
            }
            KeyAction::BeginEdit if !self.editor.is_editing() => {
                self.cancel_pending_interaction();
                self.begin_preserving_edit();
            }
            KeyAction::Enter => {
                if self.editor.is_editing() {
                    let _ = self.commit_editor(true);
                    self.caret_blink.stop();
                    self.ensure_active_cell_visible();
                } else {
                    self.cancel_pending_interaction();
                    self.sheet.move_active_cell(1, 0);
                    self.ensure_active_cell_visible();
                }
            }
            KeyAction::Backspace if self.editor.is_editing() => {
                if self.editor.backspace() {
                    self.caret_blink.reset(Instant::now());
                }
            }
            KeyAction::Backspace => {
                self.cancel_pending_interaction();
                let position = self.sheet.active_cell();
                self.commit_at_or_defer(position, String::new(), false);
            }
            KeyAction::Escape if self.editor.is_editing() => {
                let position = self.sheet.active_cell();
                self.editor.cancel();
                self.sheet.unpin_cell(position);
                self.caret_blink.stop();
            }
            KeyAction::Escape => {
                self.cancel_pending_interaction();
                self.caret_blink.stop();
            }
            KeyAction::Text(text) if !self.shortcut_modifier_held() => {
                if self.editor.is_editing() {
                    if self.editor.append_committed_text(&text) {
                        self.caret_blink.reset(Instant::now());
                    }
                } else if self.begin_replacement_or_defer(&text) {
                    self.ensure_active_cell_visible();
                    self.caret_blink.reset(Instant::now());
                }
            }
            _ => return,
        }

        self.update_ime_cursor_area();
        self.window.request_redraw();
    }

    fn cancel_resize_drag(&mut self) {
        let Some(drag) = self.resize_drag.take() else {
            return;
        };
        let restored = match drag.handle() {
            ResizeHandle::Row(row) => self.sheet.set_row_height(row, drag.initial_size()),
            ResizeHandle::Column(column) => {
                self.sheet.set_column_width(column, drag.initial_size())
            }
        };
        if let Err(error) = restored {
            tracing::warn!(%error, "failed to restore a canceled pointer resize");
        }
        let _ = normalize_viewport_origin(&self.sheet, &mut self.viewport);
        self.refresh_layout();
        self.update_ime_cursor_area();
        self.update_pointer_cursor();
        self.window.request_redraw();
    }

    fn begin_preserving_edit(&mut self) {
        if self.editor.is_editing() {
            return;
        }
        self.ensure_active_cell_visible();
        let position = self.sheet.active_cell();
        match self.sheet.availability(position) {
            CellAvailability::Ready(cell) => {
                let cell = cell.cloned();
                if let Err(error) = self.sheet.pin_cell(position) {
                    tracing::error!(%error, ?position, "failed to pin edited cell");
                    return;
                }
                self.editor.begin_from_cell(cell.as_ref());
                self.caret_blink.reset(Instant::now());
                self.update_ime_cursor_area();
            }
            CellAvailability::Loading(_) | CellAvailability::WorkbookOpening => {
                self.defer_interaction(PendingInteraction::BeginEdit {
                    position,
                    mode: EditMode::Preserve,
                });
            }
        }
    }

    fn begin_replacement_or_defer(&mut self, text: &str) -> bool {
        let position = self.sheet.active_cell();
        match self.sheet.availability(position) {
            CellAvailability::Ready(_) => {
                if let Err(error) = self.sheet.pin_cell(position) {
                    tracing::error!(%error, ?position, "failed to pin edited cell");
                    return false;
                }
                let started = self.editor.begin_replacement(text);
                if !started {
                    self.sheet.unpin_cell(position);
                }
                started
            }
            CellAvailability::Loading(_) | CellAvailability::WorkbookOpening => {
                self.defer_interaction(PendingInteraction::BeginEdit {
                    position,
                    mode: EditMode::Replace(text.to_owned()),
                });
                true
            }
        }
    }

    fn begin_ime_replacement_or_defer(
        &mut self,
        text: &str,
        cursor: Option<(usize, usize)>,
    ) -> bool {
        let position = self.sheet.active_cell();
        match self.sheet.availability(position) {
            CellAvailability::Ready(_) => {
                if let Err(error) = self.sheet.pin_cell(position) {
                    tracing::error!(%error, ?position, "failed to pin edited cell");
                    return false;
                }
                let started = self.editor.begin_ime_replacement(text, cursor);
                if !started {
                    self.sheet.unpin_cell(position);
                }
                started
            }
            CellAvailability::Loading(_) | CellAvailability::WorkbookOpening => {
                self.defer_interaction(PendingInteraction::BeginEdit {
                    position,
                    mode: EditMode::ImeReplacement {
                        text: text.to_owned(),
                        cursor,
                    },
                });
                true
            }
        }
    }

    fn commit_editor(&mut self, move_down: bool) -> bool {
        let was_editing = self.editor.is_editing();
        let position = self.sheet.active_cell();
        let Some(text) = self.editor.take_commit() else {
            if was_editing {
                self.sheet.unpin_cell(position);
            }
            return false;
        };
        self.commit_at_or_defer(position, text, move_down);
        true
    }

    fn commit_at_or_defer(&mut self, position: CellPosition, text: String, move_down: bool) {
        match self.sheet.commit_input(position, &text) {
            Ok(_) => {
                self.sheet.unpin_cell(position);
                if move_down {
                    self.sheet.move_active_cell(1, 0);
                    self.ensure_active_cell_visible();
                }
                self.schedule_writeback();
            }
            Err(SheetError::ChunkNotReady(_)) | Err(SheetError::WorkbookNotOpen) => {
                self.defer_interaction(PendingInteraction::Commit {
                    position,
                    text,
                    move_down,
                });
            }
            Err(error) => {
                self.sheet.unpin_cell(position);
                tracing::error!(%error, ?position, "cell edit failed");
            }
        }
    }

    fn defer_interaction(&mut self, interaction: PendingInteraction) {
        let position = interaction.position();
        if !matches!(
            self.sheet.availability(position),
            CellAvailability::WorkbookOpening
        ) && let Err(error) = self.sheet.pin_cell(position)
        {
            tracing::error!(%error, ?position, "failed to pin deferred interaction");
        }
        self.interaction_token = self.interaction_token.saturating_add(1);
        self.pending_interaction = Some(PendingInteractionState {
            token: self.interaction_token,
            interaction,
        });
        self.window.request_redraw();
    }

    fn cancel_pending_interaction(&mut self) {
        self.interaction_token = self.interaction_token.saturating_add(1);
        if let Some(pending) = self.pending_interaction.take() {
            self.sheet.unpin_cell(pending.interaction.position());
        }
    }

    fn resume_pending_interaction(&mut self) {
        let Some(pending) = self.pending_interaction.take() else {
            return;
        };
        if pending.token != self.interaction_token {
            return;
        }
        let position = pending.interaction.position();
        if self.sheet.active_cell() != position {
            return;
        }
        if !matches!(
            self.sheet.availability(position),
            CellAvailability::Ready(_)
        ) {
            if let Err(error) = self.sheet.pin_cell(position) {
                tracing::error!(%error, ?position, "failed to pin pending interaction");
            }
            self.pending_interaction = Some(pending);
            return;
        }

        match pending.interaction {
            PendingInteraction::BeginEdit {
                mode: EditMode::Preserve,
                ..
            } => {
                if let Err(error) = self.sheet.pin_cell(position) {
                    tracing::error!(%error, ?position, "failed to pin resumed editor");
                    return;
                }
                self.editor.begin_from_cell(self.sheet.cell(position));
                self.caret_blink.reset(Instant::now());
            }
            PendingInteraction::BeginEdit {
                mode: EditMode::Replace(text),
                ..
            } => {
                if let Err(error) = self.sheet.pin_cell(position) {
                    tracing::error!(%error, ?position, "failed to pin resumed editor");
                    return;
                }
                if self.editor.begin_replacement(&text) {
                    self.caret_blink.reset(Instant::now());
                } else {
                    self.sheet.unpin_cell(position);
                }
            }
            PendingInteraction::BeginEdit {
                mode: EditMode::ImeReplacement { text, cursor },
                ..
            } => {
                if let Err(error) = self.sheet.pin_cell(position) {
                    tracing::error!(%error, ?position, "failed to pin resumed editor");
                    return;
                }
                if self.editor.begin_ime_replacement(&text, cursor) {
                    self.caret_blink.reset(Instant::now());
                } else {
                    self.sheet.unpin_cell(position);
                }
            }
            PendingInteraction::Commit {
                text, move_down, ..
            } => self.commit_at_or_defer(position, text, move_down),
        }
        self.update_ime_cursor_area();
        self.window.request_redraw();
    }

    fn handle_ime(&mut self, ime: Ime) {
        if self.close_state != CloseState::Open {
            return;
        }
        let changed = match ime {
            Ime::Preedit(text, cursor) if self.editor.is_editing() => {
                let canceled = text.is_empty() && self.editor.cancel_transient_ime_replacement();
                if !canceled {
                    self.editor.set_preedit(&text, cursor);
                }
                true
            }
            Ime::Preedit(text, cursor) if !text.is_empty() => {
                self.begin_ime_replacement_or_defer(&text, cursor)
            }
            Ime::Commit(text) if self.editor.is_editing() => self.editor.append_ime_commit(&text),
            Ime::Commit(text) => self.begin_replacement_or_defer(&text),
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
            self.click_tracker.reset();
            if self.editor.is_editing() {
                self.ensure_active_cell_visible();
                self.caret_blink.reset(Instant::now());
                self.update_ime_cursor_area();
            } else {
                self.sheet.unpin_cell(self.sheet.active_cell());
                self.caret_blink.stop();
            }
            self.window.request_redraw();
        }
    }

    fn redraw(&mut self, _event_loop: &ActiveEventLoop) {
        self.refresh_layout();
        if self.planned_region != Some(self.layout.region) {
            self.view_epoch = self.view_epoch.saturating_add(1);
            self.planned_region = Some(self.layout.region);
        }
        let (prepare_stats, load_plan) =
            self.sheet.plan_region(self.layout.region, self.view_epoch);
        let cache_stats = self.sheet.cache_stats();
        tracing::trace!(
            view_epoch = self.view_epoch,
            required_chunks = prepare_stats.required_chunks,
            prepared_resident_chunks = prepare_stats.resident_chunks,
            confirmed_empty_chunks = prepare_stats.confirmed_empty_chunks,
            requested_chunks = prepare_stats.requested_chunks,
            ready = prepare_stats.ready,
            layout_rows = self.layout.rows.len(),
            layout_columns = self.layout.columns.len(),
            cache_hits = cache_stats.hits,
            cache_misses = cache_stats.misses,
            cache_evictions = cache_stats.evictions,
            cache_resident_chunks = cache_stats.resident_chunks,
            cache_resident_bytes = cache_stats.resident_bytes,
            cache_dirty_chunks = cache_stats.dirty_chunks,
            cache_in_flight_reads = cache_stats.in_flight_reads,
            cache_in_flight_writes = cache_stats.in_flight_writes,
            "prepared visible spreadsheet region"
        );
        if let Some(plan) = load_plan {
            let request_id = plan.request_id;
            let requested_chunks = plan.keys.len();
            tracing::debug!(
                request_id,
                view_epoch = plan.view_epoch,
                requested_chunks,
                "submitting chunk load"
            );
            if let Err(error) = self.storage.submit(StorageCommand::LoadChunks {
                request_id,
                view_epoch: plan.view_epoch,
                keys: plan.keys,
            }) {
                self.sheet.fail_load(request_id);
                self.storage_disconnected = true;
                tracing::error!(%error, request_id, "failed to submit chunk load");
            }
        }
        self.schedule_writeback();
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

        let editor_render_state = editor_text.as_deref().map(|text| {
            let caret_byte_index = self.editor.caret_byte_index();
            EditorRenderState::new(
                text,
                caret_byte_index.unwrap_or(text.len()),
                self.caret_blink.visible()
                    && self.window_focused
                    && !self.window_occluded
                    && caret_byte_index.is_some(),
            )
        });

        match self.renderer.render(
            &self.sheet,
            &self.viewport,
            &self.layout,
            editor_render_state,
        ) {
            Ok(()) => {}
            Err(error) if error.is_out_of_memory() => {
                tracing::error!(%error, "unrecoverable renderer failure");
                self.begin_close();
            }
            Err(RenderError::SurfaceOccluded) => {}
            Err(error) if error.is_recoverable() => {
                tracing::warn!(%error, "recovering from a temporary surface state");
                self.window.request_redraw();
            }
            Err(error) => {
                tracing::error!(%error, "unrecoverable renderer failure");
                self.begin_close();
            }
        }
    }

    fn schedule_caret_blink(&mut self, event_loop: &ActiveEventLoop) {
        if !self.editor.is_editing()
            || self.editor.caret_byte_index().is_none()
            || !self.window_focused
            || self.window_occluded
            || self.viewport.width <= 0.0
            || self.viewport.height <= 0.0
        {
            self.caret_blink.stop();
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }

        let now = Instant::now();
        if self.caret_blink.next_deadline().is_none() {
            self.caret_blink.reset(now);
        } else if self.caret_blink.tick(now) {
            self.window.request_redraw();
        }

        if let Some(deadline) = self.caret_blink.next_deadline() {
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

    fn update_ime_cursor_area(&self) {
        let body = grid_body_rect(&self.viewport);
        let active = self.sheet.active_cell();
        if let Some(rect) = visible_cell_rect(&self.layout, active, &self.viewport) {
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
        let active = self.sheet.active_cell();
        if ensure_cell_visible(&self.sheet, &mut self.viewport, &self.layout, active) {
            self.refresh_layout();
        }
    }

    fn refresh_layout(&mut self) {
        self.layout = visible_layout(&self.sheet, &self.viewport);
    }

    fn shortcut_modifier_held(&self) -> bool {
        blocks_printable_text(self.modifiers)
    }

    fn begin_close(&mut self) {
        if self.close_state != CloseState::Open {
            return;
        }
        let flush_id = match self.sheet.request_flush() {
            Ok(flush_id) => flush_id,
            Err(SheetError::WorkbookNotOpen) => {
                self.cancel_pending_interaction();
                self.request_worker_stop();
                return;
            }
            Err(error) => {
                tracing::error!(%error, "could not allocate workbook flush; close canceled");
                return;
            }
        };
        if let Err(error) = self.sheet.begin_closing() {
            tracing::error!(%error, "could not enter closing state");
            return;
        }
        self.cancel_pending_interaction();
        self.close_state = CloseState::Writing(flush_id);
        self.schedule_writeback();
    }

    fn handle_flush_completion(&mut self, flush_id: FlushId, result: Result<(), StorageError>) {
        if self.close_state != CloseState::Flushing(flush_id) {
            tracing::debug!(flush_id, "ignored an unrelated flush completion");
            return;
        }
        match result {
            Ok(()) => {
                self.sheet.finish_closing();
                match self.storage.submit(StorageCommand::Shutdown) {
                    Ok(()) => self.close_state = CloseState::Stopping,
                    Err(error) => {
                        self.close_state = CloseState::Open;
                        self.sheet.cancel_closing();
                        self.storage_disconnected = true;
                        tracing::error!(%error, "could not stop storage worker; close canceled");
                    }
                }
            }
            Err(error) => {
                self.close_state = CloseState::Open;
                self.sheet.restore_after_flush_failure();
                tracing::error!(%error, "workbook flush failed; close canceled and changes retained for retry");
            }
        }
    }

    fn worker_stopped(&mut self, event_loop: &ActiveEventLoop) {
        let Some(worker) = self.worker.take() else {
            event_loop.exit();
            return;
        };
        if let Err(error) = worker.join() {
            tracing::error!(%error, "storage worker stopped with an error");
        }
        if self.close_state != CloseState::Stopping {
            tracing::error!("storage worker stopped unexpectedly");
        }
        event_loop.exit();
    }

    fn request_worker_stop(&mut self) {
        if self.close_state == CloseState::Stopping {
            return;
        }
        match self.storage.submit(StorageCommand::Shutdown) {
            Ok(()) => self.close_state = CloseState::Stopping,
            Err(error) => {
                self.storage_disconnected = true;
                tracing::error!(%error, "storage worker disconnected during shutdown");
            }
        }
    }

    /// A failed channel send proves the receiver has gone away, so joining here
    /// cannot wait for outstanding database work.
    fn exit_if_storage_disconnected(&mut self, event_loop: &ActiveEventLoop) -> bool {
        if !self.storage_disconnected {
            return false;
        }
        if let Some(worker) = self.worker.take()
            && let Err(error) = worker.join()
        {
            tracing::error!(%error, "storage worker disconnected with an error");
        }
        event_loop.exit();
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseState {
    Open,
    Writing(FlushId),
    Flushing(FlushId),
    Stopping,
}

fn submit_close_flush_if_ready(
    sheet: &VirtualSheet,
    storage: &dyn StoragePort,
    close_state: &mut CloseState,
) -> Result<bool, StorageSubmitError> {
    let CloseState::Writing(flush_id) = *close_state else {
        return Ok(false);
    };
    if sheet.has_pending_writeback() {
        return Ok(false);
    }
    storage.submit(StorageCommand::Flush { flush_id })?;
    *close_state = CloseState::Flushing(flush_id);
    Ok(true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EditMode {
    Preserve,
    Replace(String),
    ImeReplacement {
        text: String,
        cursor: Option<(usize, usize)>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingInteraction {
    BeginEdit {
        position: CellPosition,
        mode: EditMode,
    },
    Commit {
        position: CellPosition,
        text: String,
        move_down: bool,
    },
}

impl PendingInteraction {
    const fn position(&self) -> CellPosition {
        match self {
            Self::BeginEdit { position, .. } | Self::Commit { position, .. } => *position,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingInteractionState {
    token: u64,
    interaction: PendingInteraction,
}

#[derive(Debug, Error)]
enum AppInitError {
    #[error(transparent)]
    Render(#[from] RenderError),
    #[error(transparent)]
    Storage(#[from] StorageError),
}

#[derive(Debug, Default, Clone, Copy)]
struct CursorPosition {
    physical_x: f64,
    physical_y: f64,
}

fn populate_demonstration_data(sheet: &mut VirtualSheet) -> Result<(), SheetError> {
    let _ = sheet.commit_input(CellPosition::new(0, 0), "Spreadsheet Renderer")?;
    let _ = sheet.commit_input(CellPosition::new(1, 0), "123.45")?;
    let _ = sheet.commit_input(CellPosition::new(1, 1), "Editable")?;
    let _ = sheet.commit_input(CellPosition::new(3, 2), "Rust + wgpu")?;
    Ok(())
}

fn viewport_for_size(size: PhysicalSize<u32>, scale_factor: f64) -> Viewport {
    Viewport {
        origin: ViewportOrigin::default(),
        width: (f64::from(size.width) / scale_factor) as f32,
        height: (f64::from(size.height) / scale_factor) as f32,
        scale_factor,
    }
}

fn workbook_path() -> PathBuf {
    std::env::var_os(WORKBOOK_PATH_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_WORKBOOK_FILE))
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
    use std::cell::RefCell;

    use spreadsheet_core::{CacheConfig, CellPosition, VirtualSheet};
    use spreadsheet_storage::{StorageCommand, StoragePort, StorageSubmitError};
    use winit::keyboard::ModifiersState;

    use super::{CloseState, blocks_printable_text, submit_close_flush_if_ready};

    #[derive(Default)]
    struct RecordingStorage {
        commands: RefCell<Vec<StorageCommand>>,
    }

    impl StoragePort for RecordingStorage {
        fn submit(&self, command: StorageCommand) -> Result<(), StorageSubmitError> {
            self.commands.borrow_mut().push(command);
            Ok(())
        }
    }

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

    #[test]
    fn close_flush_waits_for_exact_write_acknowledgements() {
        let mut sheet = VirtualSheet::new(CacheConfig::default());
        sheet
            .commit_input(CellPosition::new(0, 0), "close me")
            .expect("edit");
        sheet.begin_closing().expect("closing");
        let write = sheet.take_writeback_plan().expect("write starts");
        let storage = RecordingStorage::default();
        let mut close_state = CloseState::Writing(17);

        assert!(
            !submit_close_flush_if_ready(&sheet, &storage, &mut close_state,)
                .expect("pending write is not an error")
        );
        assert!(storage.commands.borrow().is_empty());

        sheet.acknowledge_write(write.request_id);
        assert!(
            submit_close_flush_if_ready(&sheet, &storage, &mut close_state,)
                .expect("flush submits")
        );
        assert_eq!(close_state, CloseState::Flushing(17));
        assert!(matches!(
            storage.commands.borrow().as_slice(),
            [StorageCommand::Flush { flush_id: 17 }]
        ));
    }
}
