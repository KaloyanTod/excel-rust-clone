# Architecture

The application is one giant sheet: 2^62 rows by 2^62 columns, on datasets from a few cells to
billions. Two rules follow from that size, and most of the code exists because of them:

- **Nothing may cost time or memory in proportion to the sheet.** Only the part in use is in memory.
- **The screen never waits.** Reading, writing and calculating happen on other threads.

## Three threads

```mermaid
flowchart LR
    subgraph screen["Screen thread"]
        app["desktop-app<br>window, input, menus"]
        session["session<br>selection, editor, ViewCache"]
        renderer["renderer<br>layout, painting"]
        app --> session
        app --> renderer
        renderer -. reads .-> session
    end
    subgraph engine["Engine thread"]
        eng["engine<br>queue, undo, saving"]
        paging["paging<br>VirtualSheet"]
        eng --> paging
    end
    subgraph storage["Storage thread"]
        store["storage<br>codec, redb file"]
    end
    session -- EngineCommand --> eng
    eng -- EngineEvent --> session
    eng -- StorageCommand --> store
    store -- StorageEvent --> eng
```

- The **screen thread** runs the window. It paints from its own copy of what is visible and sends
  what the user does as commands.
- The **engine thread** owns the workbook. Every change happens here, one command after the other.
- The **storage thread** owns the file. It is the only one that touches the disk.

They share no locks and exchange only messages, defined in [`protocol.rs`](../crates/spreadsheet-core/src/protocol.rs) (screen and
engine) and [`command.rs`](../crates/spreadsheet-storage/src/command.rs) (engine and storage). To understand a feature, find its message
first and follow it in both directions.

## Crates

```mermaid
flowchart TD
    app[desktop-app] --> engine & session & renderer & storage & core
    engine --> paging & storage & core
    paging --> core
    storage --> core
    session --> core
    renderer --> core
```

An arrow means "may use". The gaps matter: the session cannot reach storage, so it cannot block on
it; paging plans reads and writes but cannot perform them, so it can be tested without a disk.

## The ideas behind it

### Chunks

Cells are stored in blocks of 4096 rows by 64 columns, called chunks ([`DecodedChunk`](../crates/spreadsheet-core/src/chunk.rs)).
Chunks are what gets loaded, evicted, saved and sent to the screen. An empty chunk is not stored at
all. [`ChunkDirectory`](../crates/spreadsheet-paging/src/directory.rs) knows which chunks exist, where in each the data lies, and
the totals of each of its columns. That is enough to sum a billion rows, find the last used column,
or cross a full column with Ctrl+Down without reading any cells.

### Positions and IDs

A **position** ([`CellPosition`](../crates/spreadsheet-core/src/cell.rs)) is what the user sees: row 7, column C. An **ID**
([`CellId`](../crates/spreadsheet-core/src/cell.rs)) is a row's or column's permanent name, and cells are stored under it.
[`AxisMap`](../crates/spreadsheet-core/src/axis.rs) translates between the two, one map for rows and one for columns.

Inserting a row changes only the map. No cell moves, whatever lies below, which is why it takes
milliseconds on any amount of data. The two types are kept apart on purpose: mixing them up is a bug
that shows only after the first insert.

### The screen has a copy

The engine sends the screen the chunks around the visible area; [`ViewCache`](../crates/spreadsheet-core/src/view.rs) keeps them.
A typed value shows at once, as an overlay on that copy, until the engine confirms or refuses it.
An edit names its cell by ID, so it lands on the cell the user saw even if a row was inserted in the
meantime. Commands that name positions carry the version of the maps they were made for, and the engine refuses
one that is out of date instead of changing the wrong cells.

### Unknown is not empty

A cell can be filled, empty, or *not loaded yet*. Code that changes or counts cells must treat the
last case separately: load the chunk first, or say that the result is incomplete. A chunk that cannot
be read stays unknown and is never overwritten.

### Generations

Each change raises a chunk's generation. A write carries the generation it contains, and the answer
marks only that one as saved. So editing can go on while a write is running, and a late answer never
hides a newer change.

## Rules that must keep holding

1. The core crate uses no window, graphics, storage or threading code. The session uses no GUI
   toolkit.
2. Storage, codecs and workbook logic never run on the screen thread.
3. Nothing loads or scans data in proportion to the size of the sheet.
4. Visible and pinned chunks are never evicted; unsaved ones neither.
5. Stale data may fill the cache but never replaces a newer change.
6. Data that is not loaded, or cannot be read, is never taken for empty.
7. An idle window does no work. It neither repaints nor polls; timed work asks for a single wake-up.
8. There is no `unsafe` code.
