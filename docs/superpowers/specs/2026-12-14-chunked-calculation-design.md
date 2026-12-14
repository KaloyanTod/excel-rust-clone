# Chunked calculation design

Status: approved direction (approach A). Stage 1 implemented; stage 2 next.

## Intent

The application is a giant, empty sheet on which analysts work with datasets of any size, from a
few hundred cells to billions. It follows the model Minecraft uses for its world: disk holds the
saved state of every chunk that has ever been edited, memory holds the working set around the
viewport, and the application saves results rather than a history of actions. On top of that the
sheet must behave like Excel: rows and columns can be inserted and deleted anywhere, and cells hold
either plain values or derived values (formulas and external data) that stay correct even when the
cells they read are not loaded.

## Targets

- Opening a workbook with a billion populated cells takes about a second.
- Inserting or deleting rows or columns anywhere takes milliseconds, whatever the data size.
- Memory stays within the configured cache budget; it does not grow with the workbook.
- The screen never waits for calculation or disk.

## Non-goals and anti-goals

- No event log or history replay; persistence stores state.
- No feature that loads a whole column or sheet into memory to answer a question the bounds index
  or chunk totals can answer.
- No operation whose cost grows with the amount of data below or to the right of an edit.

## Architecture (approach A)

A dedicated engine thread will own the authoritative workbook: chunk cache, data bounds, row and
column maps, formulas, dependency index and recalculation queue. The storage thread stays below it.
The screen thread keeps a read-only copy of visible chunks, sends edits as commands, and shows typed
values immediately. Until stage 3 moves it, the authoritative state lives in `VirtualSheet`, owned
by the session on the screen thread; stages 1 and 2 are written so that move is mechanical.

Rejected alternatives:

- **B. Screen thread owns the workbook, a worker only calculates.** Smaller change, but writing a
  result into an unloaded chunk requires loading it on the screen thread, so large recalculations
  and imports compete with scrolling.
- **Physical shifting on insert/delete.** Rewriting every chunk below an insertion point costs time
  proportional to the data below it; at 100 million rows that is minutes.

## Components

1. **Data bounds.** Each stored chunk has a summary: populated cell count and the local rectangle
   its cells cover (stage 2 adds per-column count, sum, min and max). Summaries are stored in their
   own table, written in the same transaction as the chunk, and loaded at open. The sheet extent on
   each axis (the end of content) is derived from them through the row and column maps.
2. **Permanent row and column IDs.** Cells, chunks, row heights, column widths and (stage 4)
   formula references are keyed by ID. A per-axis map of runs translates visible index to ID.
3. **Cell values.** Number, text, boolean, error, empty; a cell may also carry a formula or an
   external-source binding with its last result and an out-of-date flag (stage 2 and 4).
4. **Columnar chunk format.** Per column inside a chunk: presence bitmap, packed numbers, text
   palette, shared formula templates, column totals (stage 2).
5. **Calculation.** Range-level dependency index stored on disk; edits mark dependents out of date
   without loading them; a scheduler recalculates in dependency order, visible cells first; large
   ranges read chunk totals (stage 4).
6. **External data.** Streaming imports written directly in chunk format; refresh re-streams into
   the same range (stage 5).

## Stages

1. Data bounds, permanent row/column IDs, Excel-style insert and delete.
2. Cell types, columnar chunk format with per-column totals.
3. Engine thread owning the workbook; screen keeps a view cache.
4. Formula language, dependency index, recalculation scheduler.
5. External data and streaming import.

Each stage ends with a working application and passing tests.

## Stage 1 specification

### Coordinate spaces

- **Visible coordinates** (`CellPosition`) are what the user sees. Valid rows and columns are
  `0..2^62` (`SHEET_ROWS`, `SHEET_COLUMNS`), about 4.6 × 10^18 each.
- **Storage coordinates** (`CellId`) are permanent row and column IDs. Chunks are addressed by
  storage coordinates. IDs below `2^62` start out identical to the visible index, so an untouched
  sheet needs no translation and existing workbooks keep their chunk keys. IDs from `2^62` upward
  are fresh IDs allocated by insertions and never reused.

### Axis map

One map per axis: an ordered list of runs, each mapping a span of visible indices to a contiguous
span of IDs, covering exactly `0..2^62`. Operations:

- visible → ID: binary search over runs, `O(log runs)`.
- ID → visible: binary search over runs sorted by first ID, `O(log runs)`.
- insert `count` at `at`: split the run at `at`, splice a run of fresh IDs, drop `count` positions
  from the end of the axis. Adjacent runs with contiguous IDs merge.
- delete `count` at `at`: remove the runs covering the range (their IDs become detached), append a
  run of fresh IDs at the end so the axis keeps its length.

Cost is proportional to the number of runs, never to the number of rows or cells. An untouched axis
is one run. A tree-backed map can replace the run list behind the same interface if run counts grow
into the hundreds of thousands (stage 4 compaction keeps them low).

### Content checks (using the bounds)

The content end of an axis is one past the last visible index that holds cell data or a custom row
height or column width. Stage 4 adds formula references to the definition.

- Insert at or past the content end: no-op. Appending below the data never fragments the map.
- Insert that would push content past the last row or column: refused, as in Excel.
- Delete: the range is clamped to the content end, so deleting empty rows past the data is a no-op.

### Detached IDs and reclamation

Deleted IDs keep their stored cells until reclaimed, so undo can bring them back by restoring the
map. Detached ranges are persisted with the workbook metadata. A range is pinned while an undo
entry can restore it; once released (undo history drops it, or the workbook is reopened), a
background reclaimer loads the affected chunks one at a time, clears cells in detached rows or
columns, removes their custom sizes, and drops the range when no stored chunk intersects it.
Detached cells are never visible and never edited.

### Undo

Insert and delete are undoable. Each history entry stores the axis map before and after; undo and
redo restore a map in `O(runs)`. Because history is linear, cell edits recorded before a structural
edit are undone only after the structural edit is undone, so their visible positions stay valid.

### Persistence

- Metadata schema version 2 adds both axis maps (runs and next fresh ID) and detached ranges.
  Version 1 metadata decodes as identity maps with no detached ranges.
- Row heights and column widths are keyed by ID; version 1 keys are identical under identity maps.
- A new `chunk_index` table stores each chunk's summary. Chunks without a summary (version 1
  workbooks) get a conservative whole-chunk summary until loaded, then an exact one.

### User interface

Edit menu entries insert rows above or columns to the left of the selection, and delete the
selected rows or columns; the count is the selection's height or width. The selection keeps its
visible position. Shortcuts: Ctrl+Shift+= inserts rows, Ctrl+- deletes rows.

## Left to later stages

- Real scrollbars sized to the used range (needs the cached extent exposed to the renderer).
- Map compaction that repacks fragmented chunks after heavy restructuring.
- Whole-row and whole-column selection from the headers.
