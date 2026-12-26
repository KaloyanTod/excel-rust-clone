//! The box in the upper left: it names the selection, and typing a cell name
//! into it goes there.

use super::*;

use egui::text::{CCursor, CCursorRange};

/// Width and height, in points.
const NAME_BOX_SIZE: [f32; 2] = [120.0, 24.0];

/// Shown under the box after a name that is no cell.
const HINT: &str = "Type a cell like B12 or a range like A1:C9";

/// The name box's text while it has the focus.
#[derive(Debug, Default)]
pub(super) struct NameBox {
    typed: Option<String>,
    /// The text was entered and names no cell.
    invalid: bool,
}

impl NameBox {
    /// Shows the box. Passes entered text to `go_to`, which returns whether it
    /// names a cell. Returns whether the focus should go back to the grid.
    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        selection: &str,
        go_to: impl FnOnce(&str) -> bool,
    ) -> bool {
        let id = egui::Id::new("name_box");
        let mut text = self.typed.take().unwrap_or_else(|| selection.to_owned());
        let color = self.invalid.then(|| ui.visuals().error_fg_color);
        let response = ui.add_sized(
            NAME_BOX_SIZE,
            egui::TextEdit::singleline(&mut text)
                .id(id)
                .horizontal_align(egui::Align::Center)
                .vertical_align(egui::Align::Center)
                .text_color_opt(color),
        );
        if response.gained_focus() {
            select_all(ui.ctx(), id, &text);
        }
        // `response.has_focus()` is also false while another window is in front,
        // which must not discard a half-typed name.
        if ui.memory(|memory| memory.has_focus(id)) {
            self.invalid &= !response.changed();
            if self.invalid {
                response.show_tooltip_text(HINT);
            }
            self.typed = Some(text);
            return false;
        }
        self.invalid = false;
        if !response.lost_focus() {
            return false;
        }
        // Take the key, or the grid would act on it in this same frame.
        if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)) {
            if go_to(&text) {
                return true;
            }
            self.invalid = true;
            response.request_focus();
            select_all(ui.ctx(), id, &text);
            self.typed = Some(text);
            return false;
        }
        ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    }
}

/// Selects the text, so that typing replaces it.
fn select_all(ctx: &egui::Context, id: egui::Id, text: &str) {
    let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    let end = CCursor::new(text.chars().count());
    state
        .cursor
        .set_char_range(Some(CCursorRange::two(CCursor::default(), end)));
    state.store(ctx, id);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The box in a headless window, driven one frame at a time.
    struct Screen {
        context: egui::Context,
        window_focused: bool,
        name_box: NameBox,
        selection: String,
        entered: Vec<String>,
        focus_returned: bool,
        /// Enter was still there for the grid after the box had used it.
        enter_leaked: bool,
        shown: Vec<String>,
    }

    impl Screen {
        fn new() -> Self {
            let mut screen = Self {
                context: egui::Context::default(),
                window_focused: true,
                name_box: NameBox::default(),
                selection: "ACX1".to_owned(),
                entered: Vec::new(),
                focus_returned: false,
                enter_leaked: false,
                shown: Vec::new(),
            };
            screen.frame(vec![]);
            screen
        }

        fn frame(&mut self, events: Vec<egui::Event>) {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 200.0),
                )),
                events,
                focused: self.window_focused,
                ..Default::default()
            };
            let (name_box, selection) = (&mut self.name_box, &mut self.selection);
            let entered = &mut self.entered;
            let (mut returned, mut leaked) = (false, false);
            let output = self.context.run_ui(input, |ui| {
                ui.horizontal(|ui| {
                    returned = name_box.show(ui, &selection.clone(), |name| {
                        entered.push(name.to_owned());
                        let found = spreadsheet_core::Selection::from_a1(name);
                        if let Some(found) = found {
                            *selection = chrome::selection_label(found);
                        }
                        found.is_some()
                    });
                });
                leaked = !ui.ctx().text_edit_focused()
                    && ui.input(|input| input.key_pressed(egui::Key::Enter));
            });
            self.focus_returned |= returned;
            self.enter_leaked |= leaked;
            self.shown = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect();
            output.drop_without_applying_deltas();
        }

        fn click(&mut self, x: f32, y: f32) {
            for pressed in [true, false] {
                let pos = egui::pos2(x, y);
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
        }

        fn click_box(&mut self) {
            self.click(40.0, 12.0);
        }

        fn type_text(&mut self, text: &str) {
            for letter in text.chars() {
                self.frame(vec![egui::Event::Text(letter.to_string())]);
            }
        }

        fn press(&mut self, key: egui::Key) {
            self.frame(vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]);
            self.frame(vec![]);
        }

        fn shows(&self, text: &str) -> bool {
            self.shown.iter().any(|shown| shown == text)
        }
    }

    #[test]
    fn it_names_the_selection_and_follows_it() {
        let mut screen = Screen::new();
        assert!(screen.shows("ACX1"), "{:?}", screen.shown);
        screen.selection = "B2:C3".to_owned();
        screen.frame(vec![]);
        assert!(screen.shows("B2:C3"), "{:?}", screen.shown);
    }

    #[test]
    fn typing_a_name_and_enter_goes_there() {
        let mut screen = Screen::new();
        screen.click_box();
        // The old name is selected, so typing replaces it.
        screen.type_text("cn100");
        assert!(screen.shows("cn100"), "{:?}", screen.shown);
        assert!(screen.entered.is_empty(), "not before Enter");

        screen.press(egui::Key::Enter);
        assert_eq!(screen.entered, ["cn100"]);
        assert!(screen.focus_returned, "arrow keys move the cell again");
        assert!(!screen.enter_leaked, "Enter would move one row down");
        assert!(screen.shows("CN100"), "{:?}", screen.shown);
        assert!(!screen.context.text_edit_focused());
    }

    #[test]
    fn it_works_when_reached_with_tab() {
        let mut screen = Screen::new();
        screen.press(egui::Key::Tab);
        // As the keyboard sends it: the key and its text together.
        for (key, text) in [(egui::Key::B, "b"), (egui::Key::Num7, "7")] {
            screen.frame(vec![
                egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Text(text.to_owned()),
            ]);
            screen.frame(vec![]);
        }
        assert!(screen.shows("b7"), "{:?}", screen.shown);
        screen.press(egui::Key::Enter);
        assert_eq!(screen.entered, ["b7"]);
    }

    #[test]
    fn a_half_typed_name_survives_switching_windows() {
        let mut screen = Screen::new();
        screen.click_box();
        screen.type_text("cn1");
        screen.window_focused = false;
        screen.frame(vec![egui::Event::WindowFocused(false)]);
        screen.frame(vec![]);
        assert!(screen.shows("cn1"), "{:?}", screen.shown);

        screen.window_focused = true;
        screen.frame(vec![egui::Event::WindowFocused(true)]);
        screen.type_text("00");
        screen.press(egui::Key::Enter);
        assert_eq!(screen.entered, ["cn100"]);
    }

    #[test]
    fn a_name_of_no_cell_stays_to_be_corrected() {
        let mut screen = Screen::new();
        screen.click_box();
        screen.type_text("hello");
        screen.press(egui::Key::Enter);
        assert_eq!(screen.entered, ["hello"]);
        assert!(!screen.focus_returned);
        assert!(screen.context.text_edit_focused());
        assert!(screen.shows("hello"), "{:?}", screen.shown);
        // egui measures a new tooltip for one frame before it paints it.
        screen.frame(vec![]);
        assert!(
            screen.shown.iter().any(|text| text.contains("like B12")),
            "says what to type: {:?}",
            screen.shown
        );

        // Typing on replaces it, and the hint goes away.
        screen.type_text("B7");
        screen.frame(vec![]);
        assert!(!screen.shown.iter().any(|text| text.contains("like B12")));
        screen.press(egui::Key::Enter);
        assert_eq!(screen.entered, ["hello", "B7"]);
        assert!(screen.focus_returned);
    }

    #[test]
    fn escape_or_a_click_elsewhere_gives_up() {
        for escape in [true, false] {
            let mut screen = Screen::new();
            screen.click_box();
            screen.type_text("Z9");
            if escape {
                screen.press(egui::Key::Escape);
            } else {
                screen.click(600.0, 150.0);
                screen.frame(vec![]);
            }
            assert!(screen.entered.is_empty(), "escape: {escape}");
            assert!(screen.shows("ACX1"), "{:?}", screen.shown);
            assert_eq!(screen.focus_returned, escape);
        }
    }
}
