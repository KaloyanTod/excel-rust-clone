use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver},
};

use eframe::egui;
use spreadsheet_core::{
    CacheConfig, CellAvailability, CellPosition, CellRegion, SheetError, SheetView, VirtualSheet,
};
use spreadsheet_renderer::{
    RenderError, RendererController, ResizeHandle, SpreadsheetPaintCallback, column_label,
    install_callback_renderer,
};
use spreadsheet_storage::{
    FlushId, LoadedChunk, NativeStorage, NativeWorkerHandle, OpenedWorkbook, RequestId,
    StorageCommand, StorageError, StorageEvent, StoragePort, StorageSubmitError,
    spawn_native_worker_for_path,
};

const DEFAULT_WORKBOOK_FILE: &str = "workbook.redb";
const WORKBOOK_PATH_ENV: &str = "EXCEL_RUST_WORKBOOK";
const STATUS_HEIGHT: f32 = 24.0;
const MIN_RESIZABLE_DIMENSION: f32 = 1.0;
const SCROLLBAR_THICKNESS: f32 = 14.0;
const SCROLLBAR_HANDLE_FRACTION: f32 = 0.14;
const SCROLLBAR_VIRTUAL_PAGES: f64 = 8.0;

pub struct SpreadsheetApp {
    sheet: VirtualSheet,
    storage: NativeStorage,
    worker: Option<NativeWorkerHandle>,
    storage_events: Receiver<StorageEvent>,
    render_errors: Receiver<RenderError>,
    render_error_sender: mpsc::Sender<RenderError>,
    renderer_failed: bool,
    rendering: RendererController,
    close_state: CloseState,
    close_requested: bool,
    allow_close: bool,
    storage_disconnected: bool,
    view_epoch: u64,
    planned_region: Option<CellRegion>,
    edit_buffer: String,
    editing: Option<Editing>,
    pending: Option<PendingAction>,
    resize: Option<ResizeSession>,
    resize_press_consumed: bool,
    horizontal_scrollbar: InfiniteScrollbarState,
    vertical_scrollbar: InfiniteScrollbarState,
    request_cell_focus: bool,
    status_message: String,
}

impl SpreadsheetApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let render_state = cc
            .wgpu_render_state
            .as_ref()
            .ok_or("the spreadsheet requires eframe's wgpu renderer")?;
        install_callback_renderer(render_state);

        let sheet = VirtualSheet::opening(CacheConfig::default());
        let rendering = RendererController::new(&sheet);
        let (event_sender, storage_events) = mpsc::channel();
        let repaint = cc.egui_ctx.clone();
        let (storage, worker) = spawn_native_worker_for_path(workbook_path(), move |event| {
            if event_sender.send(event).is_ok() {
                tracing::trace!(repaint_reason = "storage completion", "requesting repaint");
                repaint.request_repaint();
            }
        })?;
        let (render_error_sender, render_errors) = mpsc::channel();

        Ok(Self {
            sheet,
            storage,
            worker: Some(worker),
            storage_events,
            render_errors,
            render_error_sender,
            renderer_failed: false,
            rendering,
            close_state: CloseState::Open,
            close_requested: false,
            allow_close: false,
            storage_disconnected: false,
            view_epoch: 0,
            planned_region: None,
            edit_buffer: String::new(),
            editing: None,
            pending: None,
            resize: None,
            resize_press_consumed: false,
            horizontal_scrollbar: InfiniteScrollbarState::default(),
            vertical_scrollbar: InfiniteScrollbarState::default(),
            request_cell_focus: false,
            status_message: "Opening workbook...".to_owned(),
        })
    }

    fn process_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.storage_events.try_recv() {
            if self.close_state == CloseState::Stopping
                && !matches!(event, StorageEvent::WorkerStopped)
            {
                continue;
            }
            match event {
                StorageEvent::Opened(opened) => self.workbook_opened(opened.result),
                StorageEvent::ChunksLoaded(loaded) => {
                    self.chunks_loaded(loaded.request_id, loaded.view_epoch, loaded.result);
                }
                StorageEvent::ChunksWritten(written) => {
                    self.chunks_written(written.request_id, written.result);
                }
                StorageEvent::Flushed { flush_id, result } => {
                    self.handle_flush_completion(flush_id, result);
                }
                StorageEvent::WorkerStopped => self.worker_stopped(ctx),
            }
        }
        while let Ok(error) = self.render_errors.try_recv() {
            if !self.renderer_failed {
                tracing::error!(%error, "spreadsheet paint callback failed; custom rendering disabled");
            }
            self.renderer_failed = true;
            self.status_message = format!("Renderer error: {error}");
        }
    }

    fn workbook_opened(&mut self, result: Result<OpenedWorkbook, StorageError>) {
        let opened = match result {
            Ok(opened) => opened,
            Err(error) => {
                tracing::error!(%error, "failed to open workbook");
                self.status_message = format!("Workbook open failed: {error}");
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
        let _ = self.rendering.sheet_geometry_changed(&self.sheet);
        self.sync_formula_buffer();
        self.resume_pending();
        self.schedule_writeback();
        self.status_message = "Ready".to_owned();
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
                let stale_chunks = usize::from(view_epoch < self.view_epoch) * loaded_count;
                self.sheet.complete_load(request_id, view_epoch, chunks);
                tracing::debug!(
                    request_id,
                    view_epoch,
                    loaded_count,
                    stale_chunks,
                    "merged loaded chunks"
                );
                self.resume_pending();
                self.sync_formula_buffer();
            }
            Err(error) => {
                self.sheet.fail_load(request_id);
                tracing::error!(%error, request_id, view_epoch, "chunk load failed");
            }
        }
    }

    fn chunks_written(&mut self, request_id: RequestId, result: Result<(), StorageError>) {
        match result {
            Ok(()) => self.sheet.acknowledge_write(request_id),
            Err(error) => {
                self.sheet.fail_write(request_id);
                if self.close_state != CloseState::Open {
                    self.close_state = CloseState::Open;
                    self.close_requested = false;
                    self.sheet.cancel_closing();
                    self.status_message = "Close canceled: writeback failed".to_owned();
                }
                tracing::error!(%error, request_id, "chunk writeback failed");
            }
        }
        self.schedule_writeback();
    }

    fn plan_visible_region(&mut self) {
        let metrics = self.rendering.prepare_frame(&self.sheet);
        if self.planned_region != Some(metrics.region) {
            self.view_epoch = self.view_epoch.saturating_add(1);
            self.planned_region = Some(metrics.region);
        }
        let (stats, plan) = self.sheet.plan_region(metrics.region, self.view_epoch);
        let cache = self.sheet.cache_stats();
        tracing::trace!(
            view_epoch = self.view_epoch,
            region = ?metrics.region,
            required_chunks = stats.required_chunks,
            resident_chunks = stats.resident_chunks,
            requested_chunks = stats.requested_chunks,
            cache_hits = cache.hits,
            cache_misses = cache.misses,
            cache_resident_bytes = cache.resident_bytes,
            "planned visible streaming region"
        );
        if let Some(plan) = plan {
            let request_id = plan.request_id;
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
                self.storage_disconnected = true;
                if self.close_state != CloseState::Open {
                    self.close_state = CloseState::Open;
                    self.close_requested = false;
                    self.sheet.cancel_closing();
                }
                tracing::error!(%error, request_id, "failed to submit writeback");
                break;
            }
        }
        if let Err(error) =
            submit_close_flush_if_ready(&self.sheet, &self.storage, &mut self.close_state)
        {
            self.close_state = CloseState::Open;
            self.close_requested = false;
            self.sheet.restore_after_flush_failure();
            self.storage_disconnected = true;
            tracing::error!(%error, "could not start workbook flush");
        }
    }

    fn begin_close(&mut self) {
        if self.close_state != CloseState::Open {
            return;
        }
        self.close_requested = true;
        if self.pending.is_some() {
            self.status_message =
                "Waiting for the pending cell operation before close...".to_owned();
            return;
        }
        let _ = self.commit_edit(false);
        if self.pending.is_some() {
            self.status_message =
                "Waiting for the pending cell operation before close...".to_owned();
            return;
        }
        let flush_id = match self.sheet.request_flush() {
            Ok(id) => id,
            Err(SheetError::WorkbookNotOpen) => {
                self.request_worker_stop();
                return;
            }
            Err(error) => {
                self.close_requested = false;
                tracing::error!(%error, "could not allocate workbook flush");
                return;
            }
        };
        if let Err(error) = self.sheet.begin_closing() {
            self.close_requested = false;
            tracing::error!(%error, "could not enter closing state");
            return;
        }
        self.cancel_pending();
        self.close_state = CloseState::Writing(flush_id);
        self.status_message = "Saving workbook before close...".to_owned();
        self.schedule_writeback();
    }

    fn handle_flush_completion(&mut self, flush_id: FlushId, result: Result<(), StorageError>) {
        if self.close_state != CloseState::Flushing(flush_id) {
            return;
        }
        match result {
            Ok(()) => {
                self.sheet.finish_closing();
                self.request_worker_stop();
            }
            Err(error) => {
                self.close_state = CloseState::Open;
                self.close_requested = false;
                self.sheet.restore_after_flush_failure();
                self.status_message = format!("Close canceled: {error}");
                tracing::error!(%error, "workbook flush failed");
            }
        }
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

    fn worker_stopped(&mut self, ctx: &egui::Context) {
        if let Some(worker) = self.worker.take()
            && let Err(error) = worker.join()
        {
            tracing::error!(%error, "storage worker stopped with an error");
        }
        self.allow_close = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn select_cell(&mut self, position: CellPosition) {
        let _ = self.commit_edit(false);
        self.cancel_pending();
        if let Err(error) = self.sheet.set_active_cell(position) {
            tracing::error!(%error, ?position, "failed to select cell");
            return;
        }
        let _ = self.rendering.ensure_cell_visible(&self.sheet, position);
        self.sync_formula_buffer();
    }

    fn begin_edit(&mut self, target: EditTarget, replacement: Option<String>) {
        if self.close_state != CloseState::Open {
            return;
        }
        let position = self.sheet.active_cell();
        if let Some(editing) = &mut self.editing
            && editing.position == position
        {
            editing.target = target;
            if let Some(replacement) = replacement {
                self.edit_buffer = replacement;
            }
            self.request_cell_focus = target == EditTarget::Cell;
            return;
        }
        match self.sheet.availability(position) {
            CellAvailability::Ready(cell) => {
                let preserved = cell.map_or_else(String::new, cell_input_text);
                if let Err(error) = self.sheet.pin_cell(position) {
                    tracing::error!(%error, ?position, "failed to pin edited cell");
                    return;
                }
                self.edit_buffer = replacement.unwrap_or(preserved);
                self.editing = Some(Editing { position, target });
                self.request_cell_focus = target == EditTarget::Cell;
            }
            CellAvailability::Loading(_) | CellAvailability::WorkbookOpening => {
                self.set_pending(PendingAction::BeginEdit {
                    position,
                    target,
                    replacement,
                });
            }
        }
    }

    fn commit_edit(&mut self, move_down: bool) -> bool {
        let Some(editing) = self.editing.take() else {
            return false;
        };
        let text = self.edit_buffer.clone();
        self.commit_at_or_defer(editing.position, text, move_down);
        true
    }

    fn commit_at_or_defer(&mut self, position: CellPosition, text: String, move_down: bool) {
        match self.sheet.commit_input(position, &text) {
            Ok(_) => {
                self.sheet.unpin_cell(position);
                if move_down {
                    self.sheet.move_active_cell(1, 0);
                    let active = self.sheet.active_cell();
                    let _ = self.rendering.ensure_cell_visible(&self.sheet, active);
                }
                self.schedule_writeback();
                self.sync_formula_buffer();
            }
            Err(SheetError::ChunkNotReady(_)) | Err(SheetError::WorkbookNotOpen) => {
                self.set_pending(PendingAction::Commit {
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

    fn cancel_edit(&mut self) {
        if let Some(editing) = self.editing.take() {
            self.sheet.unpin_cell(editing.position);
        }
        self.cancel_pending();
        self.sync_formula_buffer();
    }

    fn set_pending(&mut self, pending: PendingAction) {
        self.cancel_pending();
        let position = pending.position();
        if !matches!(
            self.sheet.availability(position),
            CellAvailability::WorkbookOpening
        ) && let Err(error) = self.sheet.pin_cell(position)
        {
            tracing::error!(%error, ?position, "failed to pin deferred interaction");
        }
        self.pending = Some(pending);
    }

    fn cancel_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.sheet.unpin_cell(pending.position());
        }
    }

    fn resume_pending(&mut self) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        let position = pending.position();
        if self.sheet.active_cell() != position {
            self.sheet.unpin_cell(position);
            return;
        }
        if !matches!(
            self.sheet.availability(position),
            CellAvailability::Ready(_)
        ) {
            self.pending = Some(pending);
            return;
        }
        match pending {
            PendingAction::BeginEdit {
                target,
                replacement,
                ..
            } => self.begin_edit(target, replacement),
            PendingAction::Commit {
                text, move_down, ..
            } => self.commit_at_or_defer(position, text, move_down),
        }
    }

    fn sync_formula_buffer(&mut self) {
        if self.editing.is_none() {
            self.edit_buffer = self
                .sheet
                .cell(self.sheet.active_cell())
                .map_or_else(String::new, cell_input_text);
        }
    }

    /// Applies semantic UI intent without exposing renderer or model internals to widgets.
    fn dispatch(&mut self, command: AppCommand) {
        match command {
            AppCommand::PanBy { x, y } => {
                let _ = self.rendering.pan_by(&self.sheet, x, y);
            }
            AppCommand::SetZoom(zoom) => {
                let _ = self.rendering.set_zoom(&self.sheet, zoom);
            }
            AppCommand::Select(position) => self.select_cell(position),
            AppCommand::MoveSelection { rows, columns } => {
                if self.close_state != CloseState::Open {
                    return;
                }
                let _ = self.commit_edit(false);
                self.cancel_pending();
                self.sheet.move_active_cell(rows, columns);
                let active = self.sheet.active_cell();
                let _ = self.rendering.ensure_cell_visible(&self.sheet, active);
                self.sync_formula_buffer();
            }
            AppCommand::BeginEdit(target, replacement) => self.begin_edit(target, replacement),
            AppCommand::ClearCell => {
                if self.close_state != CloseState::Open {
                    return;
                }
                self.cancel_edit();
                self.commit_at_or_defer(self.sheet.active_cell(), String::new(), false);
            }
            AppCommand::ResizeRow { row, height } => match self.sheet.set_row_height(row, height) {
                Ok(true) => {
                    let _ = self.rendering.sheet_geometry_changed(&self.sheet);
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, row, height, "row resize was rejected");
                    self.status_message = format!("Could not resize row: {error}");
                }
            },
            AppCommand::ResizeColumn { column, width } => {
                match self.sheet.set_column_width(column, width) {
                    Ok(true) => {
                        let _ = self.rendering.sheet_geometry_changed(&self.sheet);
                    }
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(%error, column, width, "column resize was rejected");
                        self.status_message = format!("Could not resize column: {error}");
                    }
                }
            }
        }
    }

    fn keyboard_navigation(&mut self, ui: &egui::Ui, grid_has_focus: bool) {
        if self.editing.is_some()
            || self.close_state != CloseState::Open
            || ui.ctx().text_edit_focused()
            || ui.ctx().any_popup_open()
        {
            return;
        }
        let action = ui.input_mut(|input| take_navigation(input, grid_has_focus));
        match action {
            Some(Navigation::Move(rows, columns)) => {
                self.dispatch(AppCommand::MoveSelection { rows, columns });
            }
            Some(Navigation::Edit) => {
                self.dispatch(AppCommand::BeginEdit(EditTarget::Cell, None));
            }
            Some(Navigation::Clear) => {
                self.dispatch(AppCommand::ClearCell);
            }
            Some(Navigation::Replace(text)) => {
                self.dispatch(AppCommand::BeginEdit(EditTarget::Cell, Some(text)));
            }
            None => {}
        }
    }

    fn formula_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let active = self.sheet.active_cell();
            let name = column_label(active.column)
                .map(|column| format!("{column}{}", active.row.saturating_add(1)))
                .unwrap_or_else(|_| format!("R{}C{}", active.row + 1, active.column + 1));
            ui.add_sized([82.0, 24.0], egui::Label::new(name).selectable(false));
            ui.separator();
            ui.label("fx");
            let formula_active = self
                .editing
                .is_some_and(|edit| edit.target == EditTarget::Formula);
            let response = ui.add_enabled(
                self.editing.is_none() || formula_active,
                egui::TextEdit::singleline(&mut self.edit_buffer)
                    .desired_width(f32::INFINITY)
                    .id_source("formula_editor"),
            );
            if response.gained_focus() && self.editing.is_none() {
                self.begin_edit(EditTarget::Formula, None);
            }
            if formula_active && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                let _ = self.commit_edit(false);
                response.surrender_focus();
            } else if formula_active && ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                self.cancel_edit();
                response.surrender_focus();
            }
        });
    }

    fn grid_ui(&mut self, ui: &mut egui::Ui, height: f32) {
        let desired = egui::vec2(ui.available_width(), height.max(1.0));
        let (outer_rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
        let vertical_width = SCROLLBAR_THICKNESS.min((outer_rect.width() - 1.0).max(0.0));
        let horizontal_height = SCROLLBAR_THICKNESS.min((outer_rect.height() - 1.0).max(0.0));
        let rect = egui::Rect::from_min_max(
            outer_rect.min,
            egui::pos2(
                outer_rect.max.x - vertical_width,
                outer_rect.max.y - horizontal_height,
            ),
        );
        let horizontal_scrollbar_rect = egui::Rect::from_min_max(
            egui::pos2(rect.min.x, rect.max.y),
            egui::pos2(rect.max.x, outer_rect.max.y),
        );
        let vertical_scrollbar_rect = egui::Rect::from_min_max(
            egui::pos2(rect.max.x, rect.min.y),
            egui::pos2(outer_rect.max.x, rect.max.y),
        );
        let mut response = ui.interact(
            rect,
            ui.id().with("spreadsheet_grid"),
            egui::Sense::click_and_drag(),
        );
        let _ = self.rendering.resize(
            &self.sheet,
            rect.width(),
            rect.height(),
            ui.ctx().pixels_per_point(),
        );
        self.scrollbars_ui(
            ui,
            horizontal_scrollbar_rect,
            vertical_scrollbar_rect,
            outer_rect,
        );

        let local_pointer = response.hover_pos().map(|position| position - rect.min);
        let resize_handle = local_pointer.and_then(|position| {
            self.rendering
                .hit_test_resize_handle(position.x, position.y)
        });
        let (primary_pressed, primary_down, primary_released, latest_pointer) = ui.input(|input| {
            (
                input.pointer.button_pressed(egui::PointerButton::Primary),
                input.pointer.button_down(egui::PointerButton::Primary),
                input.pointer.button_released(egui::PointerButton::Primary),
                input.pointer.latest_pos(),
            )
        });
        if self.resize.is_some() && !primary_pressed && !primary_down && !primary_released {
            // Pointer capture can disappear when focus is lost. Do not leave a
            // stale resize session active for the next unrelated click.
            self.resize = None;
            self.resize_press_consumed = false;
        }
        if let Some(handle) = resize_handle.or(self.resize.map(|resize| resize.handle)) {
            response = response.on_hover_cursor(match handle {
                ResizeHandle::Row(_) => egui::CursorIcon::ResizeVertical,
                ResizeHandle::Column(_) => egui::CursorIcon::ResizeHorizontal,
            });
        }

        if response.hovered() && self.resize.is_none() {
            let (scroll, zoom_delta, shift) = ui.input(|input| {
                (
                    input.smooth_scroll_delta(),
                    input.zoom_delta(),
                    input.modifiers.shift,
                )
            });
            if zoom_delta != 1.0 {
                let zoom = self.rendering.zoom() * zoom_delta;
                self.dispatch(AppCommand::SetZoom(zoom));
            } else if scroll != egui::Vec2::ZERO {
                let (x, y) = if shift {
                    (scroll.x + scroll.y, 0.0)
                } else {
                    (scroll.x, scroll.y)
                };
                self.dispatch(AppCommand::PanBy {
                    x: f64::from(-x),
                    y: f64::from(-y),
                });
            }
        }

        if primary_pressed
            && self.close_state == CloseState::Open
            && self.resize.is_none()
            && let (Some(handle), Some(pointer)) = (resize_handle, latest_pointer)
        {
            let _ = self.commit_edit(false);
            self.cancel_pending();
            let initial_size = match handle {
                ResizeHandle::Row(row) => self.sheet.row_height(row),
                ResizeHandle::Column(column) => self.sheet.column_width(column),
            };
            self.resize = Some(ResizeSession {
                handle,
                start: pointer,
                initial_size,
            });
            self.resize_press_consumed = true;
        }
        if ui.input(|input| input.key_pressed(egui::Key::Escape))
            && let Some(resize) = self.resize.take()
        {
            match resize.handle {
                ResizeHandle::Row(row) => self.dispatch(AppCommand::ResizeRow {
                    row,
                    height: resize.initial_size,
                }),
                ResizeHandle::Column(column) => self.dispatch(AppCommand::ResizeColumn {
                    column,
                    width: resize.initial_size,
                }),
            }
        }
        if let Some(resize) = self.resize
            && primary_down
            && let Some(pointer) = latest_pointer
        {
            let delta = pointer - resize.start;
            let size = match resize.handle {
                ResizeHandle::Row(_) => {
                    resized_dimension(resize.initial_size, delta.y, self.rendering.zoom())
                }
                ResizeHandle::Column(_) => {
                    resized_dimension(resize.initial_size, delta.x, self.rendering.zoom())
                }
            };
            match resize.handle {
                ResizeHandle::Row(row) => {
                    self.dispatch(AppCommand::ResizeRow { row, height: size });
                }
                ResizeHandle::Column(column) => {
                    self.dispatch(AppCommand::ResizeColumn {
                        column,
                        width: size,
                    });
                }
            }
        }
        let resizing_gesture = self.resize.is_some() || self.resize_press_consumed;

        if response.clicked()
            && !resizing_gesture
            && let Some(pointer) = response.interact_pointer_pos()
            && let Some(position) = self
                .rendering
                .hit_test_cell(pointer.x - rect.min.x, pointer.y - rect.min.y)
        {
            self.dispatch(AppCommand::Select(position));
            response.request_focus();
        }
        if response.double_clicked()
            && let Some(pointer) = response.interact_pointer_pos()
            && let Some(position) = self
                .rendering
                .hit_test_cell(pointer.x - rect.min.x, pointer.y - rect.min.y)
        {
            self.dispatch(AppCommand::Select(position));
            self.dispatch(AppCommand::BeginEdit(EditTarget::Cell, None));
        }
        if primary_released {
            self.resize = None;
            self.resize_press_consumed = false;
        }

        self.keyboard_navigation(ui, response.has_focus());
        self.plan_visible_region();
        if self.renderer_failed {
            ui.painter()
                .rect_filled(rect, 0.0, egui::Color32::from_rgb(56, 35, 35));
        } else {
            let editing_cell = self
                .editing
                .filter(|editing| editing.target == EditTarget::Cell)
                .map(|editing| editing.position);
            let frame = self.rendering.build_frame(&self.sheet, editing_cell);
            ui.painter().add(egui_wgpu::Callback::new_paint_callback(
                rect,
                SpreadsheetPaintCallback::new(
                    frame,
                    self.render_error_sender.clone(),
                    ui.ctx().clone(),
                ),
            ));
        }

        if let Some(editing) = self.editing
            && editing.target == EditTarget::Cell
            && let Some(cell) = self.rendering.visible_cell_rect(editing.position)
        {
            let cell_rect = egui::Rect::from_min_size(
                rect.min + egui::vec2(cell.x + 2.0, cell.y + 1.0),
                egui::vec2((cell.width - 4.0).max(20.0), (cell.height - 2.0).max(18.0)),
            )
            .intersect(rect);
            let edit_response = ui.put(
                cell_rect,
                egui::TextEdit::singleline(&mut self.edit_buffer)
                    .frame(egui::Frame::NONE)
                    .font(egui::FontId::proportional(14.0 * self.rendering.zoom()))
                    .margin(egui::Margin::symmetric(3, 0))
                    .id_source("cell_editor"),
            );
            if self.request_cell_focus {
                edit_response.request_focus();
                self.request_cell_focus = false;
            }
            if ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                let _ = self.commit_edit(true);
            } else if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                self.cancel_edit();
            }
        }
    }

    fn scrollbars_ui(
        &mut self,
        ui: &mut egui::Ui,
        horizontal_rect: egui::Rect,
        vertical_rect: egui::Rect,
        outer_rect: egui::Rect,
    ) {
        let body = self.rendering.grid_body_rect();
        let enabled = self.close_state == CloseState::Open;
        let horizontal_delta = infinite_scrollbar(
            ui,
            horizontal_rect,
            ui.id().with("horizontal_scrollbar"),
            ScrollbarAxis::Horizontal,
            &mut self.horizontal_scrollbar,
            self.rendering.is_at_horizontal_start(),
            body.width,
            enabled,
        );
        let vertical_delta = infinite_scrollbar(
            ui,
            vertical_rect,
            ui.id().with("vertical_scrollbar"),
            ScrollbarAxis::Vertical,
            &mut self.vertical_scrollbar,
            self.rendering.is_at_vertical_start(),
            body.height,
            enabled,
        );
        if horizontal_delta != 0.0 || vertical_delta != 0.0 {
            self.dispatch(AppCommand::PanBy {
                x: horizontal_delta,
                y: vertical_delta,
            });
        }

        let corner = egui::Rect::from_min_max(
            egui::pos2(horizontal_rect.max.x, vertical_rect.max.y),
            outer_rect.max,
        );
        ui.painter()
            .rect_filled(corner, 0.0, ui.visuals().extreme_bg_color);
    }

    fn chrome(&mut self, ui: &mut egui::Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.button("Save").clicked() {
                    self.schedule_writeback();
                    ui.close();
                }
                if ui.button("Quit").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    ui.close();
                }
            });
            ui.menu_button("Edit", |ui| {
                if ui.button("Edit cell (F2)").clicked() {
                    self.begin_edit(EditTarget::Cell, None);
                    ui.close();
                }
                if ui.button("Clear cell").clicked() {
                    self.dispatch(AppCommand::ClearCell);
                    ui.close();
                }
            });
            ui.menu_button("View", |ui| {
                for (label, zoom) in [("50%", 0.5), ("100%", 1.0), ("150%", 1.5), ("200%", 2.0)] {
                    if ui.button(label).clicked() {
                        self.dispatch(AppCommand::SetZoom(zoom));
                        ui.close();
                    }
                }
            });
        });
        ui.horizontal(|ui| {
            if ui.button("Up").on_hover_text("Move up").clicked() {
                self.dispatch(AppCommand::MoveSelection {
                    rows: -1,
                    columns: 0,
                });
            }
            if ui.button("Down").on_hover_text("Move down").clicked() {
                self.dispatch(AppCommand::MoveSelection {
                    rows: 1,
                    columns: 0,
                });
            }
            if ui.button("Edit").clicked() {
                self.begin_edit(EditTarget::Cell, None);
            }
            ui.separator();
            ui.label(format!("Zoom: {:.0}%", self.rendering.zoom() * 100.0));
        });
        self.formula_bar(ui);
        ui.separator();
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let stats = self.sheet.cache_stats();
        ui.horizontal(|ui| {
            ui.label(&self.status_message);
            ui.separator();
            ui.label(format!(
                "Cell: {}:{}",
                self.sheet.active_cell().row + 1,
                self.sheet.active_cell().column + 1
            ));
            ui.separator();
            ui.label(format!(
                "Cache: {} chunks / {} KiB",
                stats.resident_chunks,
                stats.resident_bytes / 1024
            ));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(format!("{:.0}%", self.rendering.zoom() * 100.0));
            });
        });
    }
}

impl eframe::App for SpreadsheetApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.process_events(ctx);
        if ctx.input(|input| input.viewport().close_requested()) && !self.allow_close {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.begin_close();
        }
        if self.close_requested && self.close_state == CloseState::Open && self.pending.is_none() {
            self.begin_close();
        }
        if self.storage_disconnected && self.close_state != CloseState::Stopping {
            self.request_worker_stop();
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ui.vertical(|ui| {
            self.chrome(ui);
            let grid_height = (ui.available_height() - STATUS_HEIGHT).max(1.0);
            self.grid_ui(ui, grid_height);
            self.status_bar(ui);
        });
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.94, 0.95, 0.97, 1.0]
    }

    fn on_exit(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = self.storage.submit(StorageCommand::Shutdown);
            if let Err(error) = worker.join() {
                tracing::error!(%error, "storage worker shutdown failed");
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseState {
    Open,
    Writing(FlushId),
    Flushing(FlushId),
    Stopping,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditTarget {
    Formula,
    Cell,
}

#[derive(Debug, Clone, Copy)]
struct Editing {
    position: CellPosition,
    target: EditTarget,
}

#[derive(Debug, Clone)]
enum PendingAction {
    BeginEdit {
        position: CellPosition,
        target: EditTarget,
        replacement: Option<String>,
    },
    Commit {
        position: CellPosition,
        text: String,
        move_down: bool,
    },
}

impl PendingAction {
    const fn position(&self) -> CellPosition {
        match self {
            Self::BeginEdit { position, .. } | Self::Commit { position, .. } => *position,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ResizeSession {
    handle: ResizeHandle,
    start: egui::Pos2,
    initial_size: f32,
}

#[derive(Debug, Default)]
struct InfiniteScrollbarState {
    position: f32,
    grab_offset: Option<f32>,
}

#[derive(Debug, Clone, Copy)]
enum ScrollbarAxis {
    Horizontal,
    Vertical,
}

impl ScrollbarAxis {
    fn coordinate(self, position: egui::Pos2) -> f32 {
        match self {
            Self::Horizontal => position.x,
            Self::Vertical => position.y,
        }
    }

    fn start(self, rect: egui::Rect) -> f32 {
        self.coordinate(rect.min)
    }

    fn length(self, rect: egui::Rect) -> f32 {
        match self {
            Self::Horizontal => rect.width(),
            Self::Vertical => rect.height(),
        }
    }

    fn handle_rect(self, track: egui::Rect, start: f32, length: f32) -> egui::Rect {
        match self {
            Self::Horizontal => egui::Rect::from_min_max(
                egui::pos2(start, track.min.y),
                egui::pos2(start + length, track.max.y),
            ),
            Self::Vertical => egui::Rect::from_min_max(
                egui::pos2(track.min.x, start),
                egui::pos2(track.max.x, start + length),
            ),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn infinite_scrollbar(
    ui: &mut egui::Ui,
    track: egui::Rect,
    id: egui::Id,
    axis: ScrollbarAxis,
    state: &mut InfiniteScrollbarState,
    at_start: bool,
    viewport_extent: f32,
    enabled: bool,
) -> f64 {
    let sense = if enabled {
        egui::Sense::click_and_drag()
    } else {
        egui::Sense::hover()
    };
    let response = ui.interact(track, id, sense);
    let track_length = axis.length(track);
    if track_length <= 0.0 || !track_length.is_finite() {
        state.grab_offset = None;
        return 0.0;
    }

    let handle_length = (track_length * SCROLLBAR_HANDLE_FRACTION)
        .max(SCROLLBAR_THICKNESS * 2.0)
        .min(track_length);
    let travel = (track_length - handle_length).max(0.0);
    let pointer_down = enabled && response.is_pointer_button_down_on();
    if !pointer_down {
        state.grab_offset = None;
        state.position = if at_start { 0.0 } else { 0.5 };
    }

    let previous_position = state.position;
    let previous_start = axis.start(track) + state.position * travel;
    let previous_handle = axis.handle_rect(track, previous_start, handle_length);
    if pointer_down
        && travel > 0.0
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let pointer_coordinate = axis.coordinate(pointer);
        let grab_offset = *state.grab_offset.get_or_insert_with(|| {
            if previous_handle.contains(pointer) {
                pointer_coordinate - previous_start
            } else {
                handle_length * 0.5
            }
        });
        let next_start =
            (pointer_coordinate - grab_offset).clamp(axis.start(track), axis.start(track) + travel);
        state.position = ((next_start - axis.start(track)) / travel).clamp(0.0, 1.0);
    }

    let handle_start = axis.start(track) + state.position * travel;
    let handle = axis
        .handle_rect(track, handle_start, handle_length)
        .shrink2(match axis {
            ScrollbarAxis::Horizontal => egui::vec2(1.0, 2.0),
            ScrollbarAxis::Vertical => egui::vec2(2.0, 1.0),
        });
    let visuals = ui.visuals();
    ui.painter()
        .rect_filled(track, 0.0, visuals.extreme_bg_color);
    let widget_visuals = if pointer_down {
        &visuals.widgets.active
    } else if response
        .hover_pos()
        .is_some_and(|pointer| handle.contains(pointer))
    {
        &visuals.widgets.hovered
    } else {
        &visuals.widgets.inactive
    };
    ui.painter()
        .rect_filled(handle, widget_visuals.corner_radius, widget_visuals.bg_fill);
    if response.hovered() {
        ui.ctx().set_cursor_icon(if pointer_down {
            egui::CursorIcon::Grabbing
        } else {
            egui::CursorIcon::Grab
        });
    }

    scrollbar_pan_delta(state.position - previous_position, viewport_extent)
}

fn scrollbar_pan_delta(position_delta: f32, viewport_extent: f32) -> f64 {
    if !position_delta.is_finite() || !viewport_extent.is_finite() || viewport_extent <= 0.0 {
        return 0.0;
    }
    f64::from(position_delta) * SCROLLBAR_VIRTUAL_PAGES * f64::from(viewport_extent)
}

fn take_navigation(input: &mut egui::InputState, grid_has_focus: bool) -> Option<Navigation> {
    let modifiers = egui::Modifiers::NONE;
    if input.consume_key(modifiers, egui::Key::ArrowUp) {
        Some(Navigation::Move(-1, 0))
    } else if input.consume_key(modifiers, egui::Key::ArrowDown) {
        Some(Navigation::Move(1, 0))
    } else if input.consume_key(modifiers, egui::Key::ArrowLeft) {
        Some(Navigation::Move(0, -1))
    } else if input.consume_key(modifiers, egui::Key::ArrowRight) {
        Some(Navigation::Move(0, 1))
    } else if !grid_has_focus {
        None
    } else if input.consume_key(modifiers, egui::Key::Enter) {
        Some(Navigation::Move(1, 0))
    } else if input.consume_key(modifiers, egui::Key::F2) {
        Some(Navigation::Edit)
    } else if input.consume_key(modifiers, egui::Key::Backspace)
        || input.consume_key(modifiers, egui::Key::Delete)
    {
        Some(Navigation::Clear)
    } else {
        input.events.iter().find_map(|event| match event {
            egui::Event::Text(text)
                if !input.modifiers.command && !text.chars().any(char::is_control) =>
            {
                Some(Navigation::Replace(text.clone()))
            }
            _ => None,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Navigation {
    Move(i64, i64),
    Edit,
    Clear,
    Replace(String),
}

enum AppCommand {
    PanBy { x: f64, y: f64 },
    SetZoom(f32),
    Select(CellPosition),
    MoveSelection { rows: i64, columns: i64 },
    BeginEdit(EditTarget, Option<String>),
    ClearCell,
    ResizeRow { row: u64, height: f32 },
    ResizeColumn { column: u64, width: f32 },
}

fn resized_dimension(initial_size: f32, pointer_delta: f32, zoom: f32) -> f32 {
    let zoom = if zoom.is_finite() && zoom > 0.0 {
        zoom
    } else {
        1.0
    };
    (initial_size + pointer_delta / zoom).max(MIN_RESIZABLE_DIMENSION)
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

fn cell_input_text(cell: &spreadsheet_core::Cell) -> String {
    match &cell.value {
        spreadsheet_core::CellValue::Text(text) => text.clone(),
        spreadsheet_core::CellValue::Number(number) => number.to_string(),
    }
}

fn populate_demonstration_data(sheet: &mut VirtualSheet) -> Result<(), SheetError> {
    let _ = sheet.commit_input(CellPosition::new(0, 0), "Spreadsheet Renderer")?;
    let _ = sheet.commit_input(CellPosition::new(1, 0), "123.45")?;
    let _ = sheet.commit_input(CellPosition::new(1, 1), "Editable")?;
    let _ = sheet.commit_input(CellPosition::new(3, 2), "Rust + eframe + wgpu")?;
    Ok(())
}

fn workbook_path() -> PathBuf {
    std::env::var_os(WORKBOOK_PATH_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_WORKBOOK_FILE))
}

#[cfg(test)]
mod tests {
    use super::{
        CloseState, MIN_RESIZABLE_DIMENSION, Navigation, resized_dimension, scrollbar_pan_delta,
        submit_close_flush_if_ready, take_navigation,
    };
    use spreadsheet_core::{CacheConfig, CellPosition, VirtualSheet};
    use spreadsheet_storage::{StorageCommand, StoragePort, StorageSubmitError};
    use std::cell::RefCell;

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
    fn close_flush_waits_for_write_acknowledgements() {
        let mut sheet = VirtualSheet::new(CacheConfig::default());
        sheet
            .commit_input(CellPosition::new(0, 0), "close me")
            .unwrap();
        sheet.begin_closing().unwrap();
        let write = sheet.take_writeback_plan().unwrap();
        let storage = RecordingStorage::default();
        let mut state = CloseState::Writing(17);
        assert!(!submit_close_flush_if_ready(&sheet, &storage, &mut state).unwrap());
        sheet.acknowledge_write(write.request_id);
        assert!(submit_close_flush_if_ready(&sheet, &storage, &mut state).unwrap());
        assert_eq!(state, CloseState::Flushing(17));
    }

    #[test]
    fn resize_delta_is_unzoomed_and_clamped_to_a_usable_size() {
        assert_eq!(resized_dimension(24.0, 12.0, 2.0), 30.0);
        assert_eq!(
            resized_dimension(24.0, -100.0, 1.0),
            MIN_RESIZABLE_DIMENSION
        );
        assert_eq!(resized_dimension(24.0, 6.0, f32::NAN), 30.0);
    }

    #[test]
    fn arrow_navigation_does_not_require_grid_focus() {
        for (key, expected) in [
            (egui::Key::ArrowUp, Navigation::Move(-1, 0)),
            (egui::Key::ArrowDown, Navigation::Move(1, 0)),
            (egui::Key::ArrowLeft, Navigation::Move(0, -1)),
            (egui::Key::ArrowRight, Navigation::Move(0, 1)),
        ] {
            let context = egui::Context::default();
            let input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            };
            let mut navigation = None;
            let output = context.run_ui(input, |ui| {
                navigation = ui.input_mut(|input| take_navigation(input, false));
            });
            output.drop_without_applying_deltas();
            assert_eq!(navigation, Some(expected));
        }
    }

    #[test]
    fn virtual_scrollbar_drag_scales_to_viewport_pages() {
        assert_eq!(scrollbar_pan_delta(0.25, 600.0), 1_200.0);
        assert_eq!(scrollbar_pan_delta(-0.5, 200.0), -800.0);
        assert_eq!(scrollbar_pan_delta(f32::NAN, 200.0), 0.0);
        assert_eq!(scrollbar_pan_delta(0.5, 0.0), 0.0);
    }
}
