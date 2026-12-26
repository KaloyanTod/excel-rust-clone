# desktop-app

The window. It turns mouse and keyboard into calls to the [session](session.md), shows menus and bars,
and lets the [renderer](renderer.md) paint the grid. It contains as little logic as possible: what can
be decided without a window belongs into the session.

**Uses:** all other crates except paging. Built with [eframe](https://docs.rs/eframe) and egui.

## Files

| File | What is in it |
|---|---|
| [`main.rs`](../../crates/desktop-app/src/main.rs) | Start: logging, graphics backend, window. |
| [`app/mod.rs`](../../crates/desktop-app/src/app/mod.rs) | [`SpreadsheetApp`](../../crates/desktop-app/src/app/mod.rs) and what happens in every frame. |
| [`app/startup.rs`](../../crates/desktop-app/src/app/startup.rs) | Which workbook to open; starting the engine thread and connecting it. |
| [`app/chrome.rs`](../../crates/desktop-app/src/app/chrome.rs) | Menus, toolbar, formula bar, status bar. |
| [`app/name_box.rs`](../../crates/desktop-app/src/app/name_box.rs) | The box in the upper left that shows the selected cell and goes to a typed one. |
| [`app/grid.rs`](../../crates/desktop-app/src/app/grid.rs) | The grid: mouse selection, resizing, wheel, zoom, the editor in the cell. |
| [`app/keys.rs`](../../crates/desktop-app/src/app/keys.rs) | Which key means what. |
| [`app/scrollbar.rs`](../../crates/desktop-app/src/app/scrollbar.rs) | Scrollbars for a sheet without a practical end. |

## How it works

**Every frame** starts from nothing: egui calls `logic` and `ui`, and the code describes the whole
window again. Only the fields of [`SpreadsheetApp`](../../crates/desktop-app/src/app/mod.rs) last from one frame to the next. See
[One frame](../walkthroughs.md#one-frame).

**Keys.** [`take_navigation`](../../crates/desktop-app/src/app/keys.rs) turns a key into a [`GridInput`](../../crates/spreadsheet-session/src/session/input.rs). It
is not called while a text field has the focus. More specific shortcuts come first, because egui
ignores extra Shift and Alt keys when it compares: Ctrl+Shift+Z must be checked before Ctrl+Z.

**Scrollbars.** A normal scrollbar shows where you are between beginning and end. Here the end is too
far away for that, so [`infinite_scrollbar`](../../crates/desktop-app/src/app/scrollbar.rs) moves the view by up to 8 screens per
drag and returns to the middle afterwards. Holding it at an end keeps scrolling.

**Closing.** The first click on the close button is canceled so that the engine can save. The window
closes when the engine reports that it has stopped.

## Watch out for

- `Response::has_focus` is false while another window is in front. Ask `memory.has_focus(id)` whether
  a text field is being edited.
- A key that a text field has used must be consumed, or the grid acts on it in the same frame.
- egui moves the focus between widgets with the arrow keys. A widget that needs them, like the grid, must
  claim them with `set_focus_lock_filter`.
- Do not request repaints without a reason: an idle window must use no processor time.

## Tests

All of it runs without opening a window. `Headless` in [`app/mod.rs`](../../crates/desktop-app/src/app/mod.rs)
is the whole window with a simulated mouse and keyboard; it draws only when something asks for it, like
the real one. Use it for anything that involves more than one part. Keys, scrollbars and the name box
have their own tests at the end of their files.
