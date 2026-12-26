# spreadsheet-paging

The sheet itself. [`VirtualSheet`](../../crates/spreadsheet-paging/src/sheet/mod.rs) behaves like one huge sheet but keeps only some
chunks in memory. It decides what to read, write and evict, and performs every change to cells, rows
and columns.

It does no input or output. It returns *plans* ("read these chunks"), and somebody else carries them
out and reports back.

**Used by:** [the engine](engine.md) only. **Uses:** [core](core.md).

## Files

| File | What is in it |
|---|---|
| [`lib.rs`](../../crates/spreadsheet-paging/src/lib.rs) | The rules every part of the crate must keep. |
| [`directory.rs`](../../crates/spreadsheet-paging/src/directory.rs) | [`ChunkDirectory`](../../crates/spreadsheet-paging/src/directory.rs): which chunks are stored, their bounds and totals. |
| [`types.rs`](../../crates/spreadsheet-paging/src/types.rs) | What the sheet takes and returns: plans, changes, cache settings. |
| [`sheet/mod.rs`](../../crates/spreadsheet-paging/src/sheet/mod.rs) | The struct, its private types and simple questions such as [`availability`](../../crates/spreadsheet-paging/src/sheet/mod.rs). |
| [`sheet/open.rs`](../../crates/spreadsheet-paging/src/sheet/open.rs) | An empty sheet, and filling it with what storage found in a file. |
| [`sheet/loading.rs`](../../crates/spreadsheet-paging/src/sheet/loading.rs) | [`plan_region`](../../crates/spreadsheet-paging/src/sheet/loading.rs) decides what to read; [`complete_load`](../../crates/spreadsheet-paging/src/sheet/loading.rs) takes the result. Failed and damaged chunks. |
| [`sheet/cache.rs`](../../crates/spreadsheet-paging/src/sheet/cache.rs) | Pins, eviction and memory counting. |
| [`sheet/edit.rs`](../../crates/spreadsheet-paging/src/sheet/edit.rs) | Setting and clearing cells, alone or many at once, and sizes. |
| [`sheet/structure.rs`](../../crates/spreadsheet-paging/src/sheet/structure.rs) | Inserting and deleting rows and columns, undoing that, and clearing what was deleted. |
| [`sheet/aggregate.rs`](../../crates/spreadsheet-paging/src/sheet/aggregate.rs) | Count, sum, minimum and maximum of a rectangle. |
| [`sheet/jump.rs`](../../crates/spreadsheet-paging/src/sheet/jump.rs) | Where Ctrl+Arrow goes. |
| [`sheet/writeback.rs`](../../crates/spreadsheet-paging/src/sheet/writeback.rs) | What to save, confirming it, and closing. |
| [`sheet/view.rs`](../../crates/spreadsheet-paging/src/sheet/view.rs) | What the engine sends the screen: maps and chunks. |

## How it works

**States of a chunk.**

```mermaid
stateDiagram-v2
    [*] --> Stored: listed in the directory
    Stored --> Reading: plan_region
    Reading --> Clean: complete_load
    Reading --> Deferred: fail_load
    Deferred --> Stored: retry_deferred_loads
    Reading --> Unreadable: mark_unreadable
    Clean --> Dirty: set_cell, clear_cell
    Dirty --> Clean: acknowledge_write
    Clean --> Stored: maintain_cache evicts it
```

**Eviction.** [`maintain_cache`](../../crates/spreadsheet-paging/src/sheet/cache.rs) drops the chunks that were used least recently
until the rest fits the budget (128 MiB). Visible, pinned and dirty chunks always stay. If they alone
need more, the cache is over its budget for a while and the engine saves early.

**All or nothing.** [`apply_changes`](../../crates/spreadsheet-paging/src/sheet/edit.rs) first checks that every chunk it needs is
loaded and only then changes the first cell. It returns the changes that reverse it, which is what
undo stores.

**Answering without loading.** [`aggregate`](../../crates/spreadsheet-paging/src/sheet/aggregate.rs) and
[`jump_step`](../../crates/spreadsheet-paging/src/sheet/jump.rs) use the stored totals wherever they are enough. If not, they name the
chunks they need, and the caller loads them and asks again.

**Deleting.** Deleted rows leave the map at once, but their cells stay stored as *detached* until undo
can no longer bring them back. [`reclaim_step`](../../crates/spreadsheet-paging/src/sheet/structure.rs) then clears one chunk per call.

## Watch out for

- A pin keeps a chunk but does not load it. Plan a read afterwards.
- After a read, plan again only if [`has_unrequested_loads`](../../crates/spreadsheet-paging/src/sheet/loading.rs) says so. Planning
  again for chunks that were only read ahead never ends, because they are evicted right away.
- Totals in the directory are exact for clean chunks only. Dirty chunks are always in memory, so look
  at their cells.
- The bounds of a chunk can include deleted rows, so they are an upper limit.

## Tests

| File | Covers |
|---|---|
| [`sheet/tests/mod.rs`](../../crates/spreadsheet-paging/src/sheet/tests/mod.rs) | Helpers. |
| [`sheet/tests/cache.rs`](../../crates/spreadsheet-paging/src/sheet/tests/cache.rs) | Loading, pins, eviction, damaged chunks, batches of edits. |
| [`sheet/tests/structure.rs`](../../crates/spreadsheet-paging/src/sheet/tests/structure.rs) | Rows and columns, undo, reclaiming. |
| [`sheet/tests/aggregate.rs`](../../crates/spreadsheet-paging/src/sheet/tests/aggregate.rs) | Totals, compared with adding up every cell. |
| [`sheet/tests/jump.rs`](../../crates/spreadsheet-paging/src/sheet/tests/jump.rs) | Ctrl+Arrow, compared with walking cell by cell. |
| [`sheet/tests/writeback.rs`](../../crates/spreadsheet-paging/src/sheet/tests/writeback.rs) | Generations, confirmations, closing. |
