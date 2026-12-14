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
- Cells hold plain values and derived values: formulas, and data pulled from external sources.
- The user agreed to approach A: a dedicated engine thread will own the workbook (stage 3).
- The user wants solutions, not lists of problems. When there are choices, pick one, say why in a
  line, and keep going. Ask only when an answer would change what gets built and nothing in the
  repository or this file answers it.
- The user asked for implementation to be committed inside the repository and pushed.

## Where things stand

Branch `claude/cool-gates-82jgds`, pushed. Latest commits:

- `04a59d0` stage 1: permanent row/column IDs, data bounds, Excel-style insert/delete.
- `fe63d46` the design document for all five stages.

161 tests pass; formatting, clippy with `-D warnings`, and rustdoc are clean.

### Crates

| Crate | Owns |
|---|---|
| `spreadsheet-core` | Cells, chunks, `VirtualSheet` (cache, dirty state, load/write plans), `AxisMap`, `Selection`, chunk summaries. No UI or GPU code. |
| `spreadsheet-storage` | Codecs (metadata schema 2, chunk schema 1, chunk summaries), redb backend on a worker thread, in-memory backend for tests. |
| `spreadsheet-session` | `WorkbookSession`: selection, editing, pending interactions, undo/redo, debounced writeback, retry backoff, close protocol, reclaimer. No GUI code. |
| `spreadsheet-renderer` | Viewport, zoom, hit testing, painting the grid with egui shapes. |
| `desktop-app` | Thin eframe shell: input → session commands, storage events → session, painting via renderer. |

### Key types (stage 1)

- `CellPosition` is a visible position, valid below `SHEET_ROWS`/`SHEET_COLUMNS` (`2^62`).
  `CellId` is a storage address made of row and column IDs. Never mix them.
- `AxisMap` (`core/src/axis.rs`): runs mapping visible index → ID. Fresh IDs start at `2^62`.
  Insert/delete cost `O(runs)`; lookups `O(log runs)`.
- `ChunkDirectory` maps `ChunkKey` → `ChunkSummary` (cell count and local rectangle) in key order.
  Summaries may be loose after clears and become exact on load and on writeback.
- `VirtualSheet::{insert, delete, apply_axis, release_detached, reclaim_step, content_end}`.
  Deleted IDs stay stored, pinned by undo history, until released; then the reclaimer clears them.
- Session history entries are `Change::Cells` or `Change::Structure(StructureEdit)`. Evicting or
  clearing history releases detached ranges.
- Storage writes each chunk's summary into the `chunk_index` table in the same transaction as the
  chunk and returns them in `OpenedWorkbook::chunk_summaries` (installed with
  `VirtualSheet::install_chunk_summaries`). `StorageEvent::Opened` is boxed.

## Next: stage 2, cell types and columnar chunks

Goal: values beyond text and numbers, a compact on-disk chunk format, and per-column totals in
each chunk summary so stage 4 can sum huge ranges without loading them.

Decisions already made (do not reopen them):

1. **Value types:** add `Bool` and `Error(ErrorKind)` to `CellValue`. The error kinds are
   `#DIV/0!`, `#N/A`, `#NAME?`, `#NULL!`, `#NUM!`, `#REF!`, `#VALUE!`, `#SPILL!`, `#CALC!` and
   `#CYCLE!`.
2. **Typing rules (Excel):**
   - `TRUE`/`FALSE` (any case) become booleans;
   - typed error literals become errors;
   - a leading apostrophe forces text and is not stored;
   - when editing a text cell that would otherwise parse as a number, boolean or error, show the
     apostrophe again (derived at display time, so no extra flag is stored).
3. **Chunk schema 2 (on disk):** one section per used column, holding:
   - the sorted local rows present;
   - packed `f64` numbers;
   - a bit set for booleans;
   - small codes for errors;
   - a chunk-wide text palette (each distinct string stored once, cells hold indices).

   Keep the LZ4 frame and the size guard. Decode schema 1 forever; write schema 2 from now on.
4. **In memory, keep `DecodedChunk` as it is** (a hash map). Move to columnar memory only if
   profiling shows a need.
5. **Per-column totals:** extend `ChunkSummary` (summary version 2) with, per used column, the
   count of populated cells, numeric count, sum, min and max.
   - Use compensated (Neumaier) summation.
   - Compute them when the chunk is encoded, the same moment the exact rectangle is computed.
   - Non-resident chunks are always clean, so their stored totals are exact. Resident chunks
     compute totals from data.
   - Summary version 1 entries decode with no totals; treat them as unknown and load the chunk if
     a total is needed.
6. Expose a core API that answers count/sum/min/max for a visible rectangle. It uses stored totals
   for chunks fully inside the rectangle and scans resident or loaded chunks at the edges. Whole
   chunks that are not resident must never be loaded just to be summed.

Tests to write first (watch each fail):

- parsing: booleans, error literals, apostrophe text, `nan`/`inf` still text;
- display/edit text for each type, including the apostrophe rule;
- codec: schema 2 round trip for every type; schema 1 still decodes; equal chunks encode to
  identical bytes; corrupt sections are typed corruption; the size guard still runs before
  allocation;
- summary version 2 round trip; version 1 decodes without totals;
- totals stay exact through edit → writeback → reopen;
- a rectangle sum over many non-resident chunks reads only summaries (assert no load is
  planned), and matches a brute-force sum after loading everything.

Then update the renderer: booleans centered, errors centered; numbers stay right-aligned.

## Later stages (see the design document)

3. Engine thread owns the workbook; the screen keeps a read-only view cache and sends commands.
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
