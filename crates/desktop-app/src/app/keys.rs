//! Keyboard shortcuts and arrow navigation.

use super::*;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Navigation {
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

impl SpreadsheetApp {
    pub(super) fn keyboard(&mut self, ui: &egui::Ui, grid_has_focus: bool) {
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
}

/// Maps keyboard input to a grid command.
///
/// egui shortcut patterns ignore extra Shift/Alt, so the more specific
/// patterns (Shift+Arrow, Ctrl+Shift+Z) are tested before the plain ones.
pub(super) fn take_navigation(
    input: &mut egui::InputState,
    grid_has_focus: bool,
) -> Option<Navigation> {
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

#[cfg(test)]
mod tests {

    use super::*;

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
}
