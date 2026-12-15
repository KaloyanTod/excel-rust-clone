//! The eframe/egui shell. It translates input into session commands, paints
//! the grid through the renderer, and owns only widget-level state (resize
//! drags, scrollbars, focus). The workbook lives on the engine thread; the
//! session is the screen's side of it.

use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver},
};

use eframe::egui;
use spreadsheet_core::{CellPosition, EngineEvent, Selection, SheetView};
use spreadsheet_engine::{EngineConfig, EngineHandle, StorageStart, spawn_engine};
use spreadsheet_renderer::{
    CELL_TEXT_PADDING, GridOverlay, RendererController, ResizeHandle, cell_font, column_label,
};
use spreadsheet_session::{CloseState, EditTarget, WorkbookSession};
use spreadsheet_storage::spawn_native_worker_for_path;

const DEFAULT_WORKBOOK_FILE: &str = "workbook.redb";
const WORKBOOK_PATH_ENV: &str = "EXCEL_RUST_WORKBOOK";
const STATUS_HEIGHT: f32 = 24.0;
const MIN_RESIZABLE_DIMENSION: f32 = 1.0;
const SCROLLBAR_THICKNESS: f32 = 14.0;
const SCROLLBAR_HANDLE_FRACTION: f32 = 0.14;
const SCROLLBAR_VIRTUAL_PAGES: f64 = 8.0;
const EDITOR_INSET: f32 = 2.0;

pub struct SpreadsheetApp {
    session: WorkbookSession,
    engine: Option<EngineHandle>,
    engine_events: Receiver<Vec<EngineEvent>>,
    rendering: RendererController,
    resize: Option<ResizeSession>,
    resize_press_consumed: bool,
    drag_selecting: bool,
    focused_editor: Option<CellPosition>,
    return_focus_to_grid: bool,
    horizontal_scrollbar: InfiniteScrollbarState,
    vertical_scrollbar: InfiniteScrollbarState,
    exit_sent: bool,
}

impl SpreadsheetApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        cc.egui_ctx.set_theme(egui::Theme::Light);
        // Ctrl+- and Ctrl++ belong to row deletion and insertion, as in
        // Excel; spreadsheet zoom stays on Ctrl+wheel and the View menu.
        cc.egui_ctx
            .options_mut(|options| options.zoom_with_keyboard = false);
        let (event_sender, engine_events) = mpsc::channel();
        let repaint = cc.egui_ctx.clone();
        let path = workbook_path();
        let engine = spawn_engine(
            EngineConfig {
                seed_new_workbook: demonstration_cells(),
                ..EngineConfig::default()
            },
            move |events| {
                let (port, worker) =
                    spawn_native_worker_for_path(path, move |event| events.send(event))?;
                Ok(StorageStart {
                    port: Box::new(port),
                    join: Box::new(move || {
                        if let Err(error) = worker.join() {
                            tracing::error!(%error, "storage worker stopped with an error");
                        }
                    }),
                })
            },
            move |batch| {
                if event_sender.send(batch).is_ok() {
                    tracing::trace!(repaint_reason = "engine events", "requesting repaint");
                    repaint.request_repaint();
                }
            },
        )?;
        let session = WorkbookSession::new();
        let rendering = RendererController::new(session.sheet());
        Ok(Self {
            session,
            engine: Some(engine),
            engine_events,
            rendering,
            resize: None,
            resize_press_consumed: false,
            drag_selecting: false,
            focused_editor: None,
            return_focus_to_grid: false,
            horizontal_scrollbar: InfiniteScrollbarState::default(),
            vertical_scrollbar: InfiniteScrollbarState::default(),
            exit_sent: false,
        })
    }

    /// Applies scroll and geometry requests produced by session commands.
    fn apply_view_requests(&mut self) {
        if self.session.take_geometry_changed() {
            let _ = self.rendering.sheet_geometry_changed(self.session.sheet());
        }
        if let Some(position) = self.session.take_reveal() {
            let _ = self
                .rendering
                .ensure_cell_visible(self.session.sheet(), position);
        }
    }

    fn exit_if_ready(&mut self, ctx: &egui::Context) {
        if self.exit_sent || !self.session.ready_to_exit() {
            return;
        }
        if let Some(engine) = self.engine.take() {
            engine.join();
        }
        self.exit_sent = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn keyboard(&mut self, ui: &egui::Ui, grid_has_focus: bool) {
        if self.session.editing().is_some()
            || ui.ctx().text_edit_focused()
            || ui.ctx().any_popup_open()
        {
            return;
        }
        match ui.input_mut(|input| take_navigation(input, grid_has_focus)) {
            Some(Navigation::Move(rows, columns, extend)) => {
                self.session.move_selection(rows, columns, extend);
            }
            Some(Navigation::Edit) => self.session.begin_edit(EditTarget::Cell, None),
            Some(Navigation::Clear) => self.session.clear_selection(),
            Some(Navigation::Replace(text)) => {
                self.session.begin_edit(EditTarget::Cell, Some(text));
            }
            Some(Navigation::Undo) => self.session.undo(),
            Some(Navigation::Redo) => self.session.redo(),
            Some(Navigation::InsertRows) => self.session.insert_rows(),
            Some(Navigation::DeleteRows) => self.session.delete_rows(),
            None => {}
        }
    }

    fn formula_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.add_sized(
                [96.0, 24.0],
                egui::Label::new(selection_label(self.session.selection())).selectable(false),
            );
            ui.separator();
            ui.label("fx");
            let editing = self.session.editing();
            let formula_active = editing.is_some_and(|edit| edit.target == EditTarget::Formula);
            let enabled = self.session.accepts_edits() && (editing.is_none() || formula_active);
            let response = ui.add_enabled(
                enabled,
                egui::TextEdit::singleline(self.session.edit_buffer_mut())
                    .desired_width(f32::INFINITY)
                    .id_salt("formula_editor"),
            );
            if response.gained_focus() && editing.is_none() {
                self.session.begin_edit(EditTarget::Formula, None);
            }
            if formula_active && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                let _ = self.session.commit_edit(false);
                response.surrender_focus();
                self.return_focus_to_grid = true;
            } else if formula_active && ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                self.session.cancel_edit();
                response.surrender_focus();
                self.return_focus_to_grid = true;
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
        if std::mem::take(&mut self.return_focus_to_grid) {
            response.request_focus();
        }
        let _ = self.rendering.resize(
            self.session.sheet(),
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

        let local = |position: egui::Pos2| position - rect.min;
        let resize_handle = response.hover_pos().and_then(|position| {
            let position = local(position);
            self.rendering
                .hit_test_resize_handle(position.x, position.y)
        });
        let (primary_pressed, primary_down, primary_released, latest_pointer, shift) =
            ui.input(|input| {
                (
                    input.pointer.button_pressed(egui::PointerButton::Primary),
                    input.pointer.button_down(egui::PointerButton::Primary),
                    input.pointer.button_released(egui::PointerButton::Primary),
                    input.pointer.latest_pos(),
                    input.modifiers.shift,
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
            self.wheel(ui);
        }

        let accepts_edits = self.session.accepts_edits();
        if primary_pressed
            && accepts_edits
            && self.resize.is_none()
            && let (Some(handle), Some(pointer)) = (resize_handle, latest_pointer)
        {
            let _ = self.session.commit_edit(false);
            let initial_size = match handle {
                ResizeHandle::Row(row) => self.session.sheet().row_height(row),
                ResizeHandle::Column(column) => self.session.sheet().column_width(column),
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
            self.resize_to(resize.handle, resize.initial_size);
        }
        if let Some(resize) = self.resize
            && primary_down
            && let Some(pointer) = latest_pointer
        {
            let delta = pointer - resize.start;
            let pointer_delta = match resize.handle {
                ResizeHandle::Row(_) => delta.y,
                ResizeHandle::Column(_) => delta.x,
            };
            let size = resized_dimension(resize.initial_size, pointer_delta, self.rendering.zoom());
            self.resize_to(resize.handle, size);
        }
        let resizing = self.resize.is_some() || self.resize_press_consumed;

        if primary_pressed
            && !resizing
            && response.hovered()
            && let Some(pointer) = latest_pointer
        {
            let position = local(pointer);
            if let Some(cell) = self.rendering.hit_test_cell(position.x, position.y) {
                if shift {
                    self.session.extend_selection_to(cell);
                } else {
                    self.session.select(cell);
                }
                self.drag_selecting = true;
                response.request_focus();
            }
        }
        if self.drag_selecting
            && primary_down
            && !primary_pressed
            && let Some(pointer) = latest_pointer
        {
            let position = local(pointer);
            if let Some(cell) = self.rendering.hit_test_cell(position.x, position.y) {
                self.session.extend_selection_to(cell);
            }
        }
        if response.double_clicked() && !resizing {
            self.session.begin_edit(EditTarget::Cell, None);
        }
        if primary_released {
            self.resize = None;
            self.resize_press_consumed = false;
            self.drag_selecting = false;
        }

        self.keyboard(ui, response.has_focus());
        self.apply_view_requests();

        let metrics = self.rendering.prepare_frame(self.session.sheet());
        self.session.plan_visible_region(metrics.region);

        let editing_cell = self
            .session
            .editing()
            .filter(|editing| editing.target == EditTarget::Cell)
            .map(|editing| editing.position);
        let overlay = GridOverlay {
            selection: self.session.selection(),
            editing_cell,
        };
        let _ = self
            .rendering
            .paint(&ui.painter_at(rect), rect, self.session.sheet(), &overlay);

        self.cell_editor(ui, rect);
    }

    fn cell_editor(&mut self, ui: &mut egui::Ui, grid: egui::Rect) {
        let Some(editing) = self
            .session
            .editing()
            .filter(|editing| editing.target == EditTarget::Cell)
        else {
            self.focused_editor = None;
            return;
        };
        let Some(cell) = self.rendering.visible_cell_rect(editing.position) else {
            return;
        };
        let zoom = self.rendering.zoom();
        let cell_rect = egui::Rect::from_min_size(
            grid.min + egui::vec2(cell.x + EDITOR_INSET, cell.y + 1.0),
            egui::vec2(
                (cell.width - EDITOR_INSET * 2.0).max(20.0),
                (cell.height - 2.0).max(18.0),
            ),
        )
        .intersect(grid);
        // Align the editor's text with the grid's text: same font, and the
        // margin plus inset equals the renderer's cell padding.
        let margin = (CELL_TEXT_PADDING * zoom - EDITOR_INSET).clamp(0.0, 127.0) as i8;
        let response = ui.put(
            cell_rect,
            egui::TextEdit::singleline(self.session.edit_buffer_mut())
                .frame(egui::Frame::NONE)
                .font(cell_font(zoom))
                .margin(egui::Margin::symmetric(margin, 0))
                .id_salt("cell_editor"),
        );
        if self.focused_editor != Some(editing.position) {
            response.request_focus();
            self.focused_editor = Some(editing.position);
        }
        if ui.input(|input| input.key_pressed(egui::Key::Enter)) {
            let _ = self.session.commit_edit(true);
            self.return_focus_to_grid = true;
        } else if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.session.cancel_edit();
            self.return_focus_to_grid = true;
        }
        self.apply_view_requests();
    }

    fn wheel(&mut self, ui: &egui::Ui) {
        let (scroll, zoom_delta, shift) = ui.input(|input| {
            (
                input.smooth_scroll_delta(),
                input.zoom_delta(),
                input.modifiers.shift,
            )
        });
        if zoom_delta != 1.0 {
            self.set_zoom(self.rendering.zoom() * zoom_delta);
        } else if scroll != egui::Vec2::ZERO {
            let (x, y) = if shift {
                (scroll.x + scroll.y, 0.0)
            } else {
                (scroll.x, scroll.y)
            };
            let _ = self
                .rendering
                .pan_by(self.session.sheet(), f64::from(-x), f64::from(-y));
        }
    }

    fn set_zoom(&mut self, zoom: f32) {
        let anchor = self.session.active_cell();
        let _ = self.rendering.set_zoom(self.session.sheet(), zoom, anchor);
    }

    fn resize_to(&mut self, handle: ResizeHandle, size: f32) {
        let _ = match handle {
            ResizeHandle::Row(row) => self.session.set_row_height(row, size),
            ResizeHandle::Column(column) => self.session.set_column_width(column, size),
        };
        self.apply_view_requests();
    }

    fn scrollbars_ui(
        &mut self,
        ui: &mut egui::Ui,
        horizontal_rect: egui::Rect,
        vertical_rect: egui::Rect,
        outer_rect: egui::Rect,
    ) {
        let body = self.rendering.grid_body_rect();
        let enabled = self.session.close_state() == CloseState::Open;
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
            let _ = self
                .rendering
                .pan_by(self.session.sheet(), horizontal_delta, vertical_delta);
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
                if ui.button("Save    Ctrl+S").clicked() {
                    self.save();
                    ui.close();
                }
                if ui.button("Quit").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    ui.close();
                }
            });
            ui.menu_button("Edit", |ui| {
                if ui
                    .add_enabled(self.session.can_undo(), egui::Button::new("Undo    Ctrl+Z"))
                    .clicked()
                {
                    self.session.undo();
                    ui.close();
                }
                if ui
                    .add_enabled(self.session.can_redo(), egui::Button::new("Redo    Ctrl+Y"))
                    .clicked()
                {
                    self.session.redo();
                    ui.close();
                }
                ui.separator();
                if ui.button("Edit cell    F2").clicked() {
                    self.session.begin_edit(EditTarget::Cell, None);
                    ui.close();
                }
                if ui.button("Clear    Delete").clicked() {
                    self.session.clear_selection();
                    ui.close();
                }
                ui.separator();
                if ui.button("Insert rows above    Ctrl+Shift+=").clicked() {
                    self.session.insert_rows();
                    ui.close();
                }
                if ui.button("Insert columns left").clicked() {
                    self.session.insert_columns();
                    ui.close();
                }
                if ui.button("Delete rows    Ctrl+-").clicked() {
                    self.session.delete_rows();
                    ui.close();
                }
                if ui.button("Delete columns").clicked() {
                    self.session.delete_columns();
                    ui.close();
                }
            });
            ui.menu_button("View", |ui| {
                for (label, zoom) in [("50%", 0.5), ("100%", 1.0), ("150%", 1.5), ("200%", 2.0)] {
                    if ui.button(label).clicked() {
                        self.set_zoom(zoom);
                        ui.close();
                    }
                }
            });
        });
        ui.horizontal(|ui| {
            if ui
                .add_enabled(self.session.can_undo(), egui::Button::new("Undo"))
                .clicked()
            {
                self.session.undo();
            }
            if ui
                .add_enabled(self.session.can_redo(), egui::Button::new("Redo"))
                .clicked()
            {
                self.session.redo();
            }
            ui.separator();
            ui.label(format!("Zoom: {:.0}%", self.rendering.zoom() * 100.0));
        });
        self.formula_bar(ui);
        ui.separator();
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let totals = self
            .session
            .selection_stats()
            .and_then(|stats| stats.status_text());
        let stats = self.session.engine_state();
        ui.horizontal(|ui| {
            ui.label(self.session.status());
            ui.separator();
            ui.label(selection_label(self.session.selection()));
            ui.separator();
            ui.label(format!(
                "Cache: {} chunks / {} KiB",
                stats.resident_chunks,
                stats.resident_bytes / 1024
            ));
            if stats.unreadable_chunks > 0 {
                ui.separator();
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    format!("{} unreadable chunks", stats.unreadable_chunks),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(format!("{:.0}%", self.rendering.zoom() * 100.0));
                if let Some(totals) = totals {
                    ui.separator();
                    ui.label(totals);
                }
                if stats.unsaved {
                    ui.separator();
                    ui.label("Unsaved changes");
                }
            });
        });
    }

    fn save(&mut self) {
        let _ = self.session.commit_edit(false);
        self.session.save();
    }

    /// Hands this frame's commands to the engine thread.
    fn send_commands(&mut self) {
        let commands = self.session.take_commands();
        let Some(engine) = &self.engine else {
            return;
        };
        for command in commands {
            if !engine.send(command) {
                tracing::error!("the engine thread has stopped");
                break;
            }
        }
    }
}

impl eframe::App for SpreadsheetApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(batch) = self.engine_events.try_recv() {
            self.session.apply_events(batch);
        }
        if ctx.input(|input| input.viewport().close_requested())
            && !self.exit_sent
            && !self.session.ready_to_exit()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.session.request_close();
        }
        self.send_commands();
        self.apply_view_requests();
        self.exit_if_ready(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if ui.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::S)) {
            self.save();
        }
        ui.vertical(|ui| {
            self.chrome(ui);
            let grid_height = (ui.available_height() - STATUS_HEIGHT).max(1.0);
            self.grid_ui(ui, grid_height);
            self.status_bar(ui);
        });
        // The engine wakes the screen when it has something to show.
        self.send_commands();
        self.exit_if_ready(ui.ctx());
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.94, 0.95, 0.97, 1.0]
    }

    fn on_exit(&mut self) {
        // Dropping the handle asks the engine to save and close on its own.
        self.engine = None;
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

/// Maps keyboard input to a grid command.
///
/// egui shortcut patterns ignore extra Shift/Alt, so the more specific
/// patterns (Shift+Arrow, Ctrl+Shift+Z) are tested before the plain ones.
fn take_navigation(input: &mut egui::InputState, grid_has_focus: bool) -> Option<Navigation> {
    use egui::{Key, Modifiers};

    const ARROWS: [(Key, i64, i64); 4] = [
        (Key::ArrowUp, -1, 0),
        (Key::ArrowDown, 1, 0),
        (Key::ArrowLeft, 0, -1),
        (Key::ArrowRight, 0, 1),
    ];
    if input.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z)
        || input.consume_key(Modifiers::COMMAND, Key::Y)
    {
        return Some(Navigation::Redo);
    }
    if input.consume_key(Modifiers::COMMAND, Key::Z) {
        return Some(Navigation::Undo);
    }
    // Excel: Ctrl++ (Ctrl+Shift+= on most layouts) inserts, Ctrl+- deletes.
    if input.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Equals)
        || input.consume_key(Modifiers::COMMAND, Key::Plus)
    {
        return Some(Navigation::InsertRows);
    }
    if input.consume_key(Modifiers::COMMAND, Key::Minus) {
        return Some(Navigation::DeleteRows);
    }
    for (key, rows, columns) in ARROWS {
        if input.consume_key(Modifiers::SHIFT, key) {
            return Some(Navigation::Move(rows, columns, true));
        }
    }
    for (key, rows, columns) in ARROWS {
        if input.consume_key(Modifiers::NONE, key) {
            return Some(Navigation::Move(rows, columns, false));
        }
    }
    if !grid_has_focus {
        return None;
    }
    if input.consume_key(Modifiers::NONE, Key::Enter) {
        Some(Navigation::Move(1, 0, false))
    } else if input.consume_key(Modifiers::NONE, Key::F2) {
        Some(Navigation::Edit)
    } else if input.consume_key(Modifiers::NONE, Key::Backspace)
        || input.consume_key(Modifiers::NONE, Key::Delete)
    {
        Some(Navigation::Clear)
    } else if input.modifiers.command {
        None
    } else {
        // Several characters can arrive in one frame before the editor has
        // focus; all of them become the replacement text.
        let typed = input
            .events
            .iter()
            .filter_map(|event| match event {
                egui::Event::Text(text) if !text.chars().any(char::is_control) => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect::<String>();
        (!typed.is_empty()).then_some(Navigation::Replace(typed))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Navigation {
    /// Rows, columns, and whether to extend the selection.
    Move(i64, i64, bool),
    Edit,
    Clear,
    Replace(String),
    Undo,
    Redo,
    InsertRows,
    DeleteRows,
}

fn cell_label(position: CellPosition) -> String {
    column_label(position.column).map_or_else(
        |_| format!("R{}C{}", position.row.saturating_add(1), position.column),
        |column| format!("{column}{}", position.row.saturating_add(1)),
    )
}

fn selection_label(selection: Selection) -> String {
    let range = selection.range();
    let first = CellPosition::new(range.start_row, range.start_column);
    if selection.is_single() {
        cell_label(first)
    } else {
        let last = CellPosition::new(range.end_row - 1, range.end_column - 1);
        format!("{}:{}", cell_label(first), cell_label(last))
    }
}

fn resized_dimension(initial_size: f32, pointer_delta: f32, zoom: f32) -> f32 {
    let zoom = if zoom.is_finite() && zoom > 0.0 {
        zoom
    } else {
        1.0
    };
    (initial_size + pointer_delta / zoom).max(MIN_RESIZABLE_DIMENSION)
}

fn demonstration_cells() -> Vec<(CellPosition, String)> {
    [
        ((0, 0), "Spreadsheet Renderer"),
        ((1, 0), "123.45"),
        ((1, 1), "Editable"),
        ((3, 2), "Rust + eframe + egui"),
    ]
    .into_iter()
    .map(|((row, column), text)| (CellPosition::new(row, column), text.to_owned()))
    .collect()
}

fn workbook_path() -> PathBuf {
    std::env::var_os(WORKBOOK_PATH_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_WORKBOOK_FILE))
}

#[cfg(test)]
mod tests {
    use super::{
        MIN_RESIZABLE_DIMENSION, Navigation, resized_dimension, scrollbar_pan_delta,
        selection_label, take_navigation,
    };
    use spreadsheet_core::{CellPosition, Selection};

    fn navigate(
        key: egui::Key,
        modifiers: egui::Modifiers,
        grid_has_focus: bool,
    ) -> Option<Navigation> {
        let context = egui::Context::default();
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        };
        let mut navigation = None;
        let output = context.run_ui(input, |ui| {
            navigation = ui.input_mut(|input| take_navigation(input, grid_has_focus));
        });
        output.drop_without_applying_deltas();
        navigation
    }

    #[test]
    fn arrow_navigation_does_not_require_grid_focus() {
        for (key, expected) in [
            (egui::Key::ArrowUp, Navigation::Move(-1, 0, false)),
            (egui::Key::ArrowDown, Navigation::Move(1, 0, false)),
            (egui::Key::ArrowLeft, Navigation::Move(0, -1, false)),
            (egui::Key::ArrowRight, Navigation::Move(0, 1, false)),
        ] {
            assert_eq!(navigate(key, egui::Modifiers::NONE, false), Some(expected));
        }
    }

    #[test]
    fn shift_arrows_extend_the_selection() {
        assert_eq!(
            navigate(egui::Key::ArrowDown, egui::Modifiers::SHIFT, false),
            Some(Navigation::Move(1, 0, true))
        );
        assert_eq!(
            navigate(egui::Key::ArrowLeft, egui::Modifiers::SHIFT, true),
            Some(Navigation::Move(0, -1, true))
        );
    }

    #[test]
    fn undo_and_redo_shortcuts_are_distinguished() {
        assert_eq!(
            navigate(egui::Key::Z, egui::Modifiers::COMMAND, false),
            Some(Navigation::Undo)
        );
        assert_eq!(
            navigate(
                egui::Key::Z,
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                false
            ),
            Some(Navigation::Redo)
        );
        assert_eq!(
            navigate(egui::Key::Y, egui::Modifiers::COMMAND, false),
            Some(Navigation::Redo)
        );
    }

    #[test]
    fn excel_shortcuts_insert_and_delete_rows() {
        assert_eq!(
            navigate(
                egui::Key::Equals,
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                false
            ),
            Some(Navigation::InsertRows)
        );
        assert_eq!(
            navigate(egui::Key::Plus, egui::Modifiers::COMMAND, false),
            Some(Navigation::InsertRows)
        );
        assert_eq!(
            navigate(egui::Key::Minus, egui::Modifiers::COMMAND, false),
            Some(Navigation::DeleteRows)
        );
    }

    #[test]
    fn delete_clears_only_when_the_grid_has_focus() {
        assert_eq!(
            navigate(egui::Key::Delete, egui::Modifiers::NONE, true),
            Some(Navigation::Clear)
        );
        assert_eq!(
            navigate(egui::Key::Delete, egui::Modifiers::NONE, false),
            None
        );
    }

    #[test]
    fn every_character_typed_in_one_frame_starts_the_edit() {
        let context = egui::Context::default();
        let input = egui::RawInput {
            events: vec![
                egui::Event::Text("h".to_owned()),
                egui::Event::Text("i".to_owned()),
            ],
            ..Default::default()
        };
        let mut navigation = None;
        let output = context.run_ui(input, |ui| {
            navigation = ui.input_mut(|input| take_navigation(input, true));
        });
        output.drop_without_applying_deltas();
        assert_eq!(navigation, Some(Navigation::Replace("hi".to_owned())));
    }

    #[test]
    fn selection_labels_use_a1_notation() {
        let single = Selection::single(CellPosition::new(0, 0));
        assert_eq!(selection_label(single), "A1");
        let range = single.extended_to(CellPosition::new(9, 27));
        assert_eq!(selection_label(range), "A1:AB10");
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
    fn virtual_scrollbar_drag_scales_to_viewport_pages() {
        assert_eq!(scrollbar_pan_delta(0.25, 600.0), 1_200.0);
        assert_eq!(scrollbar_pan_delta(-0.5, 200.0), -800.0);
        assert_eq!(scrollbar_pan_delta(f32::NAN, 200.0), 0.0);
        assert_eq!(scrollbar_pan_delta(0.5, 0.0), 0.0);
    }
}
