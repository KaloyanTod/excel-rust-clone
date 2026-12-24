# Chunked calculation design

Status: approved direction (approach A). Stages 1 to 3 implemented; stage 4 next.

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
values immediately. Stage 3 built this: `Engine` owns the `VirtualSheet` on the engine thread
and the session keeps a `ViewCache`.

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
Excel does. Since stage 3 this runs on the engine thread.

## Stage 3 specification (implemented)

The screen thread runs no workbook logic. The engine thread owns everything authoritative; the
screen keeps a read-only view of what it shows.

### Threads and crates

- `spreadsheet-engine`: `Engine` is a plain struct that owns the `VirtualSheet`, undo `History`,
  a FIFO queue of document commands, writeback debounce and retry backoff, the close protocol, the
  reclaimer, the screen's view and selection totals. It exposes `handle_command`,
  `handle_storage_event`, `poll(now) -> Option<Duration>` and `take_events`.
- `spawn_engine(config, start_storage, on_events)` runs it on a thread. One channel carries
  screen commands and storage completions (the storage worker's callback posts through
  `StorageEvents`). The loop handles everything queued, polls, and hands the batch of events to
  `on_events`; the app forwards each batch to the screen and requests a repaint.
- `WorkbookSession` is the screen's side: selection, edit buffer, `ViewCache`, status, engine
  state and selection totals. It collects commands (`take_commands`) and applies events
  (`apply_events`). It depends only on core.

### Command queue

Document commands (edit, clear, insert, delete, undo, redo) run in the order they arrive. A command
whose chunks are not resident pins them, requests them, and holds every command behind it until
they load. Nothing is dropped because the selection moved. A command whose chunks turn out
unreadable is refused with a status message. Close waits for the queue to drain.

### Addressing rule

Cell edits name cells by `CellId`. The screen translates with its geometry snapshot when the user
types, so an edit lands on the cell the user saw even if an insert or delete is processed first; if
the ID was deleted meanwhile, the engine refuses the edit. Clear, insert and delete carry the
`geometry` version they were issued against; the engine refuses a stale one ("The rows or columns
changed before this command arrived; nothing was done"). The engine sends new geometry right after
each map change, so only input sent before it arrives can be stale. Resizes name the row or column
by ID and need no version.

### View protocol

- `View { region, selection }` is sent when either changes (`region` is `None` before the first
  layout). The engine plans loads for the region and pins, saves the active cell as the restore
  point, records the selection with undo steps, and keeps selection totals current.
- `View { chunks, dropped }` events: the visible region widened by one chunk, plus the active
  cell's chunk, as each becomes known (resident, empty or unreadable). Chunks are shared by `Arc`;
  the first edit after sharing copies the chunk on the engine side.
- `Cells` after every change inside a chunk the screen holds, then `Done(seq)`, which clears the
  overlay for every command up to `seq`.
- `Geometry` on open and after every map change; `Resized` after a resize.
- `Select` after undo or redo; `Status`, `State` (undo, close, cache, unsaved) and
  `SelectionStats` when they change.

### Differences from the plan

- There is no `Aggregate` request: the engine keeps totals current for the selection sent with
  `View` and sends them when they change.
- `Close` carries no sequence number; the screen treats the close as received once a `State` event
  reports it.
- The session tests were not rewritten against `Engine`: a test harness runs the session and the
  engine in lockstep and checks after every step that the screen shows what the engine holds. The
  existing tests kept their wording, and planting a bug that stops cell updates fails them.

### Measured

A release build reading a 2.1-million-cell workbook (64 chunks of 4096 × 8 numbers) through the
engine thread: the first cell is shown 22 ms after the engine starts; scrolling 1,300 rows per
16 ms frame through all 64 chunks shows no loading cell in any frame; selecting every cell gives
exact totals after 1.1 ms; applying a batch of events costs the screen thread 7 µs at the median
and 20 µs at most.

A 100-million-cell workbook (384 dense chunks, about 1.1 GB) opens in about 15 ms with 8 MiB
resident, and in about 35 ms after a crash. The cost grows with the number of chunks, not cells; a
billion cells has not been measured. Scrolling over 12 dense chunks reads each of them once.

## Stage 4 specification (next)

Goal: formulas, as in Excel, that stay correct when the cells they read are not loaded.

### Cells and formulas

- `Cell` gains `formula: Option<Arc<Formula>>`; `value` holds the last result. Committing text that
  starts with `=` parses it; as in Excel, a formula that does not parse is refused with a message
  and the editor stays open.
- The parser and evaluator live in a new crate, `spreadsheet-formula`, that depends only on core
  and reads cells through a lookup trait; the engine wires it to the paged sheet.
- First language subset: numbers, strings, booleans, error literals; references (`A1`, `$A$1`),
  ranges (`A1:B9`, `A:A`, `1:1`); operators `+ - * / ^ & = <> < > <= >=`, unary minus and `%`;
  functions `SUM AVERAGE COUNT COUNTA MIN MAX IF IFERROR AND OR NOT ROUND ABS LEN CONCAT`. Errors
  propagate as in Excel.
- References are stored by ID: a cell reference is a `CellId` with `$` flags, a range is its two
  corner IDs. Formula text is regenerated from the current maps, so inserting rows above a
  reference rewrites it the way Excel does. A deleted single reference becomes `#REF!`; a range
  whose corner rows were deleted shrinks to the rows that remain, and becomes `#REF!` when none
  remain.

### Order labels

`AxisMap` gains an order label per ID: a `u128` that sorts IDs by visible position and never
changes when rows or columns are inserted or deleted (original IDs get `id << 64`; an inserted run
takes labels between its neighbours; a local relabel runs when a gap is used up). "Is this cell
inside that range" becomes two label comparisons, and the dependency index never shifts.

### Dependency index

- On disk, table `dependents`: precedent ranges in label space, keyed by the label block of the
  range's first row and column, each with its dependent formula cell or formula run. Loaded per
  block, never whole.
- Ranges spanning more than 64 chunks go to table `wide_ranges`, loaded at open. Each entry is one
  formula, so `SUM(A:A)` is one entry however long the column is.
- A filled-down formula is one run: a column ID, a row label range, and one template.

### Recalculation

- An edit finds dependents by label lookup and marks them out of date without loading them. Out of
  date marks are stored per chunk in the chunk index, so a reopened workbook finishes the work.
- A scheduler on the engine thread recalculates in dependency order, cells on screen first, in
  slices so commands are never held for long. Ranges use chunk totals for clean chunks they cover
  fully (the stage 2 API) and load only the edge chunks.
- A cycle evaluates to `#CYCLE!`.

### Storage

Chunk schema 3 adds a formula section per column: a palette of templates in R1C1-relative form,
then per formula cell its template index and the ID deltas of its references. Runs of identical
entries are run-length encoded, so a filled-down column of formulas costs a few bytes per cell.
Results stay in the value sections; schemas 1 and 2 still decode.

### Screen

The formula bar edits the formula; the grid shows the result. Out-of-date results stay visible with
a small marker until recalculated.

## Left to later stages

- Real scrollbars sized to the used range (needs the cached extent exposed to the renderer).
- Map compaction that repacks fragmented chunks after heavy restructuring.
- Whole-row and whole-column selection from the headers.
