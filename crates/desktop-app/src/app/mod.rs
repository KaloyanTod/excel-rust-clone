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

    /// Shows the whole window and handles this frame's input. Tests call it
    /// without a real window.
    fn window(&mut self, ui: &mut egui::Ui) {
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
        self.window(ui);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.94, 0.95, 0.97, 1.0]
    }

    fn on_exit(&mut self) {
        // Dropping the handle asks the engine to save and close on its own.
        self.engine = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole window without a screen or an engine, on an empty workbook.
    struct Headless {
        app: SpreadsheetApp,
        context: egui::Context,
    }

    impl Headless {
        fn new() -> Self {
            let mut session = WorkbookSession::new();
            let active = CellPosition::new(0, 0);
            session.apply_events([EngineEvent::Opened { active }]);
            let empty = spreadsheet_core::ViewChunk::Empty;
            session.apply_events([EngineEvent::View {
                chunks: vec![(spreadsheet_core::ChunkKey::new(0, 0), empty)],
                dropped: Vec::new(),
            }]);
            let rendering = RendererController::new(session.sheet());
            let mut headless = Self {
                app: SpreadsheetApp {
                    session,
                    engine: None,
                    engine_events: mpsc::channel().1,
                    rendering,
                    resize: None,
                    resize_press_consumed: false,
                    drag_selecting: false,
                    focused_editor: None,
                    return_focus_to_grid: false,
                    name_box: NameBox::default(),
                    horizontal_scrollbar: InfiniteScrollbarState::default(),
                    vertical_scrollbar: InfiniteScrollbarState::default(),
                    exit_sent: false,
                },
                context: egui::Context::default(),
            };
            headless.frame(vec![]);
            headless
        }

        /// Handles events, then draws only as often as the window asks for, as
        /// eframe does.
        fn frame(&mut self, events: Vec<egui::Event>) {
            let mut again = self.draw(events);
            for _ in 0..20 {
                if !again {
                    return;
                }
                again = self.draw(vec![]);
            }
            panic!("an idle window must stop drawing");
        }

        /// Draws once; returns whether it wants to be drawn again at once.
        fn draw(&mut self, events: Vec<egui::Event>) -> bool {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1_000.0, 700.0),
                )),
                events,
                ..Default::default()
            };
            let output = self.context.run_ui(input, |ui| self.app.window(ui));
            let again = output
                .viewport_output
                .values()
                .any(|viewport| viewport.repaint_delay.is_zero());
            output.drop_without_applying_deltas();
            again
        }

        /// Clicks a cell in the middle of the grid and returns it.
        fn click_grid(&mut self) -> CellPosition {
            let pos = egui::pos2(500.0, 400.0);
            for pressed in [true, false] {
                self.frame(vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]);
            }
            self.active()
        }

        fn press(&mut self, key: egui::Key) {
            self.frame(vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]);
        }

        fn type_text(&mut self, text: &str) {
            for letter in text.chars() {
                self.frame(vec![egui::Event::Text(letter.to_string())]);
            }
        }

        fn active(&self) -> CellPosition {
            self.app.session.active_cell()
        }

        fn shown(&self, position: CellPosition) -> Option<String> {
            let cell = self.app.session.sheet().cell(position)?;
            Some(cell.value.display_text())
        }
    }

    #[test]
    fn arrow_keys_stay_in_the_grid() {
        let mut window = Headless::new();
        let start = window.click_grid();
        for (key, rows, columns) in [
            (egui::Key::ArrowUp, -3, 0),
            (egui::Key::ArrowLeft, -3, -3),
            (egui::Key::ArrowDown, 0, -3),
            (egui::Key::ArrowRight, 0, 0),
        ] {
            for _ in 0..3 {
                window.press(key);
            }
            let expected = Selection::single(start).moved_by(rows, columns).active();
            assert_eq!(window.active(), expected, "three times {key:?}");
            assert!(window.app.session.editing().is_none(), "{key:?} edits");
        }
    }

    #[test]
    fn values_can_be_typed_one_after_the_other() {
        let mut window = Headless::new();
        let first = window.click_grid();
        window.type_text("77");
        window.press(egui::Key::Enter);
        window.press(egui::Key::ArrowUp);
        window.press(egui::Key::ArrowUp);
        window.type_text("8");
        window.press(egui::Key::Enter);
        let above = CellPosition::new(first.row - 1, first.column);
        assert_eq!(window.shown(first).as_deref(), Some("77"));
        assert_eq!(window.shown(above).as_deref(), Some("8"));
    }

    #[test]
    fn after_going_to_a_cell_typing_fills_it() {
        let mut window = Headless::new();
        let _ = window.click_grid();
        for pressed in [true, false] {
            window.frame(vec![egui::Event::PointerButton {
                pos: egui::pos2(60.0, 58.0),
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }]);
        }
        window.type_text("c7");
        window.press(egui::Key::Enter);
        let c7 = CellPosition::new(6, 2);
        assert_eq!(window.active(), c7);
        window.type_text("5");
        window.press(egui::Key::Enter);
        assert_eq!(window.shown(c7).as_deref(), Some("5"));
    }
}
