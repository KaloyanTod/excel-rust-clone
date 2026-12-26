//! Versioned deterministic persistence DTOs and guarded chunk compression.

mod chunk;
mod index;
mod metadata;

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use spreadsheet_core::{
    AxisLayout, AxisMap, AxisRun, Cell, CellPosition, CellValue, ChunkKey, ChunkShape,
    ChunkSummary, ChunkTotals, ColumnTotals, DecodedChunk, ErrorKind, IdRange, LocalCellPosition,
    SHEET_COLUMNS, SHEET_ROWS,
};

use crate::{StorageError, WorkbookMetadataSnapshot};

pub use chunk::{decode_chunk, decode_chunk_with_config, encode_chunk};
pub use index::{ChunkIndexEntry, decode_chunk_index_entry, encode_chunk_index_entry};
pub use metadata::{decode_metadata, encode_metadata};

/// Default upper bound for one decoded postcard chunk payload (256 MiB).
pub const DEFAULT_MAX_DECOMPRESSED_CHUNK_BYTES: usize = 256 * 1024 * 1024;

/// Defensive codec limits applied before allocating decompression output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodecConfig {
    /// Largest accepted size from an LZ4 prepended-size header.
    pub max_decompressed_chunk_bytes: usize,
}

impl Default for CodecConfig {
    fn default() -> Self {
        Self {
            max_decompressed_chunk_bytes: DEFAULT_MAX_DECOMPRESSED_CHUNK_BYTES,
        }
    }
}

/// Refuses chunks without rows or columns.
fn validate_shape(shape: ChunkShape) -> Result<(), String> {
    if shape.rows == 0 || shape.columns == 0 {
        Err(format!(
            "chunk shape must be non-zero, got {} x {}",
            shape.rows, shape.columns
        ))
    } else {
        Ok(())
    }
}

/// A chunk holding every kind of value, shared by the chunk and index tests.
#[cfg(test)]
fn mixed_chunk() -> DecodedChunk {
    let mut chunk = DecodedChunk::default();
    let values = [
        ((0, 0), CellValue::Text("region".to_owned())),
        ((1, 0), CellValue::Text("Пример 🌍".to_owned())),
        ((2, 0), CellValue::Text("region".to_owned())),
        ((0, 3), CellValue::Number(1.5)),
        ((7, 3), CellValue::Number(-0.0)),
        ((9, 3), CellValue::Bool(true)),
        ((10, 3), CellValue::Bool(false)),
        ((11, 3), CellValue::Bool(true)),
        ((12, 3), CellValue::Error(ErrorKind::NotAvailable)),
        ((4095, 63), CellValue::Error(ErrorKind::Cycle)),
    ];
    for ((row, column), value) in values {
        let _ = chunk.set_cell(LocalCellPosition::new(row, column), Cell::new(value));
    }
    chunk
}
