//! Synchronous redb operations used exclusively by the native worker thread.

use std::{collections::HashSet, path::Path, sync::Arc, time::Instant};

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use spreadsheet_core::{ChunkKey, ChunkShape, ChunkWriteSnapshot};

use crate::{
    ChunkWriteAcknowledgement, LoadedChunk, OpenedWorkbook, StorageError, WorkbookMetadataSnapshot,
    decode_chunk, decode_metadata, encode_chunk, encode_metadata,
};

const WORKBOOK_METADATA_KEY: &str = "workbook";

/// Stable workbook metadata table. No redb type is exposed outside this module.
const METADATA: TableDefinition<&str, &[u8]> = TableDefinition::new("metadata");
/// Sparse independently encoded chunk values.
const CHUNKS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("chunks");

pub(crate) struct RedbBackend {
    database: Database,
}

impl RedbBackend {
    pub(crate) fn open(path: &Path) -> Result<Self, StorageError> {
        let database =
            Database::create(path).map_err(|error| StorageError::Open(error.to_string()))?;
        let backend = Self { database };
        backend.initialize_tables()?;
        Ok(backend)
    }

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
        let allocated_chunks = {
            let table = read
                .open_table(CHUNKS)
                .map_err(|error| StorageError::Transaction(error.to_string()))?;
            let mut keys = HashSet::new();
            let entries = table
                .iter()
                .map_err(|error| StorageError::Transaction(error.to_string()))?;
            for entry in entries {
                let (key, _) =
                    entry.map_err(|error| StorageError::Transaction(error.to_string()))?;
                let decoded = decode_chunk_key(key.value())?;
                validate_chunk_key(decoded, chunk_shape).map_err(StorageError::CorruptMetadata)?;
                if !keys.insert(decoded) {
                    return Err(StorageError::CorruptMetadata(format!(
                        "duplicate chunk table key {decoded:?}"
                    )));
                }
            }
            keys
        };
        Ok(OpenedWorkbook {
            metadata,
            allocated_chunks,
        })
    }

    pub(crate) fn load_chunks(
        &self,
        keys: &[ChunkKey],
        shape: ChunkShape,
    ) -> Result<Vec<LoadedChunk>, StorageError> {
        let read = self
            .database
            .begin_read()
            .map_err(|error| StorageError::Transaction(error.to_string()))?;
        let table = read
            .open_table(CHUNKS)
            .map_err(|error| StorageError::Transaction(error.to_string()))?;
        let mut seen = HashSet::with_capacity(keys.len());
        let mut chunks = Vec::with_capacity(keys.len());
        let read_started = Instant::now();
        let mut decode_seconds = 0.0_f64;
        let mut encoded_bytes = 0_usize;
        let mut decoded_bytes = 0_usize;
        for &key in keys {
            validate_chunk_key(key, shape).map_err(StorageError::Codec)?;
            if !seen.insert(key) {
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
                    let decoded = Arc::new(decode_chunk(key, shape, value.value())?);
                    decode_seconds += decode_started.elapsed().as_secs_f64();
                    decoded_bytes = decoded_bytes.saturating_add(decoded.estimated_decoded_bytes());
                    Some(decoded)
                }
                None => None,
            };
            chunks.push(LoadedChunk { key, data });
        }
        tracing::debug!(
            requested_chunks = keys.len(),
            loaded_chunks = chunks.iter().filter(|chunk| chunk.data.is_some()).count(),
            encoded_bytes,
            decoded_bytes,
            read_time_ms = read_started.elapsed().as_secs_f64() * 1000.0,
            decode_time_ms = decode_seconds * 1000.0,
            "loaded sparse workbook chunks"
        );
        Ok(chunks)
    }

    pub(crate) fn write_chunks(
        &self,
        snapshots: &[ChunkWriteSnapshot],
        metadata: Option<&WorkbookMetadataSnapshot>,
        shape: ChunkShape,
    ) -> Result<Vec<ChunkWriteAcknowledgement>, StorageError> {
        let encode_started = Instant::now();
        let mut seen = HashSet::with_capacity(snapshots.len());
        let mut prepared = Vec::with_capacity(snapshots.len());
        let mut acknowledgements = Vec::with_capacity(snapshots.len());
        for snapshot in snapshots {
            validate_chunk_key(snapshot.key, shape).map_err(StorageError::Codec)?;
            for (local, _) in snapshot.data.iter() {
                shape
                    .global_position(snapshot.key, *local)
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
                Some(encode_chunk(shape, &snapshot.data)?)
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
            .map(Vec::len)
            .sum::<usize>()
            .saturating_add(encoded_metadata.as_ref().map_or(0, Vec::len));
        let encode_time_ms = encode_started.elapsed().as_secs_f64() * 1000.0;

        let transaction_started = Instant::now();
        let write = self
            .database
            .begin_write()
            .map_err(|error| StorageError::Transaction(error.to_string()))?;
        {
            let mut chunks = write
                .open_table(CHUNKS)
                .map_err(|error| StorageError::Transaction(error.to_string()))?;
            for (key, value) in &prepared {
                if let Some(value) = value {
                    let _ = chunks
                        .insert(key.as_slice(), value.as_slice())
                        .map_err(|error| StorageError::Transaction(error.to_string()))?;
                } else {
                    let _ = chunks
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
        let write = self
            .database
            .begin_write()
            .map_err(|error| StorageError::Transaction(error.to_string()))?;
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

    fn initialize_tables(&self) -> Result<(), StorageError> {
        let write = self
            .database
            .begin_write()
            .map_err(|error| StorageError::Transaction(error.to_string()))?;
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
        write
            .commit()
            .map_err(|error| StorageError::Transaction(error.to_string()))
    }
}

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
    use std::sync::Arc;

    use redb::{ReadableDatabase, TableHandle};
    use spreadsheet_core::{
        Cell, CellPosition, CellValue, ChunkKey, ChunkShape, ChunkWriteSnapshot, DecodedChunk,
        LocalCellPosition,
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
        assert_eq!(names, ["chunks", "metadata"]);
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
            .expect("chunk loads");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].data.as_deref(), Some(&chunk));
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
                .expect("load succeeds")[0]
                .data,
            None
        );
    }
}
