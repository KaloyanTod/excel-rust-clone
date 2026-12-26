# spreadsheet-engine

Owns the open workbook. The engine takes commands from the screen, applies them to the
[sheet](paging.md) one after the other, has [storage](storage.md) read and write, and tells the screen
what changed.

[`Engine`](../../crates/spreadsheet-engine/src/engine/mod.rs) itself starts no thread and never waits. It reacts to a command or a
storage answer, and [`poll`](../../crates/spreadsheet-engine/src/engine/mod.rs) does what is due and says when to call it next. That is
why tests can run it step by step. [`spawn_engine`](../../crates/spreadsheet-engine/src/thread.rs) puts it on its own thread.

**Used by:** [desktop-app](desktop-app.md). **Uses:** paging, storage, core.

## Files

| File | What is in it |
|---|---|
| [`lib.rs`](../../crates/spreadsheet-engine/src/lib.rs) | What the crate offers. |
| [`thread.rs`](../../crates/spreadsheet-engine/src/thread.rs) | The engine thread: its loop, starting and joining it, and what happens if it panics. |
| [`engine/mod.rs`](../../crates/spreadsheet-engine/src/engine/mod.rs) | The struct, its settings ([`EngineConfig`](../../crates/spreadsheet-engine/src/engine/mod.rs)), and the entry points [`handle_command`](../../crates/spreadsheet-engine/src/engine/mod.rs), [`handle_storage_event`](../../crates/spreadsheet-engine/src/engine/mod.rs) and [`poll`](../../crates/spreadsheet-engine/src/engine/mod.rs). |
| [`engine/queue.rs`](../../crates/spreadsheet-engine/src/engine/queue.rs) | The command queue: what a command needs, waiting for it, carrying it out. |
| [`engine/undo.rs`](../../crates/spreadsheet-engine/src/engine/undo.rs) | Applying changes with undo, undo and redo, clearing deleted rows. |
| [`engine/view.rs`](../../crates/spreadsheet-engine/src/engine/view.rs) | What the screen sees: which chunks to load and send. |
| [`engine/stats.rs`](../../crates/spreadsheet-engine/src/engine/stats.rs) | Keeps the totals of the selection up to date. |
| [`engine/persistence.rs`](../../crates/spreadsheet-engine/src/engine/persistence.rs) | Everything about storage: opening, answers, when to save, closing. |
| [`history.rs`](../../crates/spreadsheet-engine/src/history.rs) | The undo and redo steps. |
| [`backoff.rs`](../../crates/spreadsheet-engine/src/backoff.rs) | Longer and longer delays after failures. |

## How it works

**The queue.** [`process_queue`](../../crates/spreadsheet-engine/src/engine/queue.rs) looks at the first command and asks
[`step`](../../crates/spreadsheet-engine/src/engine/queue.rs) what it needs:

| Answer | Then |
|---|---|
| `Run` | It is carried out. |
| `Wait` | Its chunks are pinned and requested. It and everything behind it wait. |
| `Refuse` | It is dropped, with a message. For example, its row was deleted in the meantime. |
| `Jumped` | Ctrl+Arrow found its target. |

Order is never changed, so the result does not depend on how fast the disk is.

**Batches.** The thread handles everything that has arrived, then calls `poll`, then sends all events
at once. [`finish_batch`](../../crates/spreadsheet-engine/src/engine/mod.rs) adds the status, state and totals only if they changed.

**Saving.** [`write_due_at`](../../crates/spreadsheet-engine/src/engine/persistence.rs) is the one place that decides when.

**Closing** goes through the stages of [`CloseStage`](../../crates/spreadsheet-engine/src/engine/mod.rs). A failed write or flush
leads back to `Open` with nothing lost.

## Watch out for

- Pinning a chunk is not enough; call [`plan_view`](../../crates/spreadsheet-engine/src/engine/view.rs) too.
- Events have an order that matters: first the changed cells, then `Done`. The screen drops its own
  copy of a typed value when `Done` arrives.
- Status texts are checked by tests ("disk full", "Close canceled", "disconnected"...).

## Tests

[`tests.rs`](../../crates/spreadsheet-engine/src/tests.rs) drives the engine with recorded storage. [`tests/persistence.rs`](../../crates/spreadsheet-engine/tests/persistence.rs) uses real
files, [`tests/thread.rs`](../../crates/spreadsheet-engine/tests/thread.rs) lets threads panic.
