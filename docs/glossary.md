# Glossary

Words that have a specific meaning in this code, in alphabetical order.

| Word | Meaning |
|---|---|
| **Active cell** | The cell that typing goes into. In a selected range it is the corner that stays; the other corner is the *focus*. |
| **Axis** | Rows or columns. Code that works the same for both takes a [`DimensionAxis`](../crates/spreadsheet-core/src/dimensions.rs). |
| **Block** | Two things. A *row block* or *column block* is a chunk's number along one axis. Inside [`DecodedChunk`](../crates/spreadsheet-core/src/chunk.rs), a block is 64 rows of one column. |
| **Chunk** | 4096 rows by 64 columns, the unit of loading, evicting and saving. |
| **Clean, dirty** | A dirty chunk has changes that are not confirmed as saved. It cannot leave memory. |
| **Coverage** | Whether the totals in the status bar count everything, are still loading, or leave out cells that cannot be read. |
| **Deferred** | A read that failed and waits for its next try. |
| **Detached** | Deleted rows or columns whose cells are still stored, so that undo can bring them back. |
| **Directory** | The list of stored chunks with their bounds and totals. It is in memory completely, unlike the chunks. |
| **Edge** | The last row or column that holds data anywhere. Ctrl+Arrow stops there. |
| **Epoch** | Number of a view. A read carries it, so logs show which view asked for it. |
| **Fresh ID** | An ID from 2^62 upward, handed out to an inserted row or column and never used again. |
| **Generation** | A chunk's count of changes. A write is confirmed for one generation, so newer changes stay dirty. |
| **Geometry** | Row and column maps plus sizes. Its version tells the engine whether a command still matches what the user saw. |
| **ID** | The permanent name of a row or column. Cells are stored under IDs. |
| **Interaction pin** | A pin that a command, the active cell or the totals hold on a chunk. |
| **Overlay** | Values the user has typed and the engine has not confirmed yet, drawn over the screen's copy. |
| **Overscan** | The extra row and column laid out beyond the visible ones. |
| **Pin** | Keeps a chunk in memory. A pin does not load the chunk; planning does. |
| **Plan** | A list of what to read or write. The sheet makes plans, the engine sends them to storage. |
| **Position** | Where the user sees a cell. It changes when rows above are inserted or deleted. |
| **Quarantined, unreadable** | A chunk whose stored bytes make no sense. It is left alone and cannot be edited. |
| **Reclaim** | Clearing the cells of detached rows once undo cannot restore them. |
| **Resident** | In memory. |
| **Restore point** | The active cell saved with the workbook, selected again when it opens. |
| **Reveal** | A request to scroll until a cell is visible. |
| **Run** | A stretch of consecutive positions that show consecutive IDs. A row or column map is a list of runs; an untouched one has a single run. |
| **Spill** | Text that is too long for its cell and goes on over the empty cells to its right. |
| **Summary, bounds** | A chunk's number of cells and the rectangle they lie in. |
| **Totals** | Count, sum, smallest and largest number of each column of a chunk, kept with the directory. |
