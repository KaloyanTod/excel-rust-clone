# spreadsheet-storage

Reads and writes workbook files. A worker thread owns the open file; everybody else sends it commands
and gets events back. The bytes are described in [File format](../file-format.md).

**Used by:** [the engine](engine.md) and, to start it, [desktop-app](desktop-app.md).
**Uses:** [core](core.md).

## Files

| File | What is in it |
|---|---|
| [`lib.rs`](../../crates/spreadsheet-storage/src/lib.rs) | [`StoragePort`](../../crates/spreadsheet-storage/src/lib.rs), the only way to send a command, and [`StorageError`](../../crates/spreadsheet-storage/src/lib.rs). |
| [`command.rs`](../../crates/spreadsheet-storage/src/command.rs) | [`StorageCommand`](../../crates/spreadsheet-storage/src/command.rs) and [`StorageEvent`](../../crates/spreadsheet-storage/src/command.rs), with everything they carry. |
| [`native_worker.rs`](../../crates/spreadsheet-storage/src/native_worker.rs) | The worker thread: it takes one command after the other and reports each result. |
| [`redb_backend.rs`](../../crates/spreadsheet-storage/src/redb_backend.rs) | The database: opening, reading chunks, writing a batch in one transaction, flushing. |
| [`codec/mod.rs`](../../crates/spreadsheet-storage/src/codec/mod.rs) | What the codecs share, and the limit on how large a chunk may claim to be. |
| [`codec/metadata.rs`](../../crates/spreadsheet-storage/src/codec/metadata.rs) | Metadata to bytes and back. |
| [`codec/chunk.rs`](../../crates/spreadsheet-storage/src/codec/chunk.rs) | Chunks to bytes and back. |
| [`codec/index.rs`](../../crates/spreadsheet-storage/src/codec/index.rs) | Bounds and totals to bytes and back. |
| [`memory.rs`](../../crates/spreadsheet-storage/src/memory.rs) | A stand-in without a file, for tests. It can be slow or fail on purpose. |

## How it works

**Commands run in order.** [`worker_loop`](../../crates/spreadsheet-storage/src/native_worker.rs) handles one at a time. That is why a
flush is simple: when it is answered, everything sent before it is on disk.

**Reading.** [`load_chunks`](../../crates/spreadsheet-storage/src/redb_backend.rs) reports each damaged chunk separately, so one bad
chunk does not affect the others.

**Writing.** [`write_chunks`](../../crates/spreadsheet-storage/src/redb_backend.rs) encodes everything first and then writes it in one
transaction. An empty chunk is deleted instead of written.

**If the worker panics,** [`run_worker`](../../crates/spreadsheet-storage/src/native_worker.rs) still reports that it has stopped, and
the database is closed in a way that makes redb check the file on the next open.

## Watch out for

- Start every write with [`begin_write`](../../crates/spreadsheet-storage/src/redb_backend.rs). A commit without its setting makes
  the next open after a crash scan the whole file.
- Never list the `chunks` table for its keys: that reads every cell.
- Old files must keep opening. See [Changing the format](../file-format.md#changing-the-format).

## Tests and benchmarks

At the end of each file, including a file cut off by a crash after every kind of commit.
[`benches/chunk_codec.rs`](../../crates/spreadsheet-storage/benches/chunk_codec.rs) measures the codec: `cargo bench -p spreadsheet-storage`.
