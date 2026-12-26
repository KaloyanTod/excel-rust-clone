# Next session: how to work on this repository

Read this file first, then
[the chunked calculation design](superpowers/specs/2026-12-14-chunked-calculation-design.md) and
the [README](../README.md). Together they replace the conversation that produced them.

## The user and what they want

- The product is a giant, empty spreadsheet that analysts use however they like, on datasets
  from a few hundred cells to billions. Scale and smooth data flow matter more than anything.
- The model is Minecraft's world: disk holds the saved state of every edited chunk, memory holds
  the working set around the viewport, and the app saves state, never a history of actions.
- **Do not propose keeping the whole workbook in memory.** The user rejected that explicitly.
- Rows and columns must insert and delete exactly like Excel. This is done (stage 1).
- Cells are typed like Excel (numbers, text, booleans, errors) and chunks carry per-column totals.
  This is done (stage 2).
- Cells hold plain values and derived values: formulas, and data pulled from external sources.
- The user agreed to approach A: a dedicated engine thread owns the workbook. This is done
  (stage 3); the screen never waits for the engine or for disk.
- The user wants solutions, not lists of problems. When there are choices, pick one, say why in a
  line, and keep going. Ask only when an answer would change what gets built and nothing in the
  repository or this file answers it.
- The user asked for implementation to be committed inside the repository and pushed.

## Where things stand

Branch `claude/cool-gates-82jgds`, pushed. Latest work:

- navigation: Ctrl+Arrow with the data's edge as its limit, and a name box that goes to a typed cell
  (on the branch, not merged to `main` yet);
- scaling and robustness fixes before stage 4: chunk loads skipped by a saturated plan are requested
  once reads free up; opening lists chunks from the index; decoded chunks take 25 instead of 58 bytes
  per dense cell; a dead engine or storage thread is reported and the window can close; holding a
  scrollbar thumb at the end of its track keeps scrolling; spilled text stays visible when its column
  scrolls away; CI.
- restructure: dead code removed (`8967713`); the paged sheet moved out of core into
  `spreadsheet-paging` (`e2eacaa`); engine, codec and desktop app split into modules by concern
  (`fa688e4`, `8bc4151`, `9a88d61`, `d9c3fdc`); docs.
- stage 3: protocol and view cache (`98d1686`); the engine thread and the client session
  (`4919998`).
- stage 2: typed values, chunk totals and aggregates, columnar chunks (`ea263d6`); totals in the
  chunk index (`dea771b`); selection totals in the status bar (`d8dcb05`).
- `04a59d0` stage 1: permanent row/column IDs, data bounds, Excel-style insert/delete.

273 tests pass; formatting, clippy with `-D warnings`, and rustdoc are clean. CI
(`.github/workflows/ci.yml`) runs the same commands on every push.

### Crates

| Crate | Owns |
|---|---|
| `spreadsheet-core` | Shared vocabulary: cells and value typing, chunks, `AxisMap`, sizes, `Selection`, chunk summaries and totals, the screen/engine protocol, `core::io` (paged sheet ↔ storage messages), `ViewCache` and `SheetView`. No UI, storage or threads. |
| `spreadsheet-paging` | `VirtualSheet` in `sheet/{mod,open,cache,edit,loading,writeback,structure,aggregate,view}.rs`, `ChunkDirectory`, plan and stats types. Tests in `sheet/tests/`, grouped the same way. |
| `spreadsheet-storage` | Codecs in `codec/{metadata,chunk,index}.rs` (metadata schema 2, chunk schema 2 with schema 1 decode, chunk index entries v2 with v1 decode), redb backend on a worker thread, in-memory backend for tests. |
| `spreadsheet-engine` | `Engine` in `engine/{mod,view,stats,persistence,queue,undo}.rs`: the open workbook, command queue, undo, writeback and backoff, close protocol, reclaimer, view sync, selection totals. `spawn_engine` runs it on a thread. `tests/persistence.rs` drives the paged sheet against real storage. |
| `spreadsheet-session` | `WorkbookSession`: selection, editor, `ViewCache`, outgoing commands. Depends only on core. |
| `spreadsheet-renderer` | Viewport, zoom, hit testing, painting the grid with egui shapes. |
| `desktop-app` | Thin eframe shell in `app/{mod,startup,keys,grid,scrollbar,chrome}.rs`: input → session; session commands → engine thread; engine events → session; painting via renderer. |

### Key types

Stage 1:

- `CellPosition` is a visible position, valid below `SHEET_ROWS`/`SHEET_COLUMNS` (`2^62`).
  `CellId` is a storage address made of row and column IDs. Never mix them.
- `AxisMap` (`core/src/axis.rs`): runs mapping visible index → ID. Fresh IDs start at `2^62`.
  Insert/delete cost `O(runs)`; lookups `O(log runs)`.
- `ChunkDirectory` maps `ChunkKey` → summary (cell count and local rectangle) and optional
  `Arc<ChunkTotals>`, in key order.
- `VirtualSheet::{insert, delete, apply_axis, release_detached, reclaim_step, content_end}`.
  Deleted IDs stay stored, pinned by undo history, until released; then the reclaimer clears them.
- Engine history entries are `Change::Cells` (visible positions, valid because undo runs strictly
  in reverse, structural edits included) or `Change::Structure(StructureEdit)`.

Stage 2:

- `CellValue::{Number, Text, Bool, Error(ErrorKind)}`; `ErrorKind::code` is the on-disk code.
- `ChunkTotals`, `RangeAggregate { totals, missing, scanned }` with `needed()`;
  `VirtualSheet::aggregate(region)`; storage `ChunkIndexEntry` and
  `OpenedWorkbook::{chunk_summaries, chunk_totals}`.

Stage 3:

- `core/src/protocol.rs`: `EngineCommand`, `EngineEvent`, `Geometry`, `ViewChunk`, `EngineState`,
  `CloseState`, `CommandSeq`. `core/src/view.rs`: `ViewCache` and `ViewAvailability`.
- `VirtualSheet::{cell_id, position_of, set_size, geometry, view_keys, view_chunk}` serve the
  engine's view sync.
- `engine/src/engine/`: `Engine` and `EngineConfig` (`mod.rs`, with `finish_batch`, which emits
  status, state and totals when they change), the `Queued`/`Op`/`Step` queue (`queue.rs`),
  `sync_view` (`view.rs`), `refresh_selection_stats` (`stats.rs`).
- `engine/src/thread.rs`: `spawn_engine`, `EngineHandle` (dropping it sends `Close` and does not
  join), `StorageEvents`, `StorageStart`.
- `session/src/tests.rs`: `Harness` runs session and engine in lockstep (`pump`) and checks the
  view against the engine after every step. `session/tests/threaded.rs` runs both threads on a
  real file.

Navigation:

- `Jump` and `VirtualSheet::jump_step` (`sheet/jump.rs`): the search for a Ctrl+Arrow target. It keeps
  its place, so the chunks it asks for load and leave one by one. Stored totals answer for full and
  empty columns, so a billion filled rows take about 0.1 s and no loads.
- `EngineCommand::Jump` runs in the command queue, after the edits sent before it.
  `EngineEvent::Jumped` carries the target; the screen owns the selection.
- `WorkbookSession::input(GridInput)` (`session/input.rs`) takes every key press on the grid and holds
  back keys that follow a waiting jump or edit. `go_to` selects a typed name.
- `CellPosition::from_a1` and `Selection::from_a1` read names; stage 4's parser can use them.

## Next: stage 4, formulas

Follow "Stage 4 specification" in the design document. Its decisions are made; do not reopen
them:

- `Cell { value, formula: Option<Arc<Formula>> }`; references by `CellId`, ranges by corner IDs,
  text regenerated from the maps;
- order labels on `AxisMap` (`u128`, stable under insert and delete) for range membership;
- the dependency index on disk in label space (`dependents` per label block, `wide_ranges` loaded
  at open), filled-down formulas as runs;
- out-of-date marks stored per chunk; a sliced scheduler on the engine thread, visible cells
  first, chunk totals for clean covered chunks;
- chunk schema 3 with a formula section (template palette, ID deltas, run-length encoding).

Suggested order, one commit each:

1. Parser and evaluator in a new crate `spreadsheet-formula` that depends only on core and reads
   cells through a lookup trait, so the language is tested without a sheet or storage; Excel's
   error and type rules; property tests that parse → print → parse is stable.
2. Order labels in `AxisMap`, with a randomized test against a model list of IDs under random
   inserts and deletes, including exhausted gaps.
3. Formulas in `Cell`, chunk schema 3, the formula bar showing formula text.
4. The dependency index and out-of-date marks; the scheduler; `#CYCLE!`.
5. Range functions reading chunk totals; an end-to-end test that a `SUM` over a reopened
   workbook loads only edge chunks.

Tests to write first (watch each fail): reference text follows inserted and deleted rows; a range
shrinks when its corner rows are deleted and becomes `#REF!` when all are; editing a precedent in an
unloaded chunk marks its dependents without loading them; reopening finishes marked work; a cycle
shows `#CYCLE!`; a filled-down column of formulas stores as runs.

## Later stages (see the design document)

5. External data sources and streaming imports written directly in chunk format.

Also pending:

- Page Up/Down, Home/End, and scrollbars sized to the used range;
- paste and a basic CSV import: typing is the only way to get data in, and formulas need data;
- compaction of fragmented row/column maps;
- whole-row and whole-column selection from the headers.

Known problem, not fixed: selecting part of the rows of more than 64 chunks (over 4096 columns wide)
whose cells do not fit the cache makes `refresh_selection_stats` load and evict the same chunks
without end.

## How to work

### Process

- Test first for every behavior: write the test, run it, see it fail for the expected reason,
  implement, see it pass. For new core data structures add a randomized test against a naive
  model, then plant a bug to confirm the test catches it.
- Keep these invariants:
  - nothing loads or scans data proportional to sheet size;
  - storage, codec and workbook logic never run on the screen thread (the session depends only
    on core);
  - unknown (unloaded or unreadable) data is never treated as empty;
  - idle never repaints continuously (wakeups go through `request_repaint_after`);
  - no `unsafe`.
- Finish each stage with: all validation commands clean, a run of the real app for any UI
  change, README and design document updated, a commit, a push.
- Run the unslop skill (technical-documentation mode, editing only the passages it flags) on new
  documentation if the skill is available.

### Where code goes

The restructure set these rules; keep them so files stay small and crates stay decoupled.

- A type used by more than one crate goes in `spreadsheet-core`; a type only one crate uses
  stays in that crate. Core never gains storage, threading or UI code.
- A crate depends on the fewest crates it can. The session and renderer depend only on core; the
  paging crate plans I/O and depends only on core; only the engine and the app see storage.
- A large type's methods are split into child modules by concern (`impl` blocks in
  `sheet/edit.rs`, `engine/queue.rs`, `app/grid.rs`...). The struct and its private types stay in
  `mod.rs`; children start with `use super::*;` and mark helpers their siblings call
  `pub(super)`. A private type only one child uses lives in that child.
- Tests sit beside the behaviour they cover: inline `mod tests` for one file, a `tests/`
  directory mirroring the modules when a type's tests outgrow one file.
- Over about 500 production lines, a file is due for a split.

### Validation (all must pass before a commit)

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets
cargo doc --workspace --no-deps
```

### Commit and push

- Commit on `claude/cool-gates-82jgds` and push there. Use the attribution lines the session
  provides. Do not open a pull request unless asked.
- If a push returns 403, the Claude GitHub App lacks access to the repository: tell the user, who
  can fix it in GitHub settings. Do not retry in a loop.
- `workbook.redb` is ignored and untracked; never commit workbook files.

### Running the app in a cloud container

The container has no display. Install once per container:

```bash
apt-get install -y -q mesa-vulkan-drivers libegl1 libegl-mesa0 xdotool libxkbcommon-x11-0 libxcursor1 libxi6 libxrandr2
```

Then:

```bash
Xvfb :99 -screen 0 1280x800x24 &
DISPLAY=:99 EXCEL_RUST_WORKBOOK=/tmp/w.redb target/debug/desktop-app &
```

- Run `xdotool windowfocus --sync <id>` before sending keys; without a window manager, keystrokes
  are lost otherwise. Find the id with `xdotool search --name "Infinite Streaming"`.
- At 100% zoom, cell A1's centre is at (105, 114); rows are 24 px apart and columns 100 px apart.
  The File menu is at (12, 9) and its Quit item at (22, 55).
- Take screenshots with `import -window root -crop WxH+X+Y file.png` and stack several with
  `convert a.png b.png -append out.png`.
- Stop `Xvfb` and the app when done. The `libEGL ... DRI3` warning is expected.
- To check what was saved, a throwaway Cargo project in the scratchpad that depends on
  `spreadsheet-storage` by path can open the workbook with `spawn_native_worker_for_path` and
  print the metadata and chunk summaries. Build it with `CARGO_TARGET_DIR` set to the
  repository's `target` so dependencies are reused.

## Pitfalls met so far

- Re-plan loads only for chunks that are visible or pinned (`has_unrequested_loads`). Those stay
  once loaded. Prefetched chunks can be evicted, so re-planning for them never ends.
- Whoever pins a chunk must also call `plan_view`; a pin alone requests nothing.
- `DecodedChunk::iter` runs in column, then row order. The codec and `ChunkTotals::of` rely on it.
  `ChunkBuilder` panics on cells out of order, so validate input before pushing.
- Every redb write goes through `RedbBackend::begin_write`. A commit without quick repair makes the
  next open after a crash scan the whole file.
- A worker that panics must drop the database while unwinding; dropping it later lets redb commit
  state the panic interrupted.
- On Windows the app can be tested off-screen: move the window to x = -6000 with `SetWindowPos`, post
  key messages to its handle, and capture it with `PrintWindow(…, 2)`. Wait 30 ms between key-down and
  key-up, or no text arrives. For Ctrl, set the key state with `AttachThreadInput` and
  `SetKeyboardState`. Tab reaches the menus, the name box and the formula bar. Posted mouse input does
  not work there, so test mouse behaviour headlessly (`Track` in `app/scrollbar.rs`, `Screen` in
  `app/name_box.rs`).
- egui's `Response::has_focus` is false while another window is in front. Use
  `memory.has_focus(id)` to decide whether a text field is still being edited.
- Key presses must go through `WorkbookSession::input`. A key that acts at once can hit the wrong cell
  while a jump is still waiting for a chunk.
- The app takes 3 to 5 seconds to show its window under Xvfb (software Vulkan); wait about 7
  seconds before `xdotool search`.
- `cargo fmt --all` fails while a crate still declares a module whose file was moved away.
- The engine loads and sends the active cell's chunk as soon as it knows the selection, so a test
  that discards storage requests before selecting may discard the one it later looks for.
- Session tests go through `Harness`; call its methods (they pump) rather than the session's.
- Randomized tests need more than one cache size. With a tiny cache, chunks are evicted before
  they can go stale; with a roomy one, chunks stay resident after writeback and become
  clean-then-dirty with old totals. The aggregate model test runs both, and only the roomy run
  caught a planted "trust stored totals of dirty chunks" bug.
- A caller of `aggregate` must pin `needed()`, not only `missing`; otherwise loading the missing
  chunks can evict the scanned ones and the next attempt is incomplete again.
- Clippy 1.97 flags `x % n == 0` (`manual_is_multiple_of`) and long boxed closure types
  (`type_complexity`; use a local `type` alias in tests).
- `postcard::to_extend` needs the `use-std` feature, which is off; use `to_allocvec`.
- The codebase-memory MCP named in `AGENTS.md` was not connected in cloud sessions. If it is
  missing, read files directly.
- Scripted text replacement: rustfmt reflows import lists, so read the current text before
  replacing it and assert each match occurs exactly once. Renaming `CellPosition` by plain text
  also hits `LocalCellPosition`.
- egui shortcut patterns ignore extra Shift/Alt: test Shift+Arrow before Arrow, and Ctrl+Shift+Z
  before Ctrl+Z. egui's own keyboard zoom is disabled because Ctrl+- and Ctrl++ belong to row
  delete and insert.
- `egui::RawInput` has no `modifiers` field in 0.36; key events carry their own modifiers.
- Session tests assert on status substrings ("disk full", "could not be read", "Close canceled",
  "disconnected", "permission denied", "Inserted 1 row", "past the last row"). Keep those words
  when rewording messages.
- The app forwards session commands in both `logic()` and at the end of `ui()`; the engine wakes
  the screen through `request_repaint` when events arrive, so the screen schedules no timers.
- The session sets `geometry_changed` when a `Geometry` or `Resized` event arrives; the app then
  relayouts the renderer.
