# Documentation

New here? Read [Architecture](architecture.md) first, then follow one key press through the code in
[Walkthroughs](walkthroughs.md). After that, use the tables below to find the file you need.

## Documents

| Document | Answers |
|---|---|
| [Architecture](architecture.md) | What are the parts, how do they talk to each other, and which ideas hold it together? |
| [Walkthroughs](walkthroughs.md) | What happens, function by function, when I type, scroll, jump, insert a row, save or close? |
| [Glossary](glossary.md) | What do chunk, pin, run, detached, generation... mean here? |
| [File format](file-format.md) | What is inside a workbook file, and how do I change that safely? |
| [Development](development.md) | How do I build, test, debug, add a feature and release? |
| [Design document](superpowers/specs/2026-12-14-chunked-calculation-design.md) | Why was it built this way, and what is planned (formulas, imports)? |
| [Working notes](NEXT_SESSION.md) | What is the current state, what comes next, which pitfalls are known? |

## Modules

One page per crate, each with a table of all its files.

| Crate | In one sentence |
|---|---|
| [spreadsheet-core](modules/core.md) | The shared vocabulary: cells, chunks, row and column maps, selection, messages. |
| [spreadsheet-paging](modules/paging.md) | The sheet itself: which chunks are in memory, and every change to them. |
| [spreadsheet-storage](modules/storage.md) | Reads and writes the workbook file. |
| [spreadsheet-engine](modules/engine.md) | Owns the open workbook: command queue, undo, saving, closing. |
| [spreadsheet-session](modules/session.md) | The screen's side: selection, editor, keyboard, and a copy of what is visible. |
| [spreadsheet-renderer](modules/renderer.md) | Works out what is visible and paints it. |
| [desktop-app](modules/desktop-app.md) | The window: turns input into session calls and shows menus and bars. |

`cargo doc --workspace --no-deps --document-private-items --open` shows the comments of every
function as a searchable website.

## Places to change

| I want to change | Look at |
|---|---|
| A keyboard shortcut | [`take_navigation`](../crates/desktop-app/src/app/keys.rs), then [`GridInput`](../crates/spreadsheet-session/src/session/input.rs) |
| What a key does | [`act_on`](../crates/spreadsheet-session/src/session/input.rs) |
| Mouse selection, resizing, zoom | [`grid_ui`](../crates/desktop-app/src/app/grid.rs) |
| Menus, toolbar, formula bar, status bar | [`app/chrome.rs`](../crates/desktop-app/src/app/chrome.rs) |
| The box for going to a cell | [`NameBox`](../crates/desktop-app/src/app/name_box.rs) and [`go_to`](../crates/spreadsheet-session/src/session/input.rs) |
| Scrollbars | [`infinite_scrollbar`](../crates/desktop-app/src/app/scrollbar.rs) |
| Where Ctrl+Arrow stops | [`jump_step`](../crates/spreadsheet-paging/src/sheet/jump.rs) |
| How typed text becomes a number, boolean or error | [`parse_editor_input`](../crates/spreadsheet-core/src/cell.rs) |
| How numbers are shown | [`format_general_number`](../crates/spreadsheet-core/src/cell.rs) |
| Colors, lines, text alignment, `###` | [`paint.rs`](../crates/spreadsheet-renderer/src/paint.rs) |
| Which rows and columns are visible | [`visible_layout`](../crates/spreadsheet-renderer/src/geometry.rs) |
| What Insert and Delete do to rows and columns | [`sheet/structure.rs`](../crates/spreadsheet-paging/src/sheet/structure.rs) and [`AxisMap`](../crates/spreadsheet-core/src/axis.rs) |
| Undo and redo | [`engine/undo.rs`](../crates/spreadsheet-engine/src/engine/undo.rs) and [`history.rs`](../crates/spreadsheet-engine/src/history.rs) |
| When changes are saved | [`write_due_at`](../crates/spreadsheet-engine/src/engine/persistence.rs) and [`EngineConfig`](../crates/spreadsheet-engine/src/engine/mod.rs) |
| Average, Count and Sum | [`aggregate`](../crates/spreadsheet-paging/src/sheet/aggregate.rs) and [`status_text`](../crates/spreadsheet-core/src/stats.rs) |
| How much memory the cache may use | [`CacheConfig`](../crates/spreadsheet-paging/src/types.rs) |
| Which chunks are read ahead | [`plan_region`](../crates/spreadsheet-paging/src/sheet/loading.rs) |
| What is in the file | [`codec/mod.rs`](../crates/spreadsheet-storage/src/codec/mod.rs) and [File format](file-format.md) |
| Messages between screen and engine | [`protocol.rs`](../crates/spreadsheet-core/src/protocol.rs) |
