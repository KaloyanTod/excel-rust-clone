# Infinite Streaming Spreadsheet

This workspace is a native, disk-backed spreadsheet with sparse `u64` coordinates, a bounded
decoded-chunk cache, asynchronous persistence, and a grid painted with egui inside an eframe
application.

## Architecture

- `spreadsheet-core` owns cells, sparse dimensions, chunk addressing, cache policy, streaming
  plans, dirty state, stale-completion rules, selection, atomic multi-cell change batches, the
  row and column maps (visible index ↔ permanent ID), and the data bounds index. It has no UI or
  graphics dependencies.
- `spreadsheet-storage` owns codecs and the worker-thread redb backend.
- `spreadsheet-session` owns the workbook behavior that does not depend on a GUI toolkit:
  selection, editing and deferred interactions, undo/redo, debounced writeback, retry backoff,
  load-failure quarantine, and the close protocol. It is tested without a window.
- `spreadsheet-renderer` owns the logical viewport, zoom, hit testing, and painting the visible
  grid with egui shapes.
- `desktop-app` is a thin eframe shell: it maps input to session commands, drains storage events,
  and paints through the renderer.

```text
spreadsheet-core <- spreadsheet-storage <- spreadsheet-session <- desktop-app
       ^                                                             |
       +------------------ spreadsheet-renderer <--------------------+
```

The grid is drawn with egui's painter: backgrounds, grid lines, and header borders form one
pixel-snapped mesh, the selection border a second one, and text uses egui's fonts and galley cache.
The in-cell editor and the grid therefore share one font and one set of metrics, and the painter can
measure text before placing it, which the overflow and `###` rules depend on. Painting reads only
resident cells through `SheetView` and never touches storage. Storage completions post to a standard
channel and call `egui::Context::request_repaint`.

## Build and run

Install the current stable Rust toolchain, then run:

```bash
cargo run -p desktop-app
```

Set `EXCEL_RUST_WORKBOOK` to choose a workbook path. Otherwise `workbook.redb` is used in the
current directory. On Windows the app prefers DX12; set `WGPU_BACKEND` to override.

Validation commands:

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets
```

## Controls

- Click a cell to select it; Shift+click or drag to select a range.
- Arrow keys move the selection from anywhere outside an active text editor; Shift+arrows extend
  it. Enter also moves down while the grid has focus.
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
- Drag the bottom or right scrollbar thumb to pan. The virtual tracks rebase after each drag so
  they can navigate the unbounded sheet without imposing a last row or column.
- Ctrl/Cmd plus wheel and the View menu change spreadsheet zoom without scaling application chrome.
- Drag row or column separators to resize; Escape restores the size from the start of the drag.

Numbers display with up to 15 significant digits (`0.1 + 0.2` shows `0.3`) and align right; text
aligns left and spills into empty neighbors; a number that does not fit its column shows `###`.

## Persistence

- Document changes (cells and dimensions) are written after 400 ms of quiet, or at most 2 s after
  the first unsaved change while edits keep arriving. Moving the selection writes nothing; the
  active cell is saved with the next document write and on close, so the workbook reopens there.
- A failed write or read batch is retried after a delay that starts at 250 ms and doubles up to
  10 s.
- A chunk whose stored bytes cannot be decoded is quarantined: the rest of its batch still loads,
  it is never treated as empty or overwritten, and edits that touch it are refused.
- Closing freezes edits, writes every dirty generation, issues a durability barrier, and stops the
  worker before the window closes. A failed close-time write cancels the close and keeps the data.

## Rows, columns and data bounds

Rows and columns have permanent IDs. Chunks, cells and custom sizes are stored by ID, and one map
per axis translates visible indices to IDs as runs. Inserting or deleting rows or columns edits
only that map, so its cost depends on the number of runs, not on how much data sits below or to
the right; no chunk is rewritten. Formulas (later) will reference IDs, so references follow their
cells the way Excel's do.

Each stored chunk keeps a summary of where its data is (cell count and the rectangle it covers),
saved in its own table next to the chunks and loaded when the workbook opens. From these the
sheet knows where content ends on each axis without loading anything:

- inserting at or past the end of the content does nothing, so appending below the data never
  fragments the map;
- an insert that would push data past the last row or column (2^62) is refused, as in Excel;
- deleting is clamped to the content, so deleting empty space is free.

Deleted rows and columns keep their stored cells while undo can still restore them. Once undo
history no longer reaches them (or after reopening), a background reclaimer loads the affected
chunks one at a time and clears those cells.

## Rendering and streaming invariants

1. The core crate imports no eframe, egui, winit, or wgpu APIs; the session crate imports no GUI
   toolkit.
2. Eframe exclusively owns the window, surface, and presentation lifecycle.
3. Layout always matches the current logical rectangle, spreadsheet zoom, and model geometry.
4. Painting covers visible cells plus bounded overscan, not the workbook.
5. Storage and codecs never run while painting.
6. View epochs identify obsolete viewport requests; stale clean data may populate the bounded cache
   but never replaces newer dirty data.
7. Unknown (allocated but unloaded or unreadable) data is never interpreted as empty.
8. Idle operation does not request continuous repainting; timed work uses
   `request_repaint_after`.
9. No unsafe Rust is used.

See [Renderer controller API](docs/renderer-controller.md) for the frame lifecycle.

## Current scope

The application has one worksheet, plain text and number cells, fixed visual styling, and minimal
chrome. Formulas and a calculation engine, cell types beyond text and numbers, formatting
persistence, charts, multiple worksheets, and import/export are not implemented yet; see the
[chunked calculation design](docs/superpowers/specs/2026-12-14-chunked-calculation-design.md)
for the plan.
