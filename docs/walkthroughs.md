# Walkthroughs

Each walkthrough follows one action through the code, in the order things happen. Open the linked
file and search for the function name.

- [One frame](#one-frame)
- [Opening a workbook](#opening-a-workbook)
- [Typing a value](#typing-a-value)
- [Scrolling to cells that are not loaded](#scrolling-to-cells-that-are-not-loaded)
- [Pressing Ctrl+Arrow](#pressing-ctrlarrow)
- [Going to a typed cell](#going-to-a-typed-cell)
- [Inserting and deleting rows](#inserting-and-deleting-rows)
- [Undo](#undo)
- [Selecting a range](#selecting-a-range)
- [Saving](#saving)
- [Closing](#closing)
- [When something fails](#when-something-fails)

## One frame

Everything on the screen starts in [`app/mod.rs`](../crates/desktop-app/src/app/mod.rs), in the `eframe::App` implementation.

1. `logic` takes the engine's events from the channel and passes them to
   [`apply_events`](../crates/spreadsheet-session/src/session.rs).
2. `ui` shows the menus and bars ([`chrome`](../crates/desktop-app/src/app/chrome.rs)), then the grid
   ([`grid_ui`](../crates/desktop-app/src/app/grid.rs)), then the status bar.
3. `send_commands` hands the engine what the session collected in this frame.

egui calls these only when there is input or when the engine asks for a repaint.

## Opening a workbook

1. [`new`](../crates/desktop-app/src/app/startup.rs) starts the engine thread with [`spawn_engine`](../crates/spreadsheet-engine/src/thread.rs).
2. The engine thread starts the storage worker ([`spawn_native_worker_for_path`](../crates/spreadsheet-storage/src/native_worker.rs)),
   which opens the file.
3. [`open_workbook`](../crates/spreadsheet-storage/src/redb_backend.rs) reads the metadata, the list of chunks, and their bounds
   and totals. It reads no cells.
4. [`workbook_opened`](../crates/spreadsheet-engine/src/engine/persistence.rs) installs all that in the sheet
   ([`install_opened`](../crates/spreadsheet-paging/src/sheet/open.rs)) and sends the screen `Opened` and `Geometry`.
5. The session selects the cell that was active last time and answers with the visible region.
   From here on it is [scrolling](#scrolling-to-cells-that-are-not-loaded).

## Typing a value

1. [`take_navigation`](../crates/desktop-app/src/app/keys.rs) turns the typed character into
   [`GridInput::Replace`](../crates/spreadsheet-session/src/session/input.rs).
2. [`input`](../crates/spreadsheet-session/src/session/input.rs) carries it out, or keeps it if an earlier key is still waiting.
3. [`begin_edit`](../crates/spreadsheet-session/src/session.rs) opens the editor. If the cell is not loaded yet, the edit waits in
   `pending_edit`.
4. [`cell_editor`](../crates/desktop-app/src/app/grid.rs) draws a text field over the cell. Enter calls
   [`commit_edit`](../crates/spreadsheet-session/src/session.rs).
5. There [`parse_editor_input`](../crates/spreadsheet-core/src/cell.rs) decides whether the text is a number, a boolean, an error
   or text. The value goes into the overlay ([`edit`](../crates/spreadsheet-core/src/view.rs)), so it shows at once, and an `Edit`
   command goes to the engine.
6. [`handle_command`](../crates/spreadsheet-engine/src/engine/mod.rs) puts it into the queue. [`process_queue`](../crates/spreadsheet-engine/src/engine/queue.rs)
   asks [`step`](../crates/spreadsheet-engine/src/engine/queue.rs) whether the chunk is loaded, then runs it.
7. [`apply_recorded`](../crates/spreadsheet-engine/src/engine/undo.rs) changes the sheet ([`apply_changes`](../crates/spreadsheet-paging/src/sheet/edit.rs))
   and records the old value for undo.
8. The engine sends `Cells` with the change and `Done` with the command's number. The session updates
   its copy and drops the overlay.
9. A moment later the change is [saved](#saving).

## Scrolling to cells that are not loaded

1. [`wheel`](../crates/desktop-app/src/app/grid.rs) or [`scrollbars_ui`](../crates/desktop-app/src/app/scrollbar.rs) moves the view with
   [`pan_by`](../crates/spreadsheet-renderer/src/controller.rs).
2. [`prepare_frame`](../crates/spreadsheet-renderer/src/controller.rs) works out the visible region, and
   [`plan_visible_region`](../crates/spreadsheet-session/src/session.rs) sends it as a `View` command if it changed.
3. [`set_view`](../crates/spreadsheet-engine/src/engine/view.rs) calls [`plan_view`](../crates/spreadsheet-engine/src/engine/view.rs). The decision which chunks
   to read, visible ones first and then their neighbours, is made in
   [`plan_region`](../crates/spreadsheet-paging/src/sheet/loading.rs).
4. The storage worker reads them ([`load_chunks`](../crates/spreadsheet-storage/src/redb_backend.rs)) and decodes them
   ([`decode_chunk`](../crates/spreadsheet-storage/src/codec/chunk.rs)).
5. [`chunks_loaded`](../crates/spreadsheet-engine/src/engine/persistence.rs) puts them into the cache. If the cache is over its
   budget, [`maintain_cache`](../crates/spreadsheet-paging/src/sheet/cache.rs) drops the chunks used least recently.
6. [`sync_view`](../crates/spreadsheet-engine/src/engine/view.rs) sends the screen what came into view, and the next frame paints
   it. Until then those cells look empty, but they count as loading.

## Pressing Ctrl+Arrow

1. [`take_navigation`](../crates/desktop-app/src/app/keys.rs) returns [`GridInput::Jump`](../crates/spreadsheet-session/src/session/input.rs).
2. [`start_jump`](../crates/spreadsheet-session/src/session/input.rs) asks the engine, because the screen knows only the cells
   nearby. Keys pressed from now on wait in the session until the answer arrives.
3. In the queue, [`step`](../crates/spreadsheet-engine/src/engine/queue.rs) calls [`jump_step`](../crates/spreadsheet-paging/src/sheet/jump.rs). It looks for
   the end of the block, then for the next filled cell, then for the end of the data. If it needs a
   chunk, the command waits for it and goes on from the same place.
4. The engine answers with `Jumped`. [`jumped`](../crates/spreadsheet-session/src/session/input.rs) selects the cell and scrolls to
   it, and [`run_waiting`](../crates/spreadsheet-session/src/session/input.rs) carries out the keys that waited.

## Going to a typed cell

1. [`NameBox::show`](../crates/desktop-app/src/app/name_box.rs) handles the text field in the upper left.
2. On Enter, [`go_to`](../crates/spreadsheet-session/src/session/input.rs) reads the name with
   [`Selection::from_a1`](../crates/spreadsheet-core/src/selection.rs) and selects the cell or range.
3. The session asks for the cell to be shown; [`apply_view_requests`](../crates/desktop-app/src/app/mod.rs) scrolls there with
   [`ensure_cell_visible`](../crates/spreadsheet-renderer/src/controller.rs).

## Inserting and deleting rows

1. [`insert_rows`](../crates/spreadsheet-session/src/session.rs) sends `Insert` with the version of the maps it was made for.
2. [`step`](../crates/spreadsheet-engine/src/engine/queue.rs) refuses it if the maps have changed since.
3. [`insert`](../crates/spreadsheet-paging/src/sheet/structure.rs) checks that no data would be pushed off the sheet and that there
   is data below at all, then changes the map with [`AxisMap::insert`](../crates/spreadsheet-core/src/axis.rs). No chunk is
   touched.
4. [`geometry_changed`](../crates/spreadsheet-engine/src/engine/view.rs) sends the new maps to the screen.

Deleting works the same way. The deleted rows' cells stay stored, marked as detached, so that undo
can bring them back. When no undo step can restore them any more,
[`reclaim_step`](../crates/spreadsheet-paging/src/sheet/structure.rs) clears them, a few chunks at a time.

## Undo

[`History`](../crates/spreadsheet-engine/src/history.rs) keeps up to 100 steps. A step holds the changed cells before and after,
or the row or column map before and after. [`apply_history`](../crates/spreadsheet-engine/src/engine/undo.rs) applies one side of
it, exactly like a new change, and selects what was selected back then.

## Selecting a range

1. The selection goes to the engine with the `View` command.
2. [`refresh_selection_stats`](../crates/spreadsheet-engine/src/engine/stats.rs) asks [`aggregate`](../crates/spreadsheet-paging/src/sheet/aggregate.rs) for
   count, sum and average. Chunks that lie fully inside the selection answer from their stored
   totals; only those at the edges are read.
3. [`status_text`](../crates/spreadsheet-core/src/stats.rs) writes the text in the status bar.

## Saving

1. [`poll`](../crates/spreadsheet-engine/src/engine/mod.rs) notices the change. [`write_due_at`](../crates/spreadsheet-engine/src/engine/persistence.rs) waits
   for 400 ms without edits, but never longer than 2 s.
2. [`submit_writeback`](../crates/spreadsheet-engine/src/engine/persistence.rs) takes the unsaved chunks
   ([`take_writeback_plan`](../crates/spreadsheet-paging/src/sheet/writeback.rs)) and sends them to storage.
3. [`write_chunks`](../crates/spreadsheet-storage/src/redb_backend.rs) writes chunks, index entries and metadata in one
   transaction.
4. [`acknowledge_write`](../crates/spreadsheet-paging/src/sheet/writeback.rs) marks exactly the written generations as saved.

Moving the selection alone writes nothing. The active cell is saved along with the next change and when
closing.

## Closing

1. The window's close button does not close it yet: `logic` cancels it and calls
   [`request_close`](../crates/spreadsheet-session/src/session.rs).
2. [`advance_close`](../crates/spreadsheet-engine/src/engine/persistence.rs) waits for the queue, freezes edits and has everything
   written.
3. [`submit_close_flush_if_ready`](../crates/spreadsheet-engine/src/engine/persistence.rs) asks for a final flush. Only when it is
   confirmed ([`flushed`](../crates/spreadsheet-engine/src/engine/persistence.rs)) does the storage worker stop.
4. The engine reports `Stopped`, [`ready_to_exit`](../crates/spreadsheet-session/src/session.rs) becomes true, and
   [`exit_if_ready`](../crates/desktop-app/src/app/mod.rs) closes the window.

## When something fails

| What | What happens | Where |
|---|---|---|
| A read fails | It is tried again after 250 ms, then after longer and longer delays. | [`chunks_loaded`](../crates/spreadsheet-engine/src/engine/persistence.rs), [`Backoff`](../crates/spreadsheet-engine/src/backoff.rs) |
| One chunk is damaged | It becomes read-only and is never overwritten. Everything else works. | [`mark_unreadable`](../crates/spreadsheet-paging/src/sheet/loading.rs) |
| A write fails | The changes stay unsaved and are written again later. A close in progress is canceled. | [`chunks_written`](../crates/spreadsheet-engine/src/engine/persistence.rs) |
| The storage thread dies | Editing stops and the status bar says why. | [`run_worker`](../crates/spreadsheet-storage/src/native_worker.rs), [`disconnected`](../crates/spreadsheet-engine/src/engine/persistence.rs) |
| The engine thread dies | The same. The window can still be closed. | [`run`](../crates/spreadsheet-engine/src/thread.rs) |
| The program is killed | The file is intact up to the last save and opens normally. | [`begin_write`](../crates/spreadsheet-storage/src/redb_backend.rs) |
