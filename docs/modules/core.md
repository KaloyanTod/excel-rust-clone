# spreadsheet-core

The shared vocabulary. It holds the types that more than one crate uses, and the messages between the
threads. It has no window, storage or threading code and depends on no other crate of the project.

**Used by:** every other crate. **Read this first:** [`cell.rs`](../../crates/spreadsheet-core/src/cell.rs), [`chunk.rs`](../../crates/spreadsheet-core/src/chunk.rs), [`axis.rs`](../../crates/spreadsheet-core/src/axis.rs),
[`protocol.rs`](../../crates/spreadsheet-core/src/protocol.rs).

## Files

| File | What is in it |
|---|---|
| [`lib.rs`](../../crates/spreadsheet-core/src/lib.rs) | The list of everything the crate offers. |
| [`cell.rs`](../../crates/spreadsheet-core/src/cell.rs) | [`CellPosition`](../../crates/spreadsheet-core/src/cell.rs) (what the user sees) and [`CellId`](../../crates/spreadsheet-core/src/cell.rs) (where it is stored); [`CellValue`](../../crates/spreadsheet-core/src/cell.rs) and how typed text becomes one; reading names like `B12`; showing numbers. |
| [`chunk.rs`](../../crates/spreadsheet-core/src/chunk.rs) | [`DecodedChunk`](../../crates/spreadsheet-core/src/chunk.rs), the cells of one chunk; [`ChunkShape`](../../crates/spreadsheet-core/src/chunk.rs), which finds the chunk of a cell; [`ChunkSummary`](../../crates/spreadsheet-core/src/chunk.rs), its bounds; [`CellRegion`](../../crates/spreadsheet-core/src/chunk.rs), a rectangle of cells. |
| [`axis.rs`](../../crates/spreadsheet-core/src/axis.rs) | [`AxisMap`](../../crates/spreadsheet-core/src/axis.rs): which row or column is shown where. Inserting and deleting happen here. |
| [`dimensions.rs`](../../crates/spreadsheet-core/src/dimensions.rs) | Row heights and column widths: a default and the exceptions. |
| [`selection.rs`](../../crates/spreadsheet-core/src/selection.rs) | [`Selection`](../../crates/spreadsheet-core/src/selection.rs): active cell and focus, moving, extending, reading `A1:C9`. [`Arrow`](../../crates/spreadsheet-core/src/selection.rs): a direction. |
| [`aggregate.rs`](../../crates/spreadsheet-core/src/aggregate.rs) | [`ChunkTotals`](../../crates/spreadsheet-core/src/aggregate.rs): count, sum, minimum and maximum per column of a chunk. |
| [`stats.rs`](../../crates/spreadsheet-core/src/stats.rs) | The text with average, count and sum in the status bar. |
| [`view.rs`](../../crates/spreadsheet-core/src/view.rs) | [`ViewCache`](../../crates/spreadsheet-core/src/view.rs): the screen's copy of the visible chunks, with typed values on top. [`SheetView`](../../crates/spreadsheet-core/src/view.rs): what the renderer needs to know about a sheet. |
| [`protocol.rs`](../../crates/spreadsheet-core/src/protocol.rs) | [`EngineCommand`](../../crates/spreadsheet-core/src/protocol.rs) (screen to engine) and [`EngineEvent`](../../crates/spreadsheet-core/src/protocol.rs) (engine to screen). |
| [`io.rs`](../../crates/spreadsheet-core/src/io.rs) | What the sheet and storage exchange: chunks to write, loaded chunks, metadata. |
| [`error.rs`](../../crates/spreadsheet-core/src/error.rs) | [`SheetError`](../../crates/spreadsheet-core/src/error.rs). |

## How it works

**A chunk in memory.** [`DecodedChunk`](../../crates/spreadsheet-core/src/chunk.rs) keeps cells in blocks of 64 rows of one column. A
block has a 64-bit pattern that says which rows are filled, and a list with only the filled cells.
Finding a cell means counting the bits before it. Dense data takes about 25 bytes per number, and an
empty area takes nothing. Iterating goes column by column, top to bottom; the file format and the
totals rely on that order.

**A row or column map.** [`AxisMap`](../../crates/spreadsheet-core/src/axis.rs) is a list of runs. "Positions 0 to 99 show IDs 0 to
99, positions 100 to 102 show IDs 2^62 to 2^62+2, position 103 onwards shows IDs from 100" is a sheet
with three rows inserted at row 101. Looking something up is a binary search; inserting or deleting
costs time by the number of runs, not of rows.

**Values.** [`parse_editor_input`](../../crates/spreadsheet-core/src/cell.rs) tries, in this order: a leading apostrophe (always
text), `TRUE`/`FALSE`, an error such as `#N/A`, a number, and otherwise text.
[`input_text`](../../crates/spreadsheet-core/src/cell.rs) is the reverse and puts the apostrophe back when it is needed.

## Watch out for

- Never mix positions and IDs. The bug shows only after a row was inserted.
- [`ViewAvailability`](../../crates/spreadsheet-core/src/view.rs) separates "empty" from "still loading". Ask for it before you decide
  that a cell is empty.
- [`ChunkBuilder`](../../crates/spreadsheet-core/src/chunk.rs) panics if cells arrive out of order.

## Tests

At the end of each file. The map and the chunk are also compared with simple models under random
changes.
