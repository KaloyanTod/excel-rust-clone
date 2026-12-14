# Chunked calculation design

Status: approved direction (approach A). Stages 1 and 2 implemented; stage 3 next.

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

1. **Data bounds.** Each stored chunk has a summary (populated cell count and the local rectangle
   its cells cover) and per-column totals (count, number count, sum, min, max). Both are stored in
   their own table, written in the same transaction as the chunk, and loaded at open. The sheet
   extent on each axis (the end of content) is derived from them through the row and column maps.
2. **Permanent row and column IDs.** Cells, chunks, row heights, column widths and (stage 4)
   formula references are keyed by ID. A per-axis map of runs translates visible index to ID.
3. **Cell values.** Number, text, boolean, error, empty; a cell may also carry a formula or an
   external-source binding with its last result and an out-of-date flag (stage 2 and 4).
4. **Columnar chunk format.** Per column inside a chunk: the rows present, packed numbers, a
   boolean bit set and error codes, with one text palette per chunk (stage 2). Shared formula
   templates come with stage 4.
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

## Stage 2 specification (implemented)

### Values and typing

`CellValue` is `Number`, `Text`, `Bool` or `Error(ErrorKind)`. The error kinds are `#DIV/0!`,
`#N/A`, `#NAME?`, `#NULL!`, `#NUM!`, `#REF!`, `#VALUE!`, `#SPILL!`, `#CALC!` and `#CYCLE!`, each
with a stable code used on disk. Input parses in this order: a leading apostrophe forces text (not
stored); `TRUE`/`FALSE` in any case; an error literal in any case; a finite number; otherwise text.
`CellValue::input_text` puts the apostrophe back on text that would otherwise retype, so no flag is
stored. The grid right-aligns numbers, left-aligns text and centers booleans and errors.

### Chunk schema 2

One section per used column: row deltas, a kind per row, then the numbers, palette indices,
boolean bits (LSB first) and error codes in row order. The chunk holds one text palette in order
of first use. Encoding is deterministic, and `-0` is stored as `0`. Every section is validated on
decode (lengths, kinds, palette indices, codes, rows inside the shape) and a violation is a typed
corruption error. Schema 1 chunks still decode; the LZ4 size guard runs before allocation.

### Totals and aggregates

`ChunkTotals` holds, per used column, populated cells, number cells, a compensated (Neumaier) sum,
min and max. The `chunk_index` entry is version 2: a version byte, then postcard bounds and totals.
Version 1 entries (21 bytes, bounds only) decode with no totals. Totals that disagree with their
bounds (counts that do not add up, columns outside the rectangle, NaN, inverted extremes) are
dropped on open, so an aggregate loads that chunk instead of trusting them.

`VirtualSheet::aggregate(region)` returns `RangeAggregate { totals, missing, scanned }`:

- a clean chunk whose populated rows the region covers fully contributes the stored totals of each
  column inside the region, without loading;
- a dirty chunk, or one the region covers only partly, is scanned if resident;
- otherwise it is listed in `missing`. `needed()` lists `missing` and `scanned`; a caller pins
  those so loading the missing ones does not evict the scanned ones, then asks again.

Only the edge row bands of a tall selection and dirty chunks are ever read cell by cell: summing a
billion-row column reads the index plus at most the first and last chunk of that column.

The session caches the selection's aggregate by selection, sheet revision and load count, pins at
most `max_range_chunks` needed chunks, and the status bar shows `Average`, `Count` and `Sum` as
Excel does. Until stage 3 this runs on the screen thread: a selection over many dirty chunks scans
them there.

## Stage 3 specification (next)

Goal: the screen thread never runs workbook logic. An engine thread owns everything authoritative;
the screen keeps a read-only view of what it shows.

### Threads and crates

- New crate `spreadsheet-engine`. `Engine` is a plain struct (no thread inside) that owns the
  `VirtualSheet`, undo `History`, writeback debounce and retry backoff, the close protocol, the
  reclaimer, pending interactions and aggregates: everything `WorkbookSession` does today except
  selection and editing. It exposes `handle_command`, `handle_storage_event` and
  `poll(now) -> Option<Duration>`, so tests drive it synchronously, as session tests do now.
- `spawn_engine(storage_factory, config)` runs `Engine` on a thread. One `mpsc` channel carries
  `EngineInput::{Command, Storage(StorageEvent)}`; the storage callback posts into it. The loop
  waits with `recv_timeout(poll result)`. Events go back through a channel plus a wake callback
  (the app passes `request_repaint`).
- `WorkbookSession` becomes the screen-side client: selection, edit buffer, `ViewCache`, status
  text, and the latest aggregate for the selection. It sends commands and applies events; it never
  blocks on the engine.

### Addressing rule

Cell edits name cells by `CellId`, not visible position. The screen translates with its geometry
snapshot when the user types, so an edit lands on the cell the user saw even if an insert or delete
is processed first. If the ID was deleted meanwhile, the engine rejects the edit and says so.
Structural commands and range commands (clear, aggregate) carry the `geometry_version` they were
issued against; the engine refuses a stale one with "the sheet changed; nothing was done". The
engine sends new geometry right after each structural change, so only input sent before it arrives
can be stale, and a refused command changes nothing.

### View protocol

- `SetViewport { region, epoch }`: the engine plans loads exactly as `plan_visible_region` does now
  and answers with `ViewChunks { epoch, chunks: Vec<(ChunkKey, Arc<DecodedChunk>)>, dropped }` as
  they become resident. Sharing the `Arc` costs one copy on the engine side at the next edit of that
  chunk; after that the screen's copy is the only one and deltas update it in place.
- `CellsChanged { changes: Vec<(CellId, Option<Cell>)>, acked: Option<Seq> }` after every change,
  including undo, redo and reclaim.
- `Geometry { version, rows: AxisMap, columns: AxisMap, sizes }` after any structural or size change
  (an `AxisMap` is small: `O(runs)`).
- `ViewCache` (in core) implements `SheetView` from those chunks, the geometry snapshot, and an
  optimistic overlay: a typed value shows at once and stays in the overlay until the engine
  acknowledges its sequence number (or rejects it, which restores the engine's value).

### Other commands

`Edit`, `ClearRegion`, `Insert`, `Delete`, `SetSize`, `Undo`, `Redo` (the engine returns the region
to select), `Aggregate { request_id, region, geometry_version }` (answered with partial results
while loading, then complete), `Save`, `Close` (answered with `Closed` once durable). Status
messages travel as events; the session tests' wording carries over.

### Migration order

1. Move the storage protocol, history, reclaimer and aggregates from `WorkbookSession` into
   `Engine`; port the existing session tests to drive `Engine` directly.
2. Add `ViewCache` with its overlay, with a randomized test against a model (optimistic edits,
   acknowledgements, rejections and geometry changes in random order).
3. Rewrite `WorkbookSession` as the client and the app wiring (storage thread, engine thread,
   screen).
4. Thread-level test with redb: type, see it at once, see it acknowledged, close, reopen.
5. Run the app under Xvfb; scroll a large seeded workbook and check that frame times stay flat
   while the engine loads chunks.

## Left to later stages

- Real scrollbars sized to the used range (needs the cached extent exposed to the renderer).
- Map compaction that repacks fragmented chunks after heavy restructuring.
- Whole-row and whole-column selection from the headers.
