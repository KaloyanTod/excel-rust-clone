# Infinite Streaming Spreadsheet

A native spreadsheet for datasets of any size, from a few cells to billions. The sheet has 2^62 rows and
columns. Only the part in use is in memory; the rest stays in the workbook file and is read as you go
there. Written in Rust with [egui](https://github.com/emilk/egui).

## Documentation

Start with **[docs/README.md](docs/README.md)**. It lists all documents, links to one page per module, and
has a table of where to change what.

- [Architecture](docs/architecture.md): the parts and the ideas behind them.
- [Walkthroughs](docs/walkthroughs.md): what happens when you type, scroll, save...
- [Development](docs/development.md): building, testing, recipes, releases.

## Build and run

Install the current stable Rust toolchain, then run:

```bash
cargo run -p desktop-app
```

Set `EXCEL_RUST_WORKBOOK` to choose a workbook path. Otherwise `workbook.redb` is used in the
current directory. On Windows the app prefers DX12; set `WGPU_BACKEND` to override.

Opening a large workbook is fast only in a release build (`--release`). Tests, checks and debugging are
described in [Development](docs/development.md).

## Controls

- Click a cell to select it; Shift+click or drag to select a range.
- Arrow keys move the selection from anywhere outside an active text editor; Shift+arrows extend
  it. Enter also moves down while the grid has focus.
- Ctrl/Cmd+arrow jumps as in Excel: to the end of a block of filled cells, or over a gap to the
  next filled cell. With nothing left in that direction it stops at the last row or column that
  holds data anywhere on the sheet, or at the first one. Adding Shift extends the selection.
- Type a cell (`CN100`) or a range (`A1:C9`) into the box in the upper left and press Enter to go
  there. Escape leaves the box.
- Keys pressed while a jump or an edit waits for cells to load act once it is done, in order.
  Escape or a click drops them.
- Double-click, press F2, or type printable text to edit the active cell.
- Enter commits an in-cell edit and moves down; Escape cancels.
- Delete or Backspace clears every populated cell in the selection as one undoable step.
- Ctrl/Cmd+Shift+= inserts as many rows as the selection is tall, above it; Ctrl/Cmd+- deletes
  the selected rows. The Edit menu also inserts columns to the left and deletes columns. All four
  are undoable.
- Ctrl/Cmd+Z undoes; Ctrl/Cmd+Y or Ctrl/Cmd+Shift+Z redoes.
- Ctrl/Cmd+S writes pending changes immediately instead of waiting for the debounce.
- The formula bar edits the same session-owned buffer as the in-cell editor.
- Mouse wheel or touchpad gestures pan the logical viewport; Shift maps vertical scrolling to
  horizontal movement.
- Drag the bottom or right scrollbar thumb to pan. Holding the thumb at an end of its track keeps
  panning, faster the further past the end the pointer is. The tracks recentre after each drag, so
  they impose no last row or column.
- Ctrl/Cmd plus wheel and the View menu change spreadsheet zoom without scaling application chrome.
- Drag row or column separators to resize; Escape restores the size from the start of the drag.

## Cell values

Input is typed the way Excel types it:

| Typed | Stored as | Shown |
|---|---|---|
| `12.5`, `-3`, `1e6` | number | right-aligned, up to 15 significant digits (`0.1 + 0.2` shows `0.3`); `###` when it does not fit |
| `true`, `FALSE` (any case) | boolean | `TRUE` / `FALSE`, centered |
| `#n/a`, `#DIV/0!` and the other error literals | error | the literal, centered |
| `'123` (leading apostrophe) | the text `123`; the apostrophe is not stored | left-aligned |
| anything else | text | left-aligned, spilling into empty neighbors |

Editing a text cell that would otherwise read as another type puts the apostrophe back, so
committing it unchanged keeps it text.

Selecting two or more values shows `Average`, `Count` and `Sum` in the status bar, as Excel does.
Count includes every non-empty cell; Average and Sum use only numbers. Stored chunks that the
selection covers fully are counted from their stored totals without being loaded; only chunks at
its edges, or with unsaved edits, are read cell by cell. While those load, the status bar says it is
calculating.

## Saving

Changes are saved automatically, 400 ms after the last one and at least every 2 s while you go on
editing. Ctrl/Cmd+S saves at once. Closing the window waits until everything is safely on disk. If
saving fails, the status bar says so, nothing is discarded, and it is tried again.

## Current scope

The application has one worksheet with number, text, boolean and error cells, fixed visual
styling, and minimal chrome. Formulas and a calculation engine, formatting persistence, charts,
multiple worksheets, and import/export are not implemented yet; see the
[chunked calculation design](docs/superpowers/specs/2026-12-14-chunked-calculation-design.md)
for the plan.
