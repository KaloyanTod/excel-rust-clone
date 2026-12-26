//! Keyboard input to the grid, jumps, and going to a named cell.

use spreadsheet_core::Arrow;

use super::*;

/// What a key press asks of the grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GridInput {
    /// Rows, columns, and whether to extend the selection.
    Move(i64, i64, bool),
    /// Ctrl+Arrow, and whether to extend the selection.
    Jump(Arrow, bool),
    /// F2: opens the editor with the cell's content.
    Edit,
    /// Typed text; it replaces the cell's content.
    Replace(String),
    /// Delete or Backspace: clears the selected cells.
    Clear,
    /// Ctrl+Z.
    Undo,
    /// Ctrl+Y or Ctrl+Shift+Z.
    Redo,
    /// Ctrl++: inserts rows above the selection.
    InsertRows,
    /// Ctrl+-: deletes the selected rows.
    DeleteRows,
    /// Escape: forgets input that is still waiting.
    Cancel,
}

impl WorkbookSession {
    /// Handles a key press on the grid.
    ///
    /// While a jump or an edit waits for cells to load, later keys wait too:
    /// typing right after Ctrl+Down must not land in the cell it started from.
    pub fn input(&mut self, input: GridInput) {
        if input == GridInput::Cancel {
            self.forget_waiting();
            self.cancel_edit();
        } else {
            self.waiting.push_back(input);
            self.run_waiting();
        }
    }

    /// Handles waiting keys until one has to wait itself.
    pub(super) fn run_waiting(&mut self) {
        while self.jump.is_none()
            && self.pending_edit.is_none()
            && let Some(input) = self.waiting.pop_front()
        {
            // Acting on one key must not forget the keys after it.
            let later = std::mem::take(&mut self.waiting);
            self.act_on(input);
            self.waiting = later;
        }
    }

    /// Drops a jump and the keys that wait behind it or behind an edit, because
    /// the user went elsewhere.
    pub(super) fn forget_waiting(&mut self) {
        self.jump = None;
        self.waiting.clear();
    }

    /// Carries out one key press.
    fn act_on(&mut self, input: GridInput) {
        match input {
            GridInput::Move(rows, columns, extend) => self.move_selection(rows, columns, extend),
            GridInput::Jump(arrow, extend) => self.start_jump(arrow, extend),
            // The editor opened while these keys waited; they were meant for it.
            GridInput::Replace(text) if self.editing.is_some() => self.edit_buffer.push_str(&text),
            GridInput::Clear if self.editing.is_some() => {}
            GridInput::Edit => self.begin_edit(EditTarget::Cell, None),
            GridInput::Replace(text) => self.begin_edit(EditTarget::Cell, Some(text)),
            GridInput::Clear => self.clear_selection(),
            GridInput::Undo => self.undo(),
            GridInput::Redo => self.redo(),
            GridInput::InsertRows => self.insert_rows(),
            GridInput::DeleteRows => self.delete_rows(),
            GridInput::Cancel => {}
        }
    }

    /// Asks the engine where Ctrl+Arrow goes. [`Self::jumped`] gets the answer.
    fn start_jump(&mut self, arrow: Arrow, extend: bool) {
        if !self.accepts_edits() || !self.view.is_open() {
            return;
        }
        let _ = self.commit_edit(false);
        let seq = self.next_seq();
        self.jump = Some((seq, extend));
        self.commands.push(EngineCommand::Jump {
            seq,
            from: if extend {
                self.selection.focus()
            } else {
                self.selection.active()
            },
            arrow,
            geometry: self.view.geometry().version,
        });
    }

    /// Moves to where the engine says the jump goes, unless it was dropped.
    pub(super) fn jumped(&mut self, seq: CommandSeq, position: CellPosition) {
        if let Some((_, extend)) = self.jump.take_if(|(jump, _)| *jump == seq) {
            let selection = if extend {
                self.selection.extended_to(position)
            } else {
                Selection::single(position)
            };
            self.set_selection(selection, Some(position));
        }
    }

    /// Selects and shows the cell (`B12`) or range (`A1:C9`) called `name`.
    /// Returns `false` if there is none.
    pub fn go_to(&mut self, name: &str) -> bool {
        let Some(selection) = Selection::from_a1(name) else {
            return false;
        };
        self.change_selection(selection, Some(selection.active()));
        true
    }
}
