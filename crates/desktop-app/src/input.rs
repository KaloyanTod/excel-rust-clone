//! Input translation and in-cell editor state.
//!
//! This module keeps platform events at the edge of the application. The
//! application can handle [`KeyAction`] values and logical-pixel
//! [`ScrollDelta`] values without duplicating `winit` interpretation rules.

use spreadsheet_core::{Cell, Sheet};
use winit::{
    event::{ElementState, KeyEvent, MouseScrollDelta},
    keyboard::{Key, NamedKey},
};

/// A keyboard action understood by the spreadsheet application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    /// Move the active cell by the signed row and column deltas.
    Move {
        /// Signed row movement.
        row_delta: i32,
        /// Signed column movement.
        column_delta: i32,
    },
    /// Begin or commit an edit, depending on the current editor state.
    Enter,
    /// Remove the last editor character.
    Backspace,
    /// Cancel the current edit.
    Escape,
    /// Printable text produced by the current keyboard layout.
    Text(String),
}

/// A two-dimensional wheel delta measured in logical pixels.
///
/// The signs retain `winit`'s content-motion convention. A viewport expressed
/// as an offset into the sheet normally subtracts these values.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct ScrollDelta {
    /// Horizontal content motion in logical pixels.
    pub x: f32,
    /// Vertical content motion in logical pixels.
    pub y: f32,
}

/// Mutable state for editing the active spreadsheet cell.
///
/// The committed buffer and the IME preedit are kept separate. This lets the
/// renderer distinguish text already accepted by an input method from the
/// composition that is still in progress.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EditorState {
    editing: bool,
    buffer: String,
    preedit: String,
    transient_ime_replacement: bool,
}

impl EditorState {
    /// Creates an inactive, empty editor.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            editing: false,
            buffer: String::new(),
            preedit: String::new(),
            transient_ime_replacement: false,
        }
    }

    /// Returns whether the active cell is currently being edited.
    #[must_use]
    pub const fn is_editing(&self) -> bool {
        self.editing
    }

    /// Returns the committed portion of the editor text.
    #[must_use]
    pub fn buffer(&self) -> &str {
        &self.buffer
    }

    /// Returns the current, uncommitted IME composition.
    #[must_use]
    pub fn preedit(&self) -> &str {
        &self.preedit
    }

    /// Begins editing the active cell, preserving its existing displayed value.
    pub fn begin_from_sheet(&mut self, sheet: &Sheet) {
        self.begin_from_cell(sheet.cell(sheet.active_cell()));
    }

    /// Begins editing from an optional populated cell.
    ///
    /// Numeric cells use the same display representation as [`std::fmt::Display`].
    /// An empty cell starts with an empty editor buffer.
    pub fn begin_from_cell(&mut self, cell: Option<&Cell>) {
        self.editing = true;
        self.buffer = cell.map(|cell| cell.value.to_string()).unwrap_or_default();
        self.preedit.clear();
        self.transient_ime_replacement = false;
    }

    /// Begins a replacement edit with printable text.
    ///
    /// Control characters are discarded. If `text` contains no printable
    /// characters, the current editor state is left unchanged and `false` is
    /// returned.
    pub fn begin_replacement(&mut self, text: &str) -> bool {
        let replacement = filtered_text(text);
        if replacement.is_empty() {
            return false;
        }

        self.editing = true;
        self.buffer = replacement;
        self.preedit.clear();
        self.transient_ime_replacement = false;
        true
    }

    /// Begins a replacement edit from an uncommitted IME composition.
    ///
    /// The preedit is displayed but is not placed in the committed buffer.
    /// Until an IME commit arrives, canceling or committing this transient
    /// editor leaves the existing sheet cell unchanged.
    pub fn begin_ime_replacement(&mut self, preedit: &str) -> bool {
        let preedit = filtered_text(preedit);
        if preedit.is_empty() {
            return false;
        }

        self.editing = true;
        self.buffer.clear();
        self.preedit = preedit;
        self.transient_ime_replacement = true;
        true
    }

    /// Appends printable keyboard or IME-committed text.
    ///
    /// Returns `true` when at least one character was appended. Text is ignored
    /// while the editor is inactive.
    pub fn append_committed_text(&mut self, text: &str) -> bool {
        if !self.editing {
            return false;
        }

        let old_len = self.buffer.len();
        self.buffer
            .extend(text.chars().filter(|character| is_printable(*character)));
        let appended = self.buffer.len() != old_len;
        if appended && self.transient_ime_replacement {
            self.transient_ime_replacement = false;
            self.preedit.clear();
        }
        appended
    }

    /// Appends an IME commit and clears the associated preedit.
    ///
    /// Returns `true` when printable text was appended.
    pub fn append_ime_commit(&mut self, text: &str) -> bool {
        let appended = self.append_committed_text(text);
        self.preedit.clear();
        appended
    }

    /// Replaces the current IME preedit after filtering control characters.
    pub fn set_preedit(&mut self, text: &str) {
        self.preedit = filtered_text(text);
    }

    /// Clears the current IME preedit.
    pub fn clear_preedit(&mut self) {
        self.preedit.clear();
    }

    /// Cancels an editor created only to display an uncommitted IME preedit.
    ///
    /// Returns whether a transient replacement was canceled. Ordinary edits
    /// are left unchanged.
    pub fn cancel_transient_ime_replacement(&mut self) -> bool {
        if !self.transient_ime_replacement {
            return false;
        }
        self.reset();
        true
    }

    /// Removes the final Unicode scalar value from the committed buffer.
    ///
    /// Returns whether a character was removed. IME composition is managed by
    /// the platform and is not modified here.
    pub fn backspace(&mut self) -> bool {
        self.editing && self.buffer.pop().is_some()
    }

    /// Cancels the current edit and discards all editor text.
    pub fn cancel(&mut self) {
        self.reset();
    }

    /// Commits the buffer into the sheet's active cell.
    ///
    /// [`Sheet::commit_input`] performs number parsing and clears the cell for
    /// an empty buffer. When `move_down` is true, the active cell moves down
    /// after committing and remains clamped to the finite sheet. Returns
    /// `false` without changing the sheet when no edit is active.
    pub fn commit(&mut self, sheet: &mut Sheet, move_down: bool) -> bool {
        if !self.editing {
            return false;
        }
        if self.transient_ime_replacement {
            self.reset();
            return false;
        }

        let position = sheet.active_cell();
        sheet.commit_input(position, &self.buffer);
        self.reset();

        if move_down {
            sheet.move_active_cell(1, 0);
        }

        true
    }

    fn reset(&mut self) {
        self.editing = false;
        self.buffer.clear();
        self.preedit.clear();
        self.transient_ime_replacement = false;
    }
}

/// Interprets a `winit` key event using its logical key and produced text.
///
/// Released keys are ignored. Named editing/navigation keys take precedence
/// over the control text some platforms attach to them (for example, Enter's
/// `"\r"`). Printable text honors the current keyboard layout.
#[must_use]
pub fn interpret_key_event(event: &KeyEvent) -> Option<KeyAction> {
    interpret_key(&event.logical_key, event.text.as_deref(), event.state)
}

/// Pure key interpretation used by [`interpret_key_event`].
///
/// Supplying `Some(text)` makes that produced text authoritative. In
/// particular, filtered control text does not fall back to the logical
/// character, which prevents control-key combinations from inserting text.
#[must_use]
pub fn interpret_key(
    logical_key: &Key,
    produced_text: Option<&str>,
    state: ElementState,
) -> Option<KeyAction> {
    if state != ElementState::Pressed {
        return None;
    }

    match logical_key {
        Key::Named(NamedKey::ArrowUp) => {
            return Some(KeyAction::Move {
                row_delta: -1,
                column_delta: 0,
            });
        }
        Key::Named(NamedKey::ArrowDown) => {
            return Some(KeyAction::Move {
                row_delta: 1,
                column_delta: 0,
            });
        }
        Key::Named(NamedKey::ArrowLeft) => {
            return Some(KeyAction::Move {
                row_delta: 0,
                column_delta: -1,
            });
        }
        Key::Named(NamedKey::ArrowRight) => {
            return Some(KeyAction::Move {
                row_delta: 0,
                column_delta: 1,
            });
        }
        Key::Named(NamedKey::Enter) => return Some(KeyAction::Enter),
        Key::Named(NamedKey::Backspace) => return Some(KeyAction::Backspace),
        Key::Named(NamedKey::Escape) => return Some(KeyAction::Escape),
        _ => {}
    }

    if let Some(text) = produced_text {
        return text_action(text);
    }

    match logical_key {
        Key::Character(text) => text_action(text),
        Key::Named(NamedKey::Space) => Some(KeyAction::Text(" ".to_owned())),
        _ => None,
    }
}

/// Converts a wheel delta to logical pixels.
///
/// `line_delta_pixels` controls how far one abstract wheel line moves. Pixel
/// deltas are physical pixels and are divided by `scale_factor`; line deltas
/// are already device-independent and are multiplied directly. Holding Shift
/// folds vertical movement into the horizontal axis while preserving any
/// native horizontal movement.
#[must_use]
pub fn logical_scroll_delta(
    delta: MouseScrollDelta,
    shift_held: bool,
    scale_factor: f64,
    line_delta_pixels: f32,
) -> ScrollDelta {
    let logical_line_size = if line_delta_pixels.is_finite() {
        line_delta_pixels
    } else {
        0.0
    };
    let logical_scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };

    let (mut x, mut y) = match delta {
        MouseScrollDelta::LineDelta(x, y) => (x * logical_line_size, y * logical_line_size),
        MouseScrollDelta::PixelDelta(position) => (
            (position.x / logical_scale) as f32,
            (position.y / logical_scale) as f32,
        ),
    };

    if shift_held {
        x += y;
        y = 0.0;
    }

    ScrollDelta {
        x: finite_or_zero(x),
        y: finite_or_zero(y),
    }
}

fn text_action(text: &str) -> Option<KeyAction> {
    let text = filtered_text(text);
    if text.is_empty() {
        None
    } else {
        Some(KeyAction::Text(text))
    }
}

fn filtered_text(text: &str) -> String {
    text.chars()
        .filter(|character| is_printable(*character))
        .collect()
}

const fn is_printable(character: char) -> bool {
    !character.is_control()
}

const fn finite_or_zero(value: f32) -> f32 {
    if value.is_finite() { value } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use spreadsheet_core::{Cell, CellPosition, CellValue, MAX_ROWS, Sheet};
    use winit::{
        dpi::PhysicalPosition,
        event::{ElementState, MouseScrollDelta},
        keyboard::{Key, NamedKey},
    };

    use super::{EditorState, KeyAction, ScrollDelta, interpret_key, logical_scroll_delta};

    #[test]
    fn editor_begins_with_existing_cell_display_text() {
        let mut editor = EditorState::new();
        let text_cell = Cell::new(CellValue::Text("existing".to_owned()));
        editor.begin_from_cell(Some(&text_cell));
        assert!(editor.is_editing());
        assert_eq!(editor.buffer(), "existing");

        let number_cell = Cell::new(CellValue::Number(123.45));
        editor.begin_from_cell(Some(&number_cell));
        assert_eq!(editor.buffer(), "123.45");

        editor.begin_from_cell(None);
        assert_eq!(editor.buffer(), "");
    }

    #[test]
    fn replacement_and_append_filter_control_characters() {
        let mut editor = EditorState::new();

        assert!(!editor.begin_replacement("\r\n"));
        assert!(!editor.is_editing());
        assert!(editor.begin_replacement("A\r\n"));
        assert_eq!(editor.buffer(), "A");
        assert!(editor.append_committed_text("β\t"));
        assert_eq!(editor.buffer(), "Aβ");
        assert!(!editor.append_committed_text("\u{7}"));
    }

    #[test]
    fn ime_preedit_is_separate_and_commit_clears_it() {
        let mut editor = EditorState::new();
        assert!(editor.begin_replacement("A"));
        editor.set_preedit("候\n補");
        assert_eq!(editor.preedit(), "候補");

        assert!(editor.append_ime_commit("確定"));
        assert_eq!(editor.buffer(), "A確定");
        assert_eq!(editor.preedit(), "");
    }

    #[test]
    fn uncommitted_ime_replacement_never_clears_existing_cell() {
        let position = CellPosition::new(0, 0);
        let mut sheet = Sheet::new();
        sheet.commit_input(position, "original");
        let mut editor = EditorState::new();

        assert!(editor.begin_ime_replacement("composition"));
        assert!(!editor.commit(&mut sheet, false));
        assert_eq!(
            sheet.cell(position),
            Some(&Cell::new(CellValue::Text("original".to_owned())))
        );
        assert!(!editor.is_editing());

        assert!(editor.begin_ime_replacement("canceled"));
        assert!(editor.cancel_transient_ime_replacement());
        assert!(!editor.is_editing());
        assert_eq!(
            sheet.cell(position),
            Some(&Cell::new(CellValue::Text("original".to_owned())))
        );
    }

    #[test]
    fn backspace_removes_one_unicode_scalar_and_cancel_resets() {
        let mut editor = EditorState::new();
        assert!(editor.begin_replacement("aβ"));
        assert!(editor.backspace());
        assert_eq!(editor.buffer(), "a");

        editor.set_preedit("pending");
        editor.cancel();
        assert!(!editor.is_editing());
        assert_eq!(editor.buffer(), "");
        assert_eq!(editor.preedit(), "");
        assert!(!editor.backspace());
    }

    #[test]
    fn commit_parses_values_clears_empty_cells_and_optionally_moves_down() {
        let position = CellPosition::new(3, 2);
        let mut sheet = Sheet::new();
        sheet.set_active_cell(position);
        let mut editor = EditorState::new();

        assert!(editor.begin_replacement("123.45"));
        assert!(editor.commit(&mut sheet, true));
        assert_eq!(
            sheet.cell(position),
            Some(&Cell::new(CellValue::Number(123.45)))
        );
        assert_eq!(sheet.active_cell(), CellPosition::new(4, 2));
        assert!(!editor.commit(&mut sheet, true));

        sheet.set_active_cell(position);
        editor.begin_from_sheet(&sheet);
        while editor.backspace() {}
        assert!(editor.commit(&mut sheet, false));
        assert_eq!(sheet.cell(position), None);
        assert_eq!(sheet.active_cell(), position);
    }

    #[test]
    fn commit_movement_uses_sheet_boundary_clamping() {
        let mut sheet = Sheet::new();
        sheet.set_active_cell(CellPosition::new(MAX_ROWS - 1, 0));
        let mut editor = EditorState::new();
        editor.begin_from_sheet(&sheet);

        assert!(editor.commit(&mut sheet, true));
        assert_eq!(sheet.active_cell(), CellPosition::new(MAX_ROWS - 1, 0));
    }

    #[test]
    fn named_keys_map_to_spreadsheet_actions() {
        let pressed = ElementState::Pressed;
        assert_eq!(
            interpret_key(&Key::Named(NamedKey::ArrowUp), None, pressed),
            Some(KeyAction::Move {
                row_delta: -1,
                column_delta: 0
            })
        );
        assert_eq!(
            interpret_key(&Key::Named(NamedKey::ArrowRight), None, pressed),
            Some(KeyAction::Move {
                row_delta: 0,
                column_delta: 1
            })
        );
        assert_eq!(
            interpret_key(&Key::Named(NamedKey::Enter), Some("\r"), pressed),
            Some(KeyAction::Enter)
        );
        assert_eq!(
            interpret_key(&Key::Named(NamedKey::Backspace), None, pressed),
            Some(KeyAction::Backspace)
        );
        assert_eq!(
            interpret_key(&Key::Named(NamedKey::Escape), None, pressed),
            Some(KeyAction::Escape)
        );
    }

    #[test]
    fn key_text_uses_produced_text_and_filters_controls() {
        let character = Key::Character("a".into());
        assert_eq!(
            interpret_key(&character, Some("Å"), ElementState::Pressed),
            Some(KeyAction::Text("Å".to_owned()))
        );
        assert_eq!(
            interpret_key(&character, Some("\u{1}"), ElementState::Pressed),
            None
        );
        assert_eq!(
            interpret_key(&character, None, ElementState::Pressed),
            Some(KeyAction::Text("a".to_owned()))
        );
        assert_eq!(
            interpret_key(&character, Some("a"), ElementState::Released),
            None
        );
    }

    #[test]
    fn line_wheel_delta_converts_to_logical_pixels() {
        assert_eq!(
            logical_scroll_delta(MouseScrollDelta::LineDelta(2.0, -3.0), false, 2.0, 10.0),
            ScrollDelta { x: 20.0, y: -30.0 }
        );
    }

    #[test]
    fn pixel_wheel_delta_accounts_for_dpi_scale() {
        assert_eq!(
            logical_scroll_delta(
                MouseScrollDelta::PixelDelta(PhysicalPosition::new(120.0, -60.0)),
                false,
                2.0,
                10.0
            ),
            ScrollDelta { x: 60.0, y: -30.0 }
        );
    }

    #[test]
    fn shift_folds_vertical_wheel_motion_into_horizontal_motion() {
        assert_eq!(
            logical_scroll_delta(MouseScrollDelta::LineDelta(1.0, 3.0), true, 1.0, 10.0),
            ScrollDelta { x: 40.0, y: 0.0 }
        );
    }

    #[test]
    fn invalid_scroll_conversion_inputs_do_not_produce_non_finite_values() {
        assert_eq!(
            logical_scroll_delta(
                MouseScrollDelta::PixelDelta(PhysicalPosition::new(f64::INFINITY, 4.0)),
                false,
                0.0,
                f32::NAN
            ),
            ScrollDelta { x: 0.0, y: 4.0 }
        );
    }
}
