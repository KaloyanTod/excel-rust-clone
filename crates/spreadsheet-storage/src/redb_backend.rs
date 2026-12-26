//! Synchronous redb operations used exclusively by the native worker thread.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
    time::Instant,
};

use redb::{
    Database, ReadOnlyTable, ReadableDatabase, ReadableTable, ReadableTableMetadata,
    TableDefinition, WriteTransaction,
};
use spreadsheet_core::{ChunkKey, ChunkShape, ChunkTotals, ChunkWriteSnapshot};

use crate::{
    ChunkWriteAcknowledgement, LoadedBatch, LoadedChunk, OpenedWorkbook, StorageError,
    UnreadableChunk, WorkbookMetadataSnapshot, decode_chunk, decode_chunk_index_entry,
    decode_metadata, encode_chunk, encode_chunk_index_entry, encode_metadata,
};

/// Memory for redb's own page cache, which defaults to 1 GiB. It adds to the
/// decoded chunk budget and mostly repeats what that cache holds, so it stays
/// small. Write batches larger than half of it reach the file before commit.
const PAGE_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// The only key of the metadata table.
const WORKBOOK_METADATA_KEY: &str = "workbook";

/// Stable workbook metadata table. No redb type is exposed outside this module.
const METADATA: TableDefinition<&str, &[u8]> = TableDefinition::new("metadata");
/// Sparse independently encoded chunk values.
const CHUNKS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("chunks");
/// Bounds of each stored chunk, written in the same transaction as the chunk.
const CHUNK_INDEX: TableDefinition<&[u8], &[u8]> = TableDefinition::new("chunk_index");

/// An open workbook file. All calls block, so only the storage worker makes
/// them.
pub(crate) struct RedbBackend {
    database: Database,
}

impl RedbBackend {
    /// Opens the file, or creates it if it does not exist.
    pub(crate) fn open(path: &Path) -> Result<Self, StorageError> {
        let database = Database::builder()
            .set_cache_size(PAGE_CACHE_BYTES)
            .create(path)
            .map_err(|error| StorageError::Open(error.to_string()))?;
        Self::from_database(database)
    }

    /// Takes over an open database and makes sure its tables exist.
    fn from_database(database: Database) -> Result<Self, StorageError> {
        let backend = Self { database };
        backend.initialize_tables()?;
        Ok(backend)
    }

    /// Reads what the sheet must know before any cell is loaded: the metadata,
    /// which chunks exist, and their bounds and totals.
    pub(crate) fn open_workbook(&self) -> Result<OpenedWorkbook, StorageError> {
        let read = self
            .database
            .begin_read()
            .map_err(|error| StorageError::Transaction(error.to_string()))?;
        let metadata = {
            let table = read
                .open_table(METADATA)
                .map_err(|error| StorageError::Transaction(error.to_string()))?;
            table
                .get(WORKBOOK_METADATA_KEY)
                .map_err(|error| StorageError::Transaction(error.to_string()))?
                .map(|value| decode_metadata(value.value()))
                .transpose()?
        };
        let chunk_shape = metadata
            .as_ref()
            .map_or_else(ChunkShape::default, |snapshot| snapshot.chunk_shape);
        let index = read
            .open_table(CHUNK_INDEX)
            .map_err(|error| StorageError::Transaction(error.to_string()))?;
        let allocated_chunks = {
            let chunks = read
                .open_table(CHUNKS)
                .map_err(|error| StorageError::Transaction(error.to_string()))?;
            let count = |table: &ReadOnlyTable<&[u8], &[u8]>| {
                table
                    .len()
                    .map_err(|error| StorageError::Transaction(error.to_string()))
            };
            // redb stores values beside their keys, so listing the chunk table
            // reads every stored cell. Both tables are written in the same
            // transaction, so equal counts mean the index has the same keys.
            // Chunks from version 1 workbooks have no entry until they are
            // rewritten, and a bad index key must not hide a chunk.
            let indexed = if count(&index)? == count(&chunks)? {
                chunk_keys(&index, chunk_shape)
                    .inspect_err(|error| tracing::warn!(%error, "listing chunks without the index"))
                    .ok()
            } else {
                None
            };
            match indexed {
                Some(keys) => keys,
                None => chunk_keys(&chunks, chunk_shape)?,
            }
        };
        let (chunk_summaries, chunk_totals) = {
            let mut summaries = HashMap::new();
            let mut totals = HashMap::new();
            let entries = index
                .iter()
                .map_err(|error| StorageError::Transaction(error.to_string()))?;
            for entry in entries {
                let (key, value) =
                    entry.map_err(|error| StorageError::Transaction(error.to_string()))?;
                let Ok(key) = decode_chunk_key(key.value()) else {
                    continue;
                };
                // A bad entry only makes that chunk's bounds conservative and
                // sends aggregates to the chunk itself.
                match decode_chunk_index_entry(value.value(), chunk_shape) {
                    Some(entry) if allocated_chunks.contains(&key) => {
                        let _ = summaries.insert(key, entry.summary);
                        if let Some(entry_totals) = entry.totals {
                            let _ = totals.insert(key, entry_totals);
                        }
                    }
                    _ => tracing::warn!(?key, "ignoring unusable chunk index entry"),
                }
            }
            (summaries, totals)
        };
        Ok(OpenedWorkbook {
            metadata,
            allocated_chunks,
            chunk_summaries,
            chunk_totals,
        })
    }

    /// Loads a batch. Transaction failures fail the whole batch; an invalid
    /// key or undecodable value is reported per key in `unreadable`.
    pub(crate) fn load_chunks(
        &self,
        keys: &[ChunkKey],
        shape: ChunkShape,
    ) -> Result<LoadedBatch, StorageError> {
        let read = self
            .database
            .begin_read()
            .map_err(|error| StorageError::Transaction(error.to_string()))?;
        let table = read
            .open_table(CHUNKS)
            .map_err(|error| StorageError::Transaction(error.to_string()))?;
        let mut seen = HashSet::with_capacity(keys.len());
        let mut batch = LoadedBatch {
            chunks: Vec::with_capacity(keys.len()),
            unreadable: Vec::new(),
        };
        let read_started = Instant::now();
        let mut decode_seconds = 0.0_f64;
        let mut encoded_bytes = 0_usize;
        let mut decoded_bytes = 0_usize;
        for &key in keys {
            if !seen.insert(key) {
                continue;
            }
            if let Err(reason) = validate_chunk_key(key, shape) {
                batch.unreadable.push(UnreadableChunk {
                    key,
                    error: StorageError::CorruptChunk { key, reason },
                });
                continue;
            }
            let encoded_key = encode_chunk_key(key);
            let data = match table
                .get(encoded_key.as_slice())
                .map_err(|error| StorageError::Transaction(error.to_string()))?
            {
                Some(value) => {
                    encoded_bytes = encoded_bytes.saturating_add(value.value().len());
                    let decode_started = Instant::now();
                    let decoded = decode_chunk(key, shape, value.value());
                    decode_seconds += decode_started.elapsed().as_secs_f64();
                    match decoded {
                        Ok(decoded) => {
                            decoded_bytes =
                                decoded_bytes.saturating_add(decoded.estimated_decoded_bytes());
                            Some(Arc::new(decoded))
                        }
                        Err(error) => {
                            tracing::error!(%error, ?key, "quarantining unreadable chunk");
                            batch.unreadable.push(UnreadableChunk { key, error });
                            continue;
                        }
                    }
                }
                None => None,
            };
            batch.chunks.push(LoadedChunk { key, data });
        }
        tracing::debug!(
            requested_chunks = keys.len(),
            loaded_chunks = batch
                .chunks
                .iter()
                .filter(|chunk| chunk.data.is_some())
                .count(),
            unreadable_chunks = batch.unreadable.len(),
            encoded_bytes,
            decoded_bytes,
            read_time_ms = read_started.elapsed().as_secs_f64() * 1000.0,
            decode_time_ms = decode_seconds * 1000.0,
            "loaded sparse workbook chunks"
        );
        Ok(batch)
    }

    /// Writes a batch in one transaction: chunks, their index entries and the
    /// metadata all become visible together or not at all. An empty chunk is
    /// deleted.
    pub(crate) fn write_chunks(
        &self,
        snapshots: &[ChunkWriteSnapshot],
        metadata: Option<&WorkbookMetadataSnapshot>,
        shape: ChunkShape,
    ) -> Result<Vec<ChunkWriteAcknowledgement>, StorageError> {
        // Encode everything before the transaction begins, so that a chunk that
        // cannot be encoded leaves the file untouched.
        let encode_started = Instant::now();
        let mut seen = HashSet::with_capacity(snapshots.len());
        let mut prepared = Vec::with_capacity(snapshots.len());
        let mut acknowledgements = Vec::with_capacity(snapshots.len());
        for snapshot in snapshots {
            validate_chunk_key(snapshot.key, shape).map_err(StorageError::Codec)?;
            for (local, _) in snapshot.data.iter() {
                shape
                    .global_id(snapshot.key, local)
                    .map_err(|error| StorageError::Codec(error.to_string()))?;
            }
            if !seen.insert(snapshot.key) {
                return Err(StorageError::Codec(format!(
                    "write batch contains duplicate chunk key {:?}",
                    snapshot.key
                )));
            }
            let deleted = snapshot.data.is_empty();
            let value = if deleted {
                None
            } else {
                let summary = snapshot.data.summary().ok_or_else(|| {
                    StorageError::Codec("non-empty chunk has no bounds".to_owned())
                })?;
                let entry = encode_chunk_index_entry(summary, &ChunkTotals::of(&snapshot.data))?;
                Some((encode_chunk(shape, &snapshot.data)?, entry))
            };
            prepared.push((encode_chunk_key(snapshot.key), value));
            acknowledgements.push(ChunkWriteAcknowledgement {
                key: snapshot.key,
                generation: snapshot.generation,
                deleted,
            });
        }
        let encoded_metadata = metadata.map(encode_metadata).transpose()?;
        let encoded_bytes = prepared
            .iter()
            .filter_map(|(_, value)| value.as_ref())
            .map(|(chunk, _)| chunk.len())
            .sum::<usize>()
            .saturating_add(encoded_metadata.as_ref().map_or(0, Vec::len));
        let encode_time_ms = encode_started.elapsed().as_secs_f64() * 1000.0;

        let transaction_started = Instant::now();
        let write = self.begin_write()?;
        {
            let mut chunks = write
                .open_table(CHUNKS)
                .map_err(|error| StorageError::Transaction(error.to_string()))?;
            let mut index = write
                .open_table(CHUNK_INDEX)
                .map_err(|error| StorageError::Transaction(error.to_string()))?;
            for (key, value) in &prepared {
                if let Some((chunk, summary)) = value {
                    let _ = chunks
                        .insert(key.as_slice(), chunk.as_slice())
                        .map_err(|error| StorageError::Transaction(error.to_string()))?;
                    let _ = index
                        .insert(key.as_slice(), summary.as_slice())
                        .map_err(|error| StorageError::Transaction(error.to_string()))?;
                } else {
                    let _ = chunks
                        .remove(key.as_slice())
                        .map_err(|error| StorageError::Transaction(error.to_string()))?;
                    let _ = index
                        .remove(key.as_slice())
                        .map_err(|error| StorageError::Transaction(error.to_string()))?;
                }
            }
        }
        {
            let mut metadata_table = write
                .open_table(METADATA)
                .map_err(|error| StorageError::Transaction(error.to_string()))?;
            if let Some(encoded) = &encoded_metadata {
                let _ = metadata_table
                    .insert(WORKBOOK_METADATA_KEY, encoded.as_slice())
                    .map_err(|error| StorageError::Transaction(error.to_string()))?;
            }
        }
        write
            .commit()
            .map_err(|error| StorageError::Transaction(error.to_string()))?;
        tracing::debug!(
            chunks = snapshots.len(),
            deletions = acknowledgements.iter().filter(|ack| ack.deleted).count(),
            encoded_bytes,
            encode_time_ms,
            transaction_time_ms = transaction_started.elapsed().as_secs_f64() * 1000.0,
            "persisted sparse workbook transaction"
        );
        Ok(acknowledgements)
    }

    /// Immediate durability is redb's default. An empty commit is therefore a
    /// FIFO durability barrier for every earlier worker command.
    pub(crate) fn flush(&self) -> Result<(), StorageError> {
        let transaction_started = Instant::now();
        let write = self.begin_write()?;
        let result = write
            .commit()
            .map_err(|error| StorageError::Transaction(error.to_string()));
        tracing::debug!(
            transaction_time_ms = transaction_started.elapsed().as_secs_f64() * 1000.0,
            success = result.is_ok(),
            "completed workbook durability barrier"
        );
        result
    }

    /// Starts every write this backend makes. Quick repair saves redb's
    /// allocator state in the commit; without it, reopening after a crash walks
    /// the whole file. Only the last commit before the crash counts, so no
    /// write may skip it.
    fn begin_write(&self) -> Result<WriteTransaction, StorageError> {
        let mut write = self
            .database
            .begin_write()
            .map_err(|error| StorageError::Transaction(error.to_string()))?;
        write.set_quick_repair(true);
        Ok(write)
    }

    /// Creates missing tables, so that later reads can rely on them.
    fn initialize_tables(&self) -> Result<(), StorageError> {
        let write = self.begin_write()?;
        {
            let _metadata = write
                .open_table(METADATA)
                .map_err(|error| StorageError::Transaction(error.to_string()))?;
        }
        {
            let _chunks = write
                .open_table(CHUNKS)
                .map_err(|error| StorageError::Transaction(error.to_string()))?;
        }
        {
            let _index = write
                .open_table(CHUNK_INDEX)
                .map_err(|error| StorageError::Transaction(error.to_string()))?;
        }
        write
            .commit()
            .map_err(|error| StorageError::Transaction(error.to_string()))
    }
}

/// Lists the keys of a table keyed by chunk. This also reads every value.
fn chunk_keys(
    table: &ReadOnlyTable<&[u8], &[u8]>,
    shape: ChunkShape,
) -> Result<HashSet<ChunkKey>, StorageError> {
    let mut keys = HashSet::new();
    let entries = table
        .iter()
        .map_err(|error| StorageError::Transaction(error.to_string()))?;
    for entry in entries {
        let (key, _) = entry.map_err(|error| StorageError::Transaction(error.to_string()))?;
        let decoded = decode_chunk_key(key.value())?;
        validate_chunk_key(decoded, shape).map_err(StorageError::CorruptMetadata)?;
        if !keys.insert(decoded) {
            return Err(StorageError::CorruptMetadata(format!(
                "duplicate chunk table key {decoded:?}"
            )));
        }
    }
    Ok(keys)
}

/// Refuses keys no cell could have.
fn validate_chunk_key(key: ChunkKey, shape: ChunkShape) -> Result<(), String> {
    let maximum = shape.maximum_key();
    if key.row_block <= maximum.row_block && key.column_block <= maximum.column_block {
        Ok(())
    } else {
        Err(format!(
            "chunk key {key:?} is outside coordinate boundary for shape {shape:?}"
        ))
    }
}

/// Encodes a numeric chunk key as two ordered big-endian u64 values.
#[must_use]
pub fn encode_chunk_key(key: ChunkKey) -> [u8; 16] {
    let mut bytes = [0_u8; 16];
    bytes[..8].copy_from_slice(&key.row_block.to_be_bytes());
    bytes[8..].copy_from_slice(&key.column_block.to_be_bytes());
    bytes
}

/// Decodes and validates the exact 16-byte chunk table key format.
pub fn decode_chunk_key(bytes: &[u8]) -> Result<ChunkKey, StorageError> {
    let bytes: [u8; 16] = bytes.try_into().map_err(|_| {
        StorageError::CorruptMetadata(format!(
            "chunk table key must be exactly 16 bytes, got {}",
            bytes.len()
        ))
    })?;
    let row_block = u64::from_be_bytes(
        bytes[..8]
            .try_into()
            .map_err(|_| StorageError::CorruptMetadata("invalid row block key".to_owned()))?,
    );
    let column_block = u64::from_be_bytes(
        bytes[8..]
            .try_into()
            .map_err(|_| StorageError::CorruptMetadata("invalid column block key".to_owned()))?,
    );
    Ok(ChunkKey::new(row_block, column_block))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        io,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use redb::{
        Database, ReadableDatabase, RepairSession, StorageBackend, Table, TableHandle,
        backends::InMemoryBackend,
    };
    use spreadsheet_core::{
        Cell, CellPosition, CellValue, ChunkKey, ChunkShape, ChunkSummary, ChunkWriteSnapshot,
        DecodedChunk, LocalCellPosition,
    };
    use tempfile::tempdir;

    use super::{RedbBackend, decode_chunk_key, encode_chunk_key};
    use crate::{StorageError, WorkbookMetadataSnapshot};

    fn metadata() -> WorkbookMetadataSnapshot {
        WorkbookMetadataSnapshot {
            chunk_shape: ChunkShape::default(),
            active_cell: CellPosition::new(5_000_000, 77),
            populated_cell_count: 1,
            default_row_height: 20.0,
            default_column_width: 96.0,
            row_height_overrides: vec![(5_000_000, 30.0)],
            column_width_overrides: vec![(77, 140.0)],
            row_layout: spreadsheet_core::AxisMap::identity(spreadsheet_core::SHEET_ROWS).layout(),
            column_layout: spreadsheet_core::AxisMap::identity(spreadsheet_core::SHEET_COLUMNS)
                .layout(),
            detached_rows: Vec::new(),
            detached_columns: Vec::new(),
            generation: 11,
        }
    }

    fn populated_chunk() -> DecodedChunk {
        let mut chunk = DecodedChunk::default();
        let _ = chunk.set_cell(
            LocalCellPosition::new(17, 3),
            Cell::new(CellValue::Text("durable".to_owned())),
        );
        chunk
    }

    /// An in-memory workbook file that counts the bytes redb reads from it and
    /// can be copied while the database is open.
    #[derive(Debug, Clone, Default)]
    struct MemoryFile {
        file: Arc<InMemoryBackend>,
        bytes_read: Arc<AtomicUsize>,
    }

    impl MemoryFile {
        /// The file as a crash at this moment would leave it.
        fn crashed_copy(&self) -> InMemoryBackend {
            let mut bytes = vec![0; self.file.len().expect("length") as usize];
            StorageBackend::read(&*self.file, 0, &mut bytes).expect("file reads");
            let copy = InMemoryBackend::new();
            copy.set_len(bytes.len() as u64).expect("copy grows");
            StorageBackend::write(&copy, 0, &bytes).expect("copy writes");
            copy
        }
    }

    impl StorageBackend for MemoryFile {
        fn len(&self) -> io::Result<u64> {
            self.file.len()
        }

        fn read(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
            let _ = self.bytes_read.fetch_add(out.len(), Ordering::Relaxed);
            StorageBackend::read(&*self.file, offset, out)
        }

        fn set_len(&self, len: u64) -> io::Result<()> {
            self.file.set_len(len)
        }

        fn sync_data(&self) -> io::Result<()> {
            self.file.sync_data()
        }

        fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
            StorageBackend::write(&*self.file, offset, data)
        }
    }

    /// Stores one copy of `data` per row block below `count` and returns the keys.
    fn write_column_of_chunks(
        backend: &RedbBackend,
        count: u64,
        data: DecodedChunk,
    ) -> HashSet<ChunkKey> {
        let data = Arc::new(data);
        let snapshots = (0..count)
            .map(|row_block| ChunkWriteSnapshot {
                key: ChunkKey::new(row_block, 0),
                generation: 1,
                data: data.clone(),
            })
            .collect::<Vec<_>>();
        let _ = backend
            .write_chunks(&snapshots, Some(&metadata()), ChunkShape::default())
            .expect("chunks commit");
        snapshots.iter().map(|snapshot| snapshot.key).collect()
    }

    /// Changes `chunk_index` behind the backend's back.
    fn edit_index(backend: &RedbBackend, edit: impl FnOnce(&mut Table<&[u8], &[u8]>)) {
        let write = backend.database.begin_write().expect("write transaction");
        edit(&mut write.open_table(super::CHUNK_INDEX).expect("index table"));
        write.commit().expect("index edit commits");
    }

    #[test]
    fn opening_a_workbook_does_not_read_its_chunks() {
        // Without a page cache every page redb touches is read from the file.
        let file = MemoryFile::default();
        let database = Database::builder()
            .set_cache_size(0)
            .create_with_backend(file.clone())
            .expect("database opens");
        let backend = RedbBackend::from_database(database).expect("tables initialize");
        let mut data = DecodedChunk::default();
        let mut noise = 1_u64;
        for row in 0..4096 {
            for column in 0..4 {
                noise = noise
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                let _ = data.set_cell(
                    LocalCellPosition::new(row, column),
                    Cell::new(CellValue::Number(noise as f64)),
                );
            }
        }
        let chunk_bytes = crate::encode_chunk(ChunkShape::default(), &data)
            .expect("chunk encodes")
            .len();
        let keys = write_column_of_chunks(&backend, 8, data);

        let _ = file.bytes_read.swap(0, Ordering::Relaxed);
        let opened = backend.open_workbook().expect("workbook opens");
        let bytes_read = file.bytes_read.load(Ordering::Relaxed);

        assert_eq!(opened.allocated_chunks, keys);
        assert_eq!(opened.chunk_summaries.len(), keys.len());
        assert!(
            bytes_read < chunk_bytes,
            "read {bytes_read} bytes to list 8 chunks of {chunk_bytes} bytes"
        );
    }

    #[test]
    fn a_crash_after_any_commit_reopens_without_a_full_repair() {
        let file = MemoryFile::default();
        let database = Database::builder()
            .create_with_backend(file.clone())
            .expect("database opens");
        let backend = RedbBackend::from_database(database).expect("tables initialize");
        // redb calls back only when it has to walk the whole file.
        let crash = |moment: &str| {
            let reopened = Database::builder()
                .set_repair_callback(RepairSession::abort)
                .create_with_backend(file.crashed_copy());
            assert!(reopened.is_ok(), "crash after {moment}: {reopened:?}");
        };
        crash("creating the tables");
        let _ = write_column_of_chunks(&backend, 1, populated_chunk());
        crash("a chunk write");
        backend.flush().expect("flush succeeds");
        crash("a flush");
    }

    #[test]
    fn chunks_without_an_index_entry_are_still_listed() {
        let directory = tempdir().expect("temporary directory");
        let backend =
            RedbBackend::open(&directory.path().join("workbook.redb")).expect("database opens");
        let keys = write_column_of_chunks(&backend, 3, populated_chunk());
        let unindexed = ChunkKey::new(1, 0);
        edit_index(&backend, |index| {
            let _ = index
                .remove(encode_chunk_key(unindexed).as_slice())
                .expect("entry removes");
        });

        let opened = backend.open_workbook().expect("workbook opens");
        assert_eq!(opened.allocated_chunks, keys);
        assert_eq!(opened.chunk_summaries.len(), 2);
        assert!(!opened.chunk_summaries.contains_key(&unindexed));
    }

    #[test]
    fn a_malformed_index_key_does_not_hide_the_chunk_it_replaced() {
        let directory = tempdir().expect("temporary directory");
        let backend =
            RedbBackend::open(&directory.path().join("workbook.redb")).expect("database opens");
        let keys = write_column_of_chunks(&backend, 3, populated_chunk());
        let outside = encode_chunk_key(ChunkKey::new(u64::MAX, 0));
        let mut replaced = encode_chunk_key(ChunkKey::new(1, 0)).to_vec();
        // Both stand-ins keep the two tables the same length.
        for unusable in [[1_u8, 2, 3].as_slice(), outside.as_slice()] {
            edit_index(&backend, |index| {
                let entry = index
                    .remove(replaced.as_slice())
                    .expect("entry removes")
                    .expect("entry exists")
                    .value()
                    .to_vec();
                let _ = index
                    .insert(unusable, entry.as_slice())
                    .expect("entry inserts");
            });
            replaced = unusable.to_vec();

            let opened = backend.open_workbook().expect("workbook opens");
            assert_eq!(opened.allocated_chunks, keys, "index key {unusable:?}");
            assert_eq!(opened.chunk_summaries.len(), 2, "index key {unusable:?}");
        }
    }

    #[test]
    fn a_chunk_key_outside_the_sheet_is_corrupt_metadata() {
        let directory = tempdir().expect("temporary directory");
        let backend =
            RedbBackend::open(&directory.path().join("workbook.redb")).expect("database opens");
        let outside = encode_chunk_key(ChunkKey::new(u64::MAX, 0));
        let write = backend.database.begin_write().expect("write transaction");
        for table in [super::CHUNKS, super::CHUNK_INDEX] {
            let mut table = write.open_table(table).expect("table opens");
            let _ = table
                .insert(outside.as_slice(), [1_u8].as_slice())
                .expect("key inserts");
        }
        write.commit().expect("keys commit");
        assert!(matches!(
            backend.open_workbook(),
            Err(StorageError::CorruptMetadata(_))
        ));
    }

    #[test]
    fn an_undecodable_index_entry_still_lists_its_chunk() {
        let directory = tempdir().expect("temporary directory");
        let backend =
            RedbBackend::open(&directory.path().join("workbook.redb")).expect("database opens");
        let keys = write_column_of_chunks(&backend, 3, populated_chunk());
        let damaged = ChunkKey::new(1, 0);
        edit_index(&backend, |index| {
            let _ = index
                .insert(encode_chunk_key(damaged).as_slice(), [9_u8].as_slice())
                .expect("entry inserts");
        });

        let opened = backend.open_workbook().expect("workbook opens");
        assert_eq!(opened.allocated_chunks, keys);
        assert_eq!(opened.chunk_summaries.len(), 2);
        assert!(!opened.chunk_summaries.contains_key(&damaged));
    }

    #[test]
    fn chunk_key_bytes_round_trip_and_preserve_numeric_order() {
        let mut keys = vec![
            ChunkKey::new(u64::MAX, 0),
            ChunkKey::new(1, u64::MAX),
            ChunkKey::new(1, 2),
            ChunkKey::new(0, u64::MAX),
        ];
        let mut bytes = keys
            .iter()
            .copied()
            .map(encode_chunk_key)
            .collect::<Vec<_>>();
        keys.sort_unstable();
        bytes.sort_unstable();
        let decoded = bytes
            .iter()
            .map(|value| decode_chunk_key(value).expect("valid key"))
            .collect::<Vec<_>>();
        assert_eq!(decoded, keys);
        assert!(matches!(
            decode_chunk_key(&[0; 15]),
            Err(StorageError::CorruptMetadata(reason)) if reason.contains("exactly 16 bytes")
        ));
    }

    #[test]
    fn workbook_uses_exactly_the_metadata_and_chunks_tables() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("workbook.redb");
        let backend = RedbBackend::open(&path).expect("database opens");
        let read = backend.database.begin_read().expect("read transaction");
        let mut names = read
            .list_tables()
            .expect("tables list")
            .map(|table| table.name().to_owned())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["chunk_index", "chunks", "metadata"]);
    }

    #[test]
    fn transaction_persists_chunks_metadata_and_reopen_directory() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("workbook.redb");
        let key = ChunkKey::new(1_220, 1);
        let chunk = populated_chunk();
        {
            let backend = RedbBackend::open(&path).expect("database opens");
            let acknowledgements = backend
                .write_chunks(
                    &[ChunkWriteSnapshot {
                        key,
                        generation: 3,
                        data: Arc::new(chunk.clone()),
                    }],
                    Some(&metadata()),
                    ChunkShape::default(),
                )
                .expect("transaction commits");
            assert_eq!(acknowledgements.len(), 1);
            backend.flush().expect("flush succeeds");
        }

        let reopened = RedbBackend::open(&path).expect("database reopens");
        let opened = reopened.open_workbook().expect("directory scans");
        let mut expected_metadata = metadata();
        expected_metadata.generation = 0;
        assert_eq!(opened.metadata, Some(expected_metadata));
        assert_eq!(opened.allocated_chunks, [key].into_iter().collect());
        let loaded = reopened
            .load_chunks(&[key], ChunkShape::default())
            .expect("chunk loads")
            .chunks;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].data.as_deref(), Some(&chunk));
    }

    #[test]
    fn one_corrupt_chunk_does_not_poison_its_batch() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("workbook.redb");
        let good = ChunkKey::new(1, 0);
        let corrupt = ChunkKey::new(2, 0);
        let backend = RedbBackend::open(&path).expect("database opens");
        backend
            .write_chunks(
                &[ChunkWriteSnapshot {
                    key: good,
                    generation: 1,
                    data: Arc::new(populated_chunk()),
                }],
                Some(&metadata()),
                ChunkShape::default(),
            )
            .expect("good chunk commits");
        {
            let write = backend.database.begin_write().expect("write transaction");
            {
                let mut chunks = write.open_table(super::CHUNKS).expect("chunks table");
                let _ = chunks
                    .insert(
                        encode_chunk_key(corrupt).as_slice(),
                        [1_u8, 2, 3].as_slice(),
                    )
                    .expect("corrupt bytes insert");
            }
            write.commit().expect("corrupt chunk commits");
        }

        let batch = backend
            .load_chunks(&[corrupt, good], ChunkShape::default())
            .expect("the batch itself succeeds");
        assert_eq!(batch.chunks.len(), 1);
        assert_eq!(batch.chunks[0].key, good);
        assert_eq!(batch.chunks[0].data.as_deref(), Some(&populated_chunk()));
        assert_eq!(batch.unreadable.len(), 1);
        assert_eq!(batch.unreadable[0].key, corrupt);
        assert!(matches!(
            batch.unreadable[0].error,
            StorageError::CorruptChunk { key, .. } if key == corrupt
        ));
    }

    #[test]
    fn chunk_summaries_are_stored_with_their_chunks() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("workbook.redb");
        let key = ChunkKey::new(8, 9);
        let backend = RedbBackend::open(&path).expect("database opens");
        let write = |data: DecodedChunk, generation| {
            backend
                .write_chunks(
                    &[ChunkWriteSnapshot {
                        key,
                        generation,
                        data: Arc::new(data),
                    }],
                    Some(&metadata()),
                    ChunkShape::default(),
                )
                .expect("write commits")
        };
        let _ = write(populated_chunk(), 1);
        let opened = backend.open_workbook().expect("directory scans");
        assert_eq!(
            opened.chunk_summaries.get(&key),
            Some(&ChunkSummary::single(LocalCellPosition::new(17, 3)))
        );

        let _ = write(DecodedChunk::default(), 2);
        assert!(
            backend
                .open_workbook()
                .expect("directory scans")
                .chunk_summaries
                .is_empty()
        );
    }

    #[test]
    fn empty_snapshot_removes_persisted_chunk_key() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("workbook.redb");
        let key = ChunkKey::new(8, 9);
        let backend = RedbBackend::open(&path).expect("database opens");
        backend
            .write_chunks(
                &[ChunkWriteSnapshot {
                    key,
                    generation: 1,
                    data: Arc::new(populated_chunk()),
                }],
                Some(&metadata()),
                ChunkShape::default(),
            )
            .expect("insert commits");
        let acknowledgements = backend
            .write_chunks(
                &[ChunkWriteSnapshot {
                    key,
                    generation: 2,
                    data: Arc::new(DecodedChunk::default()),
                }],
                None,
                ChunkShape::default(),
            )
            .expect("delete commits");
        assert!(acknowledgements[0].deleted);
        assert!(
            backend
                .open_workbook()
                .expect("directory scans")
                .allocated_chunks
                .is_empty()
        );
        assert_eq!(
            backend
                .load_chunks(&[key], ChunkShape::default())
                .expect("load succeeds")
                .chunks[0]
                .data,
            None
        );
    }
}
