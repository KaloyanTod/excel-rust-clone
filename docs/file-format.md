# File format

A workbook is a single [redb](https://docs.rs/redb) database file, usually with the ending `.redb`.
The code is in [`redb_backend.rs`](../crates/spreadsheet-storage/src/redb_backend.rs) (tables, transactions) and [`codec/mod.rs`](../crates/spreadsheet-storage/src/codec/mod.rs) (bytes).

## Tables

| Table | Key | Value |
|---|---|---|
| `metadata` | the text `workbook` | everything except the cells |
| `chunks` | chunk key, 16 bytes | the cells of one chunk, compressed |
| `chunk_index` | chunk key, 16 bytes | bounds and totals of the same chunk |

A chunk key is the row block and the column block, each as an 8-byte big-endian number, so keys sort
by row and then by column ([`encode_chunk_key`](../crates/spreadsheet-storage/src/redb_backend.rs)).

A save writes changed chunks, their index entries and the metadata in one transaction. After a crash
the file holds either all of a save or nothing of it. Every commit also stores redb's allocator state
("quick repair"), so opening after a crash does not have to scan the file.

Opening reads `metadata` and `chunk_index`, never `chunks`: redb keeps values next to their keys, so
listing that table would read every cell. Only if some chunks have no index entry, as in files from
before the index existed, are the keys read from `chunks`.

## Metadata, version 2

Encoded with [postcard](https://docs.rs/postcard) by [`encode_metadata`](../crates/spreadsheet-storage/src/codec/metadata.rs).

| Field | Meaning |
|---|---|
| `schema_version` | 2 |
| `chunk_rows`, `chunk_columns` | size of a chunk; fixed for the life of the file |
| `active_row`, `active_column` | the cell to select when opening |
| `populated_cell_count` | number of filled cells |
| `default_row_height`, `default_column_width` | sizes of rows and columns without their own |
| `row_height_overrides`, `column_width_overrides` | the others, by ID |
| `row_runs`, `column_runs` | the maps from position to ID, as (length, first ID) |
| `row_next_fresh_id`, `column_next_fresh_id` | the next ID for an inserted row or column |
| `detached_rows`, `detached_columns` | deleted IDs whose cells are still stored |

Version 1 had no maps and no deleted ranges. It still opens: every ID is then the same as its
position.

## Chunks, version 2

Postcard, compressed with LZ4, by [`encode_chunk`](../crates/spreadsheet-storage/src/codec/chunk.rs). The cells are stored column by
column:

- one list with every distinct text of the chunk, in order of first use;
- per used column: the filled rows (as distances), the kind of each value, and then the numbers, text
  numbers, booleans (one bit each) and error codes in separate lists.

Equal chunks always give equal bytes. Version 1 stored each cell with its position and still loads.

Nothing in a chunk is trusted when it is read. [`decode_chunk`](../crates/spreadsheet-storage/src/codec/chunk.rs) checks sizes
before it reserves memory, then every row, kind, length and code. If anything is wrong, only that
chunk becomes unreadable.

## Index entries, version 2

A version byte, then postcard, by [`encode_chunk_index_entry`](../crates/spreadsheet-storage/src/codec/index.rs): the number of
cells, the rectangle they lie in, and for every used column the count of cells, the count of numbers,
sum, minimum and maximum. Version 1 held only the rectangle.

An entry that is missing or contradicts itself does no harm. The chunk is then loaded whenever its
totals are needed.

## Changing the format

Files that exist must keep opening. For a new version:

1. Raise the version number in the codec and write the new layout.
2. Keep the old structure and its decoder, and choose by the version stored in the file.
3. Add a test that decodes bytes of the old version, like `schema_1_chunks_still_decode`.
4. `encoded_bytes_match_files_already_written` fails if the bytes changed by accident. Update its
   values only together with a new version number.
