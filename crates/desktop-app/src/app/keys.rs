//! Keyboard shortcuts and arrow navigation.

use super::*;

impl SpreadsheetApp {
    /// Passes a key press to the session, unless a text field, an editor or an
    /// open menu should get it.
    pub(super) fn keyboard(&mut self, ui: &egui::Ui, grid_has_focus: bool) {
        if self.session.editing().is_some()
            || ui.ctx().text_edit_focused()
            || ui.ctx().any_popup_open()
        {
            return;
        }
        if let Some(input) = ui.input_mut(|input| take_navigation(input, grid_has_focus)) {
            self.session.input(input);
        }
    }
}

/// Maps keyboard input to a grid command.
///
/// egui shortcut patterns ignore extra Shift/Alt, so the more specific
/// patterns (Shift+Arrow, Ctrl+Shift+Z) are tested before the plain ones.
pub(super) fn take_navigation(
    input: &mut egui::InputState,
    grid_has_focus: bool,
) -> Option<GridInput> {
    use egui::{Key, Modifiers};

    /// Each arrow key and the rows and columns it moves by.
    const ARROWS: [(Key, i64, i64); 4] = [
        (Key::ArrowUp, -1, 0),
        (Key::ArrowDown, 1, 0),
        (Key::ArrowLeft, 0, -1),
        (Key::ArrowRight, 0, 1),
    ];
    if input.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z)
        || input.consume_key(Modifiers::COMMAND, Key::Y)
    {
        return Some(GridInput::Redo);
    }
    if input.consume_key(Modifiers::COMMAND, Key::Z) {
        return Some(GridInput::Undo);
    }
    // Excel: Ctrl++ (Ctrl+Shift+= on most layouts) inserts, Ctrl+- deletes.
    if input.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Equals)
        || input.consume_key(Modifiers::COMMAND, Key::Plus)
    {
        return Some(GridInput::InsertRows);
    }
    if input.consume_key(Modifiers::COMMAND, Key::Minus) {
        return Some(GridInput::DeleteRows);
    }
    for (key, arrow) in [
        (Key::ArrowUp, Arrow::Up),
        (Key::ArrowDown, Arrow::Down),
        (Key::ArrowLeft, Arrow::Left),
        (Key::ArrowRight, Arrow::Right),
    ] {
        if input.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, key) {
            return Some(GridInput::Jump(arrow, true));
        }
        if input.consume_key(Modifiers::COMMAND, key) {
            return Some(GridInput::Jump(arrow, false));
        }
    }
    for (key, rows, columns) in ARROWS {
        if input.consume_key(Modifiers::SHIFT, key) {
            return Some(GridInput::Move(rows, columns, true));
        }
    }
    for (key, rows, columns) in ARROWS {
        if input.consume_key(Modifiers::NONE, key) {
            return Some(GridInput::Move(rows, columns, false));
        }
    }
    if input.consume_key(Modifiers::NONE, Key::Escape) {
        return Some(GridInput::Cancel);
    }
    if !grid_has_focus {
        return None;
    }
    if input.consume_key(Modifiers::NONE, Key::Enter) {
        Some(GridInput::Move(1, 0, false))
    } else if input.consume_key(Modifiers::NONE, Key::F2) {
        Some(GridInput::Edit)
    } else if input.consume_key(Modifiers::NONE, Key::Backspace)
        || input.consume_key(Modifiers::NONE, Key::Delete)
    {
        Some(GridInput::Clear)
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
        (!typed.is_empty()).then_some(GridInput::Replace(typed))
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    fn navigate(
        key: egui::Key,
        modifiers: egui::Modifiers,
        grid_has_focus: bool,
    ) -> Option<GridInput> {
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
            (egui::Key::ArrowUp, GridInput::Move(-1, 0, false)),
            (egui::Key::ArrowDown, GridInput::Move(1, 0, false)),
            (egui::Key::ArrowLeft, GridInput::Move(0, -1, false)),
            (egui::Key::ArrowRight, GridInput::Move(0, 1, false)),
        ] {
            assert_eq!(navigate(key, egui::Modifiers::NONE, false), Some(expected));
        }
    }

    #[test]
    fn shift_arrows_extend_the_selection() {
        assert_eq!(
            navigate(egui::Key::ArrowDown, egui::Modifiers::SHIFT, false),
            Some(GridInput::Move(1, 0, true))
        );
        assert_eq!(
            navigate(egui::Key::ArrowLeft, egui::Modifiers::SHIFT, true),
            Some(GridInput::Move(0, -1, true))
        );
    }

    #[test]
    fn undo_and_redo_shortcuts_are_distinguished() {
        assert_eq!(
            navigate(egui::Key::Z, egui::Modifiers::COMMAND, false),
            Some(GridInput::Undo)
        );
        assert_eq!(
            navigate(
                egui::Key::Z,
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                false
            ),
            Some(GridInput::Redo)
        );
        assert_eq!(
            navigate(egui::Key::Y, egui::Modifiers::COMMAND, false),
            Some(GridInput::Redo)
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
            Some(GridInput::InsertRows)
        );
        assert_eq!(
            navigate(egui::Key::Plus, egui::Modifiers::COMMAND, false),
            Some(GridInput::InsertRows)
        );
        assert_eq!(
            navigate(egui::Key::Minus, egui::Modifiers::COMMAND, false),
            Some(GridInput::DeleteRows)
        );
    }

    #[test]
    fn delete_clears_only_when_the_grid_has_focus() {
        assert_eq!(
            navigate(egui::Key::Delete, egui::Modifiers::NONE, true),
            Some(GridInput::Clear)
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
        assert_eq!(navigation, Some(GridInput::Replace("hi".to_owned())));
    }

    #[test]
    fn ctrl_arrows_jump_and_shift_extends_the_jump() {
        use spreadsheet_core::Arrow::{Down, Left, Right, Up};
        for (key, arrow) in [
            (egui::Key::ArrowUp, Up),
            (egui::Key::ArrowDown, Down),
            (egui::Key::ArrowLeft, Left),
            (egui::Key::ArrowRight, Right),
        ] {
            assert_eq!(
                navigate(key, egui::Modifiers::COMMAND, false),
                Some(GridInput::Jump(arrow, false))
            );
            assert_eq!(
                navigate(key, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, true),
                Some(GridInput::Jump(arrow, true))
            );
        }
    }

    #[test]
    fn escape_cancels_waiting_input() {
        assert_eq!(
            navigate(egui::Key::Escape, egui::Modifiers::NONE, true),
            Some(GridInput::Cancel)
        );
    }
}
