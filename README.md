# Infinite Streaming Spreadsheet

This workspace is a native, disk-backed spreadsheet with sparse `u64` coordinates, a bounded
decoded-chunk cache, asynchronous persistence, and a grid painted with egui inside an eframe
application.

## Architecture

Three threads share the work:

- the **screen thread** (eframe) handles input and paints;
- the **engine thread** owns the workbook and runs all workbook logic;
- the **storage thread** reads and writes the redb file.

The screen never waits for the other two. It sends commands to the engine and paints from its own
copy of what is visible; the engine answers with events and wakes the screen.

- `spreadsheet-core` is the shared vocabulary: cells and value typing, chunk addressing, the row
  and column maps (visible index ↔ permanent ID), sizes, selection, chunk totals, the messages
  between screen and engine (`EngineCommand`, `EngineEvent`) and between the paged sheet and
  storage (`core::io`), and `ViewCache`, the screen's copy of what it shows. It has no UI,
  graphics, storage or threading code.
- `spreadsheet-paging` holds `VirtualSheet`, the paged sheet: the decoded chunk cache and its
  pins, load and write plans, dirty generations, the bounds index, inserts and deletes with
  reclamation, and rectangle aggregates. It plans I/O but performs none.
- `spreadsheet-storage` owns codecs (`codec/{metadata,chunk,index}.rs`) and the worker-thread redb
  backend.
- `spreadsheet-engine` owns the open workbook: it drives the paged sheet and storage, runs a queue
  of document commands, keeps undo history, debounces writeback with retry backoff, runs the
  reclaimer and the close protocol, and keeps selection totals current. `Engine` is a plain state
  machine that tests drive directly; `spawn_engine` runs it on its own thread.
- `spreadsheet-session` is the screen's side: selection, the editor, and the `ViewCache`. It
  depends on neither storage nor the engine.
- `spreadsheet-renderer` owns the logical viewport, zoom, hit testing, and painting the visible
  grid with egui shapes.
- `desktop-app` is a thin eframe shell: it maps input to session calls, forwards the session's
  commands to the engine thread, applies the engine's events, and paints through the renderer.

```text
spreadsheet-paging    -> spreadsheet-core
spreadsheet-storage   -> spreadsheet-core
spreadsheet-engine    -> spreadsheet-paging, spreadsheet-storage, spreadsheet-core
spreadsheet-session   -> spreadsheet-core
spreadsheet-renderer  -> spreadsheet-core
desktop-app           -> all of the above
```

Edits name cells by permanent ID, so a typed value lands on the cell the user saw even if a row was
inserted before the engine received it. The value shows at once and stays shown until the engine
has applied or refused it. Commands that name visible positions (clear, insert, delete) carry the
version of the row and column maps they were issued against, and the engine refuses them when the
maps have changed since.

The grid is drawn with egui's painter: backgrounds, grid lines, and header borders form one
pixel-snapped mesh, the selection border a second one, and text uses egui's fonts and galley cache.
The in-cell editor and the grid therefore share one font and one set of metrics, and the painter can
measure text before placing it, which the overflow and `###` rules depend on. Painting reads only
the view cache through `SheetView`. Engine events post to a standard channel and call
`egui::Context::request_repaint`.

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

GitHub Actions runs them on every push: lints and docs on Linux, tests on Linux and Windows.

Judge opening speed with a release build. In debug builds redb walks the whole file when it opens.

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
- If the engine or storage thread dies, the status bar says that changes since the last save were
  not written, and editing stops. If that happens during a close, the window stays open to show it
  and closes on the next request.
- After a crash the workbook reopens without a scan of the file: every commit also saves redb's
  allocator state (quick repair), which adds a few milliseconds per write.

## Storage format

A workbook is one redb file with three tables:

- `metadata`: chunk shape, row and column maps, sizes, the active cell.
- `chunks`: one LZ4-compressed postcard record per edited chunk (4096 rows × 64 columns). Since
  chunk schema 2 the cells are stored by column: the rows present, packed numbers, a bit set for
  booleans, error codes, and one text palette per chunk so a repeated string is stored once.
  Schema 1 chunks (one record per cell) still load.
- `chunk_index`: per chunk, where its data is and, per column, the count of cells, count of numbers,
  sum (compensated), minimum and maximum. It is written in the same transaction as the chunk and
  read in full when the workbook opens. Version 1 entries (bounds only) still load; their chunks
  are read when a total is needed.

Opening lists the chunks from `chunk_index`, because redb keeps values beside their keys and
listing `chunks` would read every cell. Only workbooks with chunks that have no index entry yet
(from before the index existed) are listed the slow way.

In memory a chunk keeps its cells in blocks of 64 rows of one column, about 25 bytes per number in
a dense chunk. The decoded cache holds 128 MiB; redb's own page cache is limited to 64 MiB.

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
5. Storage, codecs and workbook logic never run on the screen thread.
6. View epochs identify obsolete viewport requests; stale clean data may populate the bounded cache
   but never replaces newer dirty data.
7. Unknown (allocated but unloaded or unreadable) data is never interpreted as empty.
8. Idle operation does not request continuous repainting; timed work uses
   `request_repaint_after`.
9. No unsafe Rust is used.

See [Renderer controller API](docs/renderer-controller.md) for the frame lifecycle.

## Current scope

The application has one worksheet with number, text, boolean and error cells, fixed visual
styling, and minimal chrome. Formulas and a calculation engine, formatting persistence, charts,
multiple worksheets, and import/export are not implemented yet; see the
[chunked calculation design](docs/superpowers/specs/2026-12-14-chunked-calculation-design.md)
for the plan.
