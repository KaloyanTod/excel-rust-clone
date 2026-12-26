//! [`WorkbookSession`]: the screen's side of the workbook.

mod input;

pub use input::GridInput;

use std::collections::VecDeque;

use spreadsheet_core::{
    Cell, CellPosition, CellRegion, CloseState, CommandSeq, DimensionAxis, EngineCommand,
    EngineEvent, EngineState, Selection, SelectionStats, UNREADABLE_STATUS, ViewAvailability,
    ViewCache,
};

/// Which widget owns an in-progress edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditTarget {
    /// The in-cell editor drawn over the grid.
    Cell,
    /// The formula bar.
    Formula,
}

/// The cell being edited and the widget editing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditSession {
    /// The cell being edited.
    pub position: CellPosition,
    /// Where the text is typed.
    pub target: EditTarget,
}

/// An edit that starts once the active cell's value arrives.
#[derive(Debug, Clone)]
struct PendingEdit {
    position: CellPosition,
    target: EditTarget,
    replacement: Option<String>,
}

/// The screen's side of an open workbook.
///
/// It owns the selection, the editor, and a [`ViewCache`] of what is shown,
/// and it never touches storage or the authoritative sheet. User actions
/// become [`EngineCommand`]s collected with [`Self::take_commands`]; the
/// engine's answers come back through [`Self::apply_events`]. A typed value
/// shows at once and stays shown until the engine has applied or refused it.
pub struct WorkbookSession {
    view: ViewCache,
    selection: Selection,
    editing: Option<EditSession>,
    edit_buffer: String,
    pending_edit: Option<PendingEdit>,
    /// The Ctrl+Arrow the engine has not answered, and whether it extends the
    /// selection.
    jump: Option<(CommandSeq, bool)>,
    /// Keys pressed after a jump or edit that still waits, in order.
    waiting: VecDeque<GridInput>,
    commands: Vec<EngineCommand>,
    next_seq: CommandSeq,
    visible: Option<CellRegion>,
    sent_view: Option<(Option<CellRegion>, Selection)>,
    state: EngineState,
    status: String,
    stats: Option<SelectionStats>,
    reveal: Option<CellPosition>,
    geometry_changed: bool,
    close_requested: bool,
    /// A close was sent and the engine has not reported it yet.
    close_pending: bool,
}

impl Default for WorkbookSession {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkbookSession {
    /// A session for a workbook the engine is opening.
    #[must_use]
    pub fn new() -> Self {
        Self {
            view: ViewCache::new(),
            selection: Selection::default(),
            editing: None,
            edit_buffer: String::new(),
            pending_edit: None,
            jump: None,
            waiting: VecDeque::new(),
            commands: Vec::new(),
            next_seq: 0,
            visible: None,
            sent_view: None,
            state: EngineState {
                accepts_edits: true,
                ..EngineState::default()
            },
            status: "Opening workbook...".to_owned(),
            stats: None,
            reveal: None,
            geometry_changed: false,
            close_requested: false,
            close_pending: false,
        }
    }

    // ----- Read access -------------------------------------------------

    /// What the grid paints from.
    #[must_use]
    pub const fn sheet(&self) -> &ViewCache {
        &self.view
    }

    /// The selected cell or range.
    #[must_use]
    pub const fn selection(&self) -> Selection {
        self.selection
    }

    /// The cell that typing goes into.
    #[must_use]
    pub const fn active_cell(&self) -> CellPosition {
        self.selection.active()
    }

    /// The edit in progress, if any.
    #[must_use]
    pub const fn editing(&self) -> Option<EditSession> {
        self.editing
    }

    /// The text shown in the formula bar and in-cell editor.
    #[must_use]
    pub fn edit_buffer(&self) -> &str {
        &self.edit_buffer
    }

    /// Mutable editor text for a text widget.
    pub fn edit_buffer_mut(&mut self) -> &mut String {
        &mut self.edit_buffer
    }

    /// The message for the status bar.
    #[must_use]
    pub fn status(&self) -> &str {
        &self.status
    }

    /// The engine's last reported state (undo, close, cache, unsaved work).
    #[must_use]
    pub const fn engine_state(&self) -> EngineState {
        self.state
    }

    /// Totals of the selection for the status bar; `None` for one cell.
    #[must_use]
    pub const fn selection_stats(&self) -> Option<SelectionStats> {
        self.stats
    }

    /// Returns whether an edit or a command is waiting for cells to load.
    #[must_use]
    pub const fn is_waiting_for_data(&self) -> bool {
        self.pending_edit.is_some() || self.state.waiting
    }

    /// Whether there is something to undo.
    #[must_use]
    pub const fn can_undo(&self) -> bool {
        self.state.can_undo
    }

    /// Whether there is something to redo.
    #[must_use]
    pub const fn can_redo(&self) -> bool {
        self.state.can_redo
    }

    /// Returns whether new edits are accepted.
    #[must_use]
    pub const fn accepts_edits(&self) -> bool {
        self.state.accepts_edits && !self.close_pending
    }

    /// How far the engine is with closing.
    #[must_use]
    pub const fn close_state(&self) -> CloseState {
        self.state.close
    }

    /// Returns whether the user asked to close and nothing remains to save.
    #[must_use]
    pub const fn ready_to_exit(&self) -> bool {
        self.close_requested && matches!(self.state.close, CloseState::Stopped)
    }

    /// Takes the cell the view should scroll to, if one was requested.
    pub fn take_reveal(&mut self) -> Option<CellPosition> {
        self.reveal.take()
    }

    /// Returns and clears whether row heights or column widths changed.
    pub fn take_geometry_changed(&mut self) -> bool {
        std::mem::take(&mut self.geometry_changed)
    }

    // ----- Talking to the engine ---------------------------------------

    /// Takes the commands produced since the last call, in order.
    pub fn take_commands(&mut self) -> Vec<EngineCommand> {
        std::mem::take(&mut self.commands)
    }

    /// Applies the engine's events in order.
    pub fn apply_events(&mut self, events: impl IntoIterator<Item = EngineEvent>) {
        for event in events {
            self.apply_event(event);
        }
        self.resume_pending_edit();
        self.run_waiting();
        self.sync_buffer();
    }

    /// Applies one event. The engine is always right about the workbook; only the
    /// selection and the editor belong to the screen.
    fn apply_event(&mut self, event: EngineEvent) {
        match event {
            EngineEvent::Opened { active } => {
                self.view.mark_open();
                self.selection = Selection::single(active);
                self.reveal = Some(active);
                self.geometry_changed = true;
                self.send_view();
            }
            EngineEvent::Geometry(geometry) => {
                self.view.set_geometry(*geometry);
                self.geometry_changed = true;
            }
            EngineEvent::Resized { axis, id, size } => {
                if self.view.resize(axis, id, size) {
                    self.geometry_changed = true;
                }
            }
            EngineEvent::View { chunks, dropped } => self.view.update_chunks(chunks, &dropped),
            EngineEvent::Cells(changes) => self.view.apply_cells(&changes),
            EngineEvent::Jumped { seq, position } => self.jumped(seq, position),
            EngineEvent::Done(seq) => {
                self.view.done(seq);
                // A refused jump has no other answer.
                let _ = self.jump.take_if(|(jump, _)| *jump <= seq);
            }
            EngineEvent::Select(selection) => {
                self.selection = selection;
                self.reveal = Some(selection.active());
                // The engine already holds this selection.
                self.sent_view = Some((self.visible, selection));
            }
            EngineEvent::Status(status) => self.status = status,
            EngineEvent::State(state) => {
                if state.close_requested || state.close != CloseState::Open {
                    self.close_pending = false;
                }
                let canceled = !self.close_pending
                    && !state.close_requested
                    && state.close == CloseState::Open;
                // Changes were lost while closing: stay open to show the
                // status.
                let lost = state.unsaved
                    && state.close == CloseState::Stopped
                    && self.state.close != CloseState::Stopped;
                if canceled || lost {
                    // Only a new request closes the window.
                    self.close_requested = false;
                }
                self.state = state;
            }
            EngineEvent::SelectionStats(stats) => self.stats = stats,
        }
    }

    /// A number for the next document command, for matching its acknowledgement.
    fn next_seq(&mut self) -> CommandSeq {
        self.next_seq += 1;
        self.next_seq
    }

    /// Tells the engine what is shown, when that changed.
    fn send_view(&mut self) {
        let view = (self.visible, self.selection);
        if self.sent_view != Some(view) {
            self.sent_view = Some(view);
            self.commands.push(EngineCommand::View {
                region: self.visible,
                selection: self.selection,
            });
        }
    }

    /// Records the region the grid shows; the engine streams its chunks.
    pub fn plan_visible_region(&mut self, region: CellRegion) {
        self.visible = Some(region);
        self.send_view();
    }

    /// Writes all pending changes without waiting for the debounce.
    pub fn save(&mut self) {
        self.commands.push(EngineCommand::Save);
    }

    /// Commits any edit and asks the engine to save and stop;
    /// [`Self::ready_to_exit`] reports completion.
    pub fn request_close(&mut self) {
        self.forget_waiting();
        let _ = self.commit_edit(false);
        self.pending_edit = None;
        self.close_requested = true;
        self.close_pending = true;
        self.commands.push(EngineCommand::Close);
    }

    // ----- Selection ---------------------------------------------------

    /// Selects one cell (for example, from a click).
    pub fn select(&mut self, position: CellPosition) {
        self.change_selection(Selection::single(position), None);
    }

    /// Extends the selection to `position` (shift-click or drag).
    pub fn extend_selection_to(&mut self, position: CellPosition) {
        let selection = self.selection.extended_to(position);
        if selection != self.selection {
            self.change_selection(selection, None);
        }
    }

    /// Moves (or with `extend`, grows) the selection and reveals the result.
    pub fn move_selection(&mut self, rows: i64, columns: i64, extend: bool) {
        let (selection, reveal) = if extend {
            let selection = self.selection.extended_by(rows, columns);
            (selection, selection.focus())
        } else {
            let selection = self.selection.moved_by(rows, columns);
            (selection, selection.active())
        };
        self.change_selection(selection, Some(reveal));
    }

    /// Selects something else on behalf of the user, who has moved on: waiting keys are dropped.
    fn change_selection(&mut self, selection: Selection, reveal: Option<CellPosition>) {
        self.forget_waiting();
        self.set_selection(selection, reveal);
    }

    /// Commits an open editor, then selects and optionally scrolls to `reveal`.
    fn set_selection(&mut self, selection: Selection, reveal: Option<CellPosition>) {
        if self.state.close != CloseState::Open {
            return;
        }
        let _ = self.commit_edit(false);
        self.pending_edit = None;
        self.selection = selection;
        if let Some(position) = reveal {
            self.reveal = Some(position);
        }
        self.send_view();
        self.sync_buffer();
    }

    // ----- Editing -----------------------------------------------------

    /// Starts editing the active cell, optionally replacing its content.
    /// Waits for the cell's value if the engine has not sent it yet.
    pub fn begin_edit(&mut self, target: EditTarget, replacement: Option<String>) {
        self.forget_waiting();
        self.start_edit(target, replacement);
    }

    /// Opens the editor, or notes the edit in `pending_edit` until the cell's
    /// content is known.
    fn start_edit(&mut self, target: EditTarget, replacement: Option<String>) {
        if !self.accepts_edits() {
            return;
        }
        let position = self.selection.active();
        if let Some(editing) = &mut self.editing {
            if editing.position == position {
                editing.target = target;
                if let Some(replacement) = replacement {
                    self.edit_buffer = replacement;
                }
                return;
            }
            let _ = self.commit_edit(false);
        }
        match self.view.availability(position) {
            ViewAvailability::Ready(cell) => {
                let current = cell.map_or_else(String::new, |cell| cell.value.input_text());
                self.edit_buffer = replacement.unwrap_or(current);
                self.editing = Some(EditSession { position, target });
            }
            ViewAvailability::Loading | ViewAvailability::Opening => {
                self.pending_edit = Some(PendingEdit {
                    position,
                    target,
                    replacement,
                });
                self.status = "Loading cells...".to_owned();
            }
            ViewAvailability::Unreadable => self.status = UNREADABLE_STATUS.to_owned(),
        }
    }

    /// Opens the editor for an edit that waited, if its cell has arrived.
    fn resume_pending_edit(&mut self) {
        let Some(pending) = &self.pending_edit else {
            return;
        };
        if pending.position != self.selection.active() || !self.accepts_edits() {
            self.pending_edit = None;
            return;
        }
        match self.view.availability(pending.position) {
            ViewAvailability::Loading | ViewAvailability::Opening => {}
            ViewAvailability::Unreadable => {
                self.pending_edit = None;
                self.status = UNREADABLE_STATUS.to_owned();
            }
            ViewAvailability::Ready(_) => {
                let pending = self.pending_edit.take().expect("checked above");
                if self.status == "Loading cells..." {
                    self.status = "Ready".to_owned();
                }
                self.start_edit(pending.target, pending.replacement);
            }
        }
    }

    /// Commits the editor buffer. Returns whether an edit was in progress.
    pub fn commit_edit(&mut self, move_down: bool) -> bool {
        let Some(editing) = self.editing.take() else {
            return false;
        };
        let text = std::mem::take(&mut self.edit_buffer);
        // The engine may have stopped while the editor was open. It would
        // never refuse the edit, so the typed value would stay shown.
        if self.state.accepts_edits
            && let Some(id) = self.view.cell_id(editing.position)
        {
            let value = Cell::from_input(&text);
            let seq = self.next_seq();
            self.view.edit(seq, id, value.clone());
            self.commands.push(EngineCommand::Edit {
                seq,
                cell: id,
                value,
            });
        }
        if move_down && self.selection.active() == editing.position {
            self.selection = self.selection.moved_by(1, 0);
            self.reveal = Some(self.selection.active());
            self.send_view();
        }
        self.sync_buffer();
        true
    }

    /// Abandons the editor buffer and any waiting edit.
    pub fn cancel_edit(&mut self) {
        self.editing = None;
        self.pending_edit = None;
        self.sync_buffer();
    }

    /// Clears every populated cell in the selection as one undoable step.
    pub fn clear_selection(&mut self) {
        if !self.accepts_edits() || !self.view.is_open() {
            return;
        }
        self.cancel_edit();
        let seq = self.next_seq();
        self.commands.push(EngineCommand::Clear {
            seq,
            region: self.selection.range(),
            geometry: self.view.geometry().version,
        });
    }

    // ----- Undo --------------------------------------------------------

    /// Reverts the most recent operation.
    pub fn undo(&mut self) {
        if !self.accepts_edits() || !self.view.is_open() {
            return;
        }
        self.cancel_edit();
        let seq = self.next_seq();
        self.commands.push(EngineCommand::Undo { seq });
    }

    /// Re-applies the most recently undone operation.
    pub fn redo(&mut self) {
        if !self.accepts_edits() || !self.view.is_open() {
            return;
        }
        self.cancel_edit();
        let seq = self.next_seq();
        self.commands.push(EngineCommand::Redo { seq });
    }

    // ----- Rows and columns --------------------------------------------

    /// Inserts as many rows as the selection is tall, above it.
    pub fn insert_rows(&mut self) {
        self.restructure(DimensionAxis::Row, true);
    }

    /// Deletes the rows the selection spans.
    pub fn delete_rows(&mut self) {
        self.restructure(DimensionAxis::Row, false);
    }

    /// Inserts as many columns as the selection is wide, to its left.
    pub fn insert_columns(&mut self) {
        self.restructure(DimensionAxis::Column, true);
    }

    /// Deletes the columns the selection spans.
    pub fn delete_columns(&mut self) {
        self.restructure(DimensionAxis::Column, false);
    }

    /// Asks the engine to insert or delete as many rows or columns as are
    /// selected. The command names the version of the maps it was made for.
    fn restructure(&mut self, axis: DimensionAxis, insert: bool) {
        if !self.accepts_edits() || !self.view.is_open() {
            return;
        }
        self.forget_waiting();
        let _ = self.commit_edit(false);
        self.pending_edit = None;
        let range = self.selection.range();
        let (at, count) = match axis {
            DimensionAxis::Row => (range.start_row, range.end_row - range.start_row),
            DimensionAxis::Column => (range.start_column, range.end_column - range.start_column),
        };
        let seq = self.next_seq();
        let geometry = self.view.geometry().version;
        self.commands.push(if insert {
            EngineCommand::Insert {
                seq,
                axis,
                at,
                count,
                geometry,
            }
        } else {
            EngineCommand::Delete {
                seq,
                axis,
                at,
                count,
                geometry,
            }
        });
    }

    // ----- Dimensions --------------------------------------------------

    /// Sets a row height; returns whether the view changed.
    pub fn set_row_height(&mut self, row: u64, height: f32) -> bool {
        self.resize(DimensionAxis::Row, row, height)
    }

    /// Sets a column width; returns whether the view changed.
    pub fn set_column_width(&mut self, column: u64, width: f32) -> bool {
        self.resize(DimensionAxis::Column, column, width)
    }

    /// Shows the new size at once and tells the engine.
    fn resize(&mut self, axis: DimensionAxis, index: u64, size: f32) -> bool {
        if !self.accepts_edits() || !self.view.is_open() {
            return false;
        }
        let Some(id) = self.view.id_of(axis, index) else {
            return false;
        };
        if !self.view.resize(axis, id, size) {
            return false;
        }
        self.geometry_changed = true;
        self.commands.push(EngineCommand::Resize { axis, id, size });
        true
    }

    /// Shows the active cell's content in the formula bar unless it is being edited.
    fn sync_buffer(&mut self) {
        if self.editing.is_none() {
            self.edit_buffer = match self.view.availability(self.selection.active()) {
                ViewAvailability::Ready(Some(cell)) => cell.value.input_text(),
                _ => String::new(),
            };
        }
    }
}
