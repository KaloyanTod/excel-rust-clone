# Development

## Build and run

Install the current stable [Rust toolchain](https://rustup.rs) (1.97 or newer).

```bash
cargo run -p desktop-app              # debug build
cargo run -p desktop-app --release    # use this to judge speed
```

| Variable | Effect |
|---|---|
| `EXCEL_RUST_WORKBOOK` | Path of the workbook. The default is `workbook.redb` in the current directory. |
| `RUST_LOG` | What is logged to the terminal, for example `spreadsheet_storage=debug,spreadsheet_engine=trace`. |
| `WGPU_BACKEND` | Graphics backend, for example `vulkan`. On Windows the default is DX12. |

Opening a workbook is much slower in a debug build, because redb then checks the whole file.

## Checks

All of these must pass before a commit. CI (`.github/workflows/ci.yml`) runs them on every push, the
tests on both Linux and Windows.

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets
cargo doc --workspace --no-deps --document-private-items
python tools/check_docs.py
```

The last one checks the documentation: links must lead somewhere, functions named in it must still
exist in the linked file, and every source file must be listed in `docs/modules`. If you rename or
move something, it tells you which pages to change.

## Tests

| Where | What it is good for |
|---|---|
| `mod tests` at the end of a file | One function or type. |
| [`sheet/tests/mod.rs`](../crates/spreadsheet-paging/src/sheet/tests/mod.rs) and its neighbours | The sheet without engine or disk. Random edits are compared with a simple model. |
| [`tests.rs`](../crates/spreadsheet-engine/src/tests.rs) | The engine with a recorded storage; the test decides when a read or write answers. |
| [`tests/persistence.rs`](../crates/spreadsheet-engine/tests/persistence.rs) | The sheet with a real file. |
| [`tests.rs`](../crates/spreadsheet-session/src/tests.rs) | Session and engine together, step by step. Best place for "the user does X and sees Y". |
| [`tests/threaded.rs`](../crates/spreadsheet-session/tests/threaded.rs) | The real threads, including what happens when one dies. |
| [`tests/paint.rs`](../crates/spreadsheet-renderer/tests/paint.rs) | What is painted where. |

Run a single test with `cargo test -p spreadsheet-session keys_pressed_during_a_jump`.

Write the test first and watch it fail; a test that never failed proves little. For anything with many
cases, compare random input with a simple model, then plant a bug to see that the test notices.

## Finding a problem

1. Look up the action in [Walkthroughs](walkthroughs.md) and set a breakpoint, or log, at the step
   where screen, engine and storage hand over.
2. Decide on which side it goes wrong. If the engine's data is right but the screen is not, look at
   [`sync_view`](../crates/spreadsheet-engine/src/engine/view.rs) and [`ViewCache`](../crates/spreadsheet-core/src/view.rs).
3. `RUST_LOG=spreadsheet_storage=debug` shows every read and write with its size and duration.
4. The status bar shows how many chunks are in memory and how large they are.

## Where new code goes

- A type that several crates need belongs in `spreadsheet-core`, everything else in the crate that
  uses it. Core stays free of storage, threads and user interface.
- A crate depends on as few others as possible. The session and the renderer know only core.
- When a type grows, split its methods into files by topic, like [`sheet/mod.rs`](../crates/spreadsheet-paging/src/sheet/mod.rs) and its
  neighbours: the struct stays in `mod.rs`, the files next to it start with `use super::*;`.
- At about 500 lines without tests, a file should be split.
- Every public item needs a comment; the compiler warns about missing ones, and CI treats that as an
  error. Say what it does and what a caller must know, not how each line works.

## Recipes

**Add a keyboard shortcut.** Add a variant to [`GridInput`](../crates/spreadsheet-session/src/session/input.rs), carry it out in
[`act_on`](../crates/spreadsheet-session/src/session/input.rs), map the key in [`take_navigation`](../crates/desktop-app/src/app/keys.rs), and add it to the
controls in the README. Keys must go through [`input`](../crates/spreadsheet-session/src/session/input.rs): one that acts at once
could hit the wrong cell while a jump is still loading.

**Add a command that changes the workbook.** Add it to [`EngineCommand`](../crates/spreadsheet-core/src/protocol.rs) and to
[`Op`](../crates/spreadsheet-engine/src/engine/queue.rs). Decide in [`step`](../crates/spreadsheet-engine/src/engine/queue.rs) what it needs, carry it out in
[`run`](../crates/spreadsheet-engine/src/engine/queue.rs), and record it for undo. If it names positions, include the geometry
version.

**Add a kind of cell value.** Extend [`CellValue`](../crates/spreadsheet-core/src/cell.rs). The compiler then points to every place
that must handle it, among them the chunk codec, which needs a [new version](file-format.md#changing-the-format).

**Load a chunk for some purpose.** Pin it with [`pin_chunk`](../crates/spreadsheet-paging/src/sheet/cache.rs), then call
[`plan_view`](../crates/spreadsheet-engine/src/engine/view.rs). The pin alone loads nothing. Unpin it when you are done.

## Branches and releases

| Branch | Holds |
|---|---|
| `claude/...`, or any other name | work in progress |
| `main` | finished work; CI must be green |
| `prod` | the version to use: a commit from `main` that was also tried in the real application |

To release what is on `main`:

```bash
git switch prod
git merge --ff-only main
git push origin prod
git switch main
```

`--ff-only` refuses if `prod` has commits that `main` does not have. Make fixes on `main` first, then
release them, and that never happens. To go back to an earlier version, build the commit you want:
`git switch --detach <commit>`.
