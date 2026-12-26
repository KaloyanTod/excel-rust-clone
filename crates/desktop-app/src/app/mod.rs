//! The eframe/egui shell. It translates input into session commands, paints
//! the grid through the renderer, and owns only widget-level state (resize
//! drags, scrollbars, focus). The workbook lives on the engine thread; the
//! session is the screen's side of it.

mod chrome;
mod grid;
mod keys;
mod name_box;
mod scrollbar;
mod startup;

use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver},
};

use eframe::egui;
use spreadsheet_core::{Arrow, CellPosition, EngineEvent, Selection, SheetView};
use spreadsheet_engine::{EngineConfig, EngineHandle, StorageStart, spawn_engine};
use spreadsheet_renderer::{
    CELL_TEXT_PADDING, GridOverlay, RendererController, ResizeHandle, cell_font, column_label,
};
use spreadsheet_session::{CloseState, EditTarget, GridInput, WorkbookSession};
use spreadsheet_storage::spawn_native_worker_for_path;

use grid::ResizeSession;
use name_box::NameBox;
use scrollbar::{InfiniteScrollbarState, SCROLLBAR_THICKNESS};

/// Height kept free for the status bar, in points.
const STATUS_HEIGHT: f32 = 24.0;

/// The window. It owns the session (what the screen knows), the handle to the
/// engine thread (which owns the workbook), and state that only widgets need.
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
    name_box: NameBox,
    horizontal_scrollbar: InfiniteScrollbarState,
    vertical_scrollbar: InfiniteScrollbarState,
    exit_sent: bool,
}

impl SpreadsheetApp {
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

    /// Closes the window once a close was requested and the engine has stopped.
    /// Joining is short by then: the engine thread has nothing left to do.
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

    /// Commits an open editor and writes pending changes now.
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
