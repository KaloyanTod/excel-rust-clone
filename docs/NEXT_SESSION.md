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
- The user agreed to approach A: a dedicated engine thread will own the workbook (stage 3).
- The user wants solutions, not lists of problems. When there are choices, pick one, say why in a
  line, and keep going. Ask only when an answer would change what gets built and nothing in the
  repository or this file answers it.
- The user asked for implementation to be committed inside the repository and pushed.

## Where things stand

Branch `claude/cool-gates-82jgds`, pushed. Latest commits:

- stage 2, in four commits: typed values, chunk totals and aggregates, columnar chunks
  (`ea263d6`); totals stored in the chunk index (`dea771b`); selection totals in the status bar
  (`d8dcb05`); docs.
- `04a59d0` stage 1: permanent row/column IDs, data bounds, Excel-style insert/delete.
- `fe63d46` the design document for all five stages.

191 tests pass; formatting, clippy with `-D warnings`, and rustdoc are clean.

### Crates

| Crate | Owns |
|---|---|
| `spreadsheet-core` | Cells and value typing, chunks, `VirtualSheet` (cache, dirty state, load/write plans, aggregates), `AxisMap`, `Selection`, chunk summaries and totals. No UI or GPU code. |
| `spreadsheet-storage` | Codecs (metadata schema 2, chunk schema 2 with schema 1 decode, chunk index entries v2 with v1 decode), redb backend on a worker thread, in-memory backend for tests. |
| `spreadsheet-session` | `WorkbookSession`: selection, editing, pending interactions, undo/redo, debounced writeback, retry backoff, close protocol, reclaimer, selection totals. No GUI code. |
| `spreadsheet-renderer` | Viewport, zoom, hit testing, painting the grid with egui shapes. |
| `desktop-app` | Thin eframe shell: input → session commands, storage events → session, painting via renderer. |

### Key types

Stage 1:

- `CellPosition` is a visible position, valid below `SHEET_ROWS`/`SHEET_COLUMNS` (`2^62`).
  `CellId` is a storage address made of row and column IDs. Never mix them.
- `AxisMap` (`core/src/axis.rs`): runs mapping visible index → ID. Fresh IDs start at `2^62`.
  Insert/delete cost `O(runs)`; lookups `O(log runs)`.
- `ChunkDirectory` maps `ChunkKey` → summary (cell count and local rectangle) and optional
  `Arc<ChunkTotals>`, in key order. Summaries may be loose after clears and become exact on load
  and on writeback.
- `VirtualSheet::{insert, delete, apply_axis, release_detached, reclaim_step, content_end}`.
  Deleted IDs stay stored, pinned by undo history, until released; then the reclaimer clears them.
- Session history entries are `Change::Cells` or `Change::Structure(StructureEdit)`. Evicting or
  clearing history releases detached ranges.

Stage 2:

- `CellValue::{Number, Text, Bool, Error(ErrorKind)}`; `parse_editor_input`, `display_text`,
  `input_text` (adds the apostrophe back). `ErrorKind::code` is the on-disk code: never renumber.
- `ChunkTotals` (`core/src/aggregate.rs`), `ColumnTotals`, `NeumaierSum`, `RangeTotals`,
  `RangeAggregate { totals, missing, scanned }` with `needed()`.
  `ChunkTotals::is_consistent_with(summary)` guards stored totals.
- `VirtualSheet::aggregate(region)` and `install_chunk_totals` (call after
  `install_chunk_summaries`).
- Storage: `encode_chunk_index_entry` / `decode_chunk_index_entry` → `ChunkIndexEntry`;
  `OpenedWorkbook::{chunk_summaries, chunk_totals}`. Chunk schema 2 lives in `codec.rs`
  (`PersistedChunkV2`, `ColumnSectionV2`).
- Session: `selection_stats(&mut self) -> Option<SelectionStats>` with `Coverage::{Complete,
  Loading, Partial}`; `SelectionStats::status_text` formats the status bar.

## Next: stage 3, the engine thread

Follow "Stage 3 specification" in the design document. Its decisions are made; do not reopen
them:

- a new `spreadsheet-engine` crate whose `Engine` is a synchronous struct, run on a thread by
  `spawn_engine`;
- cell edits address `CellId`s, and structural and range commands carry a `geometry_version`;
- the screen keeps a `ViewCache` (chunks shared by `Arc`, a geometry snapshot, and an optimistic
  overlay keyed by `CellId`) that implements `SheetView`;
- the migration order given there.

Tests to write first (watch each fail):

- every existing session test, ported to drive `Engine` directly (same behavior, same status
  words);
- `ViewCache`: an optimistic edit shows at once, survives an insert above it (same `CellId`, new
  visible row), clears on acknowledgement, and reverts on rejection; a randomized model test that
  interleaves edits, acknowledgements, rejections and geometry snapshots;
- an edit whose `CellId` was deleted before the engine saw it is rejected and reported;
- a structural command with a stale `geometry_version` is refused and changes nothing;
- an aggregate over unloaded chunks answers `Loading`, then `Complete` after the engine loads them,
  while the screen thread only sends the request and shows the answers;
- the engine thread with redb: type, view updates, acknowledgement, close, reopen;
- the screen thread never touches storage or `VirtualSheet`: enforce it by giving
  `spreadsheet-session` no dependency on `spreadsheet-storage`, and by having it hold only a
  `ViewCache`.

## Later stages (see the design document)

4. Formula language, dependency index stored on disk (range-level, a filled-down formula is one
   entry), out-of-date marks saved with edits, scheduler that recalculates visible cells first.
   Formula references use row/column IDs. Add referenced IDs to `content_end` so inserts past the
   data still shift references.
5. External data sources and streaming imports written directly in chunk format.

Also pending: real scrollbars sized to the used range, compaction of fragmented row/column maps,
whole-row and whole-column selection from the headers.

## How to work

### Process

- Test first for every behavior: write the test, run it, see it fail for the expected reason,
  implement, see it pass. For new core data structures add a randomized test against a naive
  model, then plant a bug to confirm the test catches it.
- Keep these invariants:
  - nothing loads or scans data proportional to sheet size;
  - storage and codec work never run while painting;
  - unknown (unloaded or unreadable) data is never treated as empty;
  - idle never repaints continuously (wakeups go through `request_repaint_after`);
  - no `unsafe`.
- Finish each stage with: all validation commands clean, a run of the real app for any UI
  change, README and design document updated, a commit, a push.
- Run the unslop skill (technical-documentation mode, editing only the passages it flags) on new
  documentation if the skill is available.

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
- `poll` runs in both `logic()` and at the end of `ui()`; only the last call's wakeup is used.
- After a structural edit, set `geometry_changed` so the renderer relayouts.
