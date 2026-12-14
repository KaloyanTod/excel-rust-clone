//! Sparse logical chunk addressing and decoded data.
//!
//! A missing cell record is a completely default empty cell. A missing chunk
//! means its entire logical region is empty. [`DecodedChunk`] therefore stores
//! only populated cells and never allocates logical padding.

use std::{
    collections::{BTreeMap, HashMap},
    mem::size_of,
    sync::Arc,
};

use crate::{Cell, CellId, CellPosition, CellValue, ChunkTotals, SheetError};

/// Logical rows in the settled default chunk shape.
pub const DEFAULT_CHUNK_ROWS: u32 = 4096;

/// Logical columns in the settled default chunk shape.
pub const DEFAULT_CHUNK_COLUMNS: u32 = 64;

/// A validated half-open logical cell region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CellRegion {
    /// Inclusive first row.
    pub start_row: u64,
    /// Exclusive last row boundary.
    pub end_row: u64,
    /// Inclusive first column.
    pub start_column: u64,
    /// Exclusive last column boundary.
    pub end_column: u64,
}

impl CellRegion {
    /// Creates a half-open region after validating its boundary ordering.
    pub const fn new(
        start_row: u64,
        end_row: u64,
        start_column: u64,
        end_column: u64,
    ) -> Result<Self, SheetError> {
        if start_row <= end_row && start_column <= end_column {
            Ok(Self {
                start_row,
                end_row,
                start_column,
                end_column,
            })
        } else {
            Err(SheetError::InvalidCellRegion)
        }
    }

    /// Creates the one-cell region containing `position`.
    pub fn single(position: CellPosition) -> Result<Self, SheetError> {
        if !position.is_valid() {
            return Err(SheetError::CoordinateOverflow);
        }
        Self::new(
            position.row,
            position
                .row
                .checked_add(1)
                .ok_or(SheetError::CoordinateOverflow)?,
            position.column,
            position
                .column
                .checked_add(1)
                .ok_or(SheetError::CoordinateOverflow)?,
        )
    }

    /// Returns whether this region has no logical cells.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.start_row == self.end_row || self.start_column == self.end_column
    }

    /// Returns whether its public boundaries are ordered correctly.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.start_row <= self.end_row && self.start_column <= self.end_column
    }

    /// Returns whether `position` belongs to this half-open region.
    #[must_use]
    pub const fn contains(self, position: CellPosition) -> bool {
        position.row >= self.start_row
            && position.row < self.end_row
            && position.column >= self.start_column
            && position.column < self.end_column
    }
}

/// The persisted logical shape used to interpret chunk keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChunkShape {
    /// Logical rows per chunk.
    pub rows: u32,
    /// Logical columns per chunk.
    pub columns: u32,
}

impl ChunkShape {
    /// Creates a non-zero chunk shape.
    pub const fn new(rows: u32, columns: u32) -> Result<Self, SheetError> {
        if rows == 0 || columns == 0 {
            Err(SheetError::InvalidChunkShape { rows, columns })
        } else {
            Ok(Self { rows, columns })
        }
    }

    /// Converts a storage address to its chunk key and local position.
    #[must_use]
    pub fn address(self, id: CellId) -> (ChunkKey, LocalCellPosition) {
        let rows = u64::from(self.rows);
        let columns = u64::from(self.columns);
        (
            ChunkKey {
                row_block: id.row / rows,
                column_block: id.column / columns,
            },
            LocalCellPosition {
                row: u32::try_from(id.row % rows)
                    .expect("the remainder is strictly smaller than a u32 chunk size"),
                column: u32::try_from(id.column % columns)
                    .expect("the remainder is strictly smaller than a u32 chunk size"),
            },
        )
    }

    /// Converts an in-bounds local coordinate back to a storage address.
    pub fn global_id(self, key: ChunkKey, local: LocalCellPosition) -> Result<CellId, SheetError> {
        if !self.contains_local(local) {
            return Err(SheetError::LocalPositionOutOfBounds { local, shape: self });
        }
        let row = key
            .row_block
            .checked_mul(u64::from(self.rows))
            .and_then(|start| start.checked_add(u64::from(local.row)))
            .ok_or(SheetError::CoordinateOverflow)?;
        let column = key
            .column_block
            .checked_mul(u64::from(self.columns))
            .and_then(|start| start.checked_add(u64::from(local.column)))
            .ok_or(SheetError::CoordinateOverflow)?;
        let id = CellId::new(row, column);
        if id.is_valid() {
            Ok(id)
        } else {
            Err(SheetError::CoordinateOverflow)
        }
    }

    /// Returns whether a local coordinate belongs to this shape.
    #[must_use]
    pub const fn contains_local(self, local: LocalCellPosition) -> bool {
        local.row < self.rows && local.column < self.columns
    }

    /// Returns the last valid chunk key on each logical axis.
    #[must_use]
    pub fn maximum_key(self) -> ChunkKey {
        ChunkKey {
            row_block: (u64::MAX - 1) / u64::from(self.rows),
            column_block: (u64::MAX - 1) / u64::from(self.columns),
        }
    }
}

impl Default for ChunkShape {
    fn default() -> Self {
        Self {
            rows: DEFAULT_CHUNK_ROWS,
            columns: DEFAULT_CHUNK_COLUMNS,
        }
    }
}

/// The globally addressed key for one logical chunk.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChunkKey {
    /// Zero-based row chunk.
    pub row_block: u64,
    /// Zero-based column chunk.
    pub column_block: u64,
}

impl ChunkKey {
    /// Creates a chunk key.
    #[must_use]
    pub const fn new(row_block: u64, column_block: u64) -> Self {
        Self {
            row_block,
            column_block,
        }
    }
}

/// A cell coordinate relative to the start of one chunk.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LocalCellPosition {
    /// Zero-based row within the chunk.
    pub row: u32,
    /// Zero-based column within the chunk.
    pub column: u32,
}

impl LocalCellPosition {
    /// Creates a local coordinate. Validate it against a [`ChunkShape`] before
    /// persistence or global address conversion.
    #[must_use]
    pub const fn new(row: u32, column: u32) -> Self {
        Self { row, column }
    }
}

/// A decoded sparse chunk containing populated cells only.
#[derive(Debug, Clone, Default)]
pub struct DecodedChunk {
    cells: HashMap<LocalCellPosition, Cell>,
    /// Sum of text capacities, maintained on every mutation so memory
    /// estimates never rescan the chunk.
    text_bytes: usize,
}

impl PartialEq for DecodedChunk {
    fn eq(&self, other: &Self) -> bool {
        self.cells == other.cells
    }
}

impl DecodedChunk {
    /// Returns a populated local cell, or `None` for the default empty cell.
    #[must_use]
    pub fn cell(&self, local: LocalCellPosition) -> Option<&Cell> {
        self.cells.get(&local)
    }

    /// Inserts or replaces one populated cell.
    pub fn set_cell(&mut self, local: LocalCellPosition, cell: Cell) -> Option<Cell> {
        self.text_bytes = self.text_bytes.saturating_add(text_capacity(&cell));
        let previous = self.cells.insert(local, cell);
        if let Some(previous) = &previous {
            self.text_bytes = self.text_bytes.saturating_sub(text_capacity(previous));
        }
        previous
    }

    /// Removes one populated cell.
    pub fn clear_cell(&mut self, local: LocalCellPosition) -> Option<Cell> {
        let previous = self.cells.remove(&local);
        if let Some(previous) = &previous {
            self.text_bytes = self.text_bytes.saturating_sub(text_capacity(previous));
        }
        previous
    }

    /// Returns whether the chunk has no populated records.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// Returns the number of populated cell records.
    #[must_use]
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    /// Iterates populated records in unspecified order.
    ///
    /// Persistence adapters should sort these records by local position before
    /// deterministic serialization.
    pub fn iter(&self) -> impl Iterator<Item = (&LocalCellPosition, &Cell)> {
        self.cells.iter()
    }

    /// Validates all stored local positions against `shape`.
    pub fn validate_for_shape(&self, shape: ChunkShape) -> Result<(), SheetError> {
        for local in self.cells.keys().copied() {
            if !shape.contains_local(local) {
                return Err(SheetError::LocalPositionOutOfBounds { local, shape });
            }
        }
        Ok(())
    }

    /// Computes the exact summary of populated cells, or `None` when empty.
    #[must_use]
    pub fn summary(&self) -> Option<ChunkSummary> {
        let mut locals = self.cells.keys().copied();
        let first = locals.next()?;
        let mut summary = ChunkSummary::single(first);
        for local in locals {
            summary.include(local);
        }
        Some(summary)
    }

    /// Estimates allocator-backed decoded memory used by this chunk.
    ///
    /// This is deliberately an estimate rather than process RSS. It includes
    /// the chunk value, hash-table capacity, keys, cell enums, and text string
    /// capacities.
    ///
    /// The estimate is maintained incrementally and costs O(1).
    #[must_use]
    pub fn estimated_decoded_bytes(&self) -> usize {
        let bucket_bytes = size_of::<LocalCellPosition>()
            .saturating_add(size_of::<Cell>())
            .saturating_add(1)
            .saturating_mul(self.cells.capacity());
        size_of::<Self>()
            .saturating_add(bucket_bytes)
            .saturating_add(self.text_bytes)
    }
}

fn text_capacity(cell: &Cell) -> usize {
    match &cell.value {
        CellValue::Text(text) => text.capacity(),
        CellValue::Number(_) | CellValue::Bool(_) | CellValue::Error(_) => 0,
    }
}

/// Where a stored chunk has data: its cell count and the local rectangle
/// its populated cells cover. This is the per-chunk entry of the bounds index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkSummary {
    /// Populated cells. Clearing cells lowers it; the rectangle may then be
    /// wider than necessary until the next exact recomputation.
    pub cells: u32,
    pub first_row: u32,
    pub last_row: u32,
    pub first_column: u32,
    pub last_column: u32,
}

impl ChunkSummary {
    /// The summary of a chunk holding one cell.
    #[must_use]
    pub const fn single(local: LocalCellPosition) -> Self {
        Self {
            cells: 1,
            first_row: local.row,
            last_row: local.row,
            first_column: local.column,
            last_column: local.column,
        }
    }

    /// A conservative summary covering the whole chunk, used until a chunk
    /// stored without a summary is loaded.
    #[must_use]
    pub fn whole(shape: ChunkShape) -> Self {
        Self {
            cells: shape.rows.saturating_mul(shape.columns),
            first_row: 0,
            last_row: shape.rows - 1,
            first_column: 0,
            last_column: shape.columns - 1,
        }
    }

    /// Widens the rectangle to include one more populated cell.
    pub fn include(&mut self, local: LocalCellPosition) {
        self.cells = self.cells.saturating_add(1);
        self.first_row = self.first_row.min(local.row);
        self.last_row = self.last_row.max(local.row);
        self.first_column = self.first_column.min(local.column);
        self.last_column = self.last_column.max(local.column);
    }

    /// Returns whether the summary describes a valid rectangle in `shape`.
    #[must_use]
    pub const fn fits(self, shape: ChunkShape) -> bool {
        self.first_row <= self.last_row
            && self.last_row < shape.rows
            && self.first_column <= self.last_column
            && self.last_column < shape.columns
    }
}

/// UI-side directory of chunks known to have persisted or pending data, each
/// with its [`ChunkSummary`] and, when known, its per-column [`ChunkTotals`].
/// Keys iterate in `(row_block, column_block)` order.
///
/// Totals describe the chunk's last persisted or loaded data. They are exact
/// for clean chunks; dirty chunks are always resident and must be scanned.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChunkDirectory {
    chunks: BTreeMap<ChunkKey, DirectoryEntry>,
}

#[derive(Debug, Clone, PartialEq)]
struct DirectoryEntry {
    summary: ChunkSummary,
    totals: Option<Arc<ChunkTotals>>,
}

impl DirectoryEntry {
    const fn new(summary: ChunkSummary) -> Self {
        Self {
            summary,
            totals: None,
        }
    }
}

impl ChunkDirectory {
    /// Creates an empty directory.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a directory from keys returned by storage at workbook open,
    /// with conservative whole-chunk summaries.
    #[must_use]
    pub fn from_keys(keys: impl IntoIterator<Item = ChunkKey>, shape: ChunkShape) -> Self {
        let whole = ChunkSummary::whole(shape);
        Self {
            chunks: keys
                .into_iter()
                .map(|key| (key, DirectoryEntry::new(whole)))
                .collect(),
        }
    }

    /// Returns whether storage or a pending local write owns `key`.
    #[must_use]
    pub fn contains(&self, key: &ChunkKey) -> bool {
        self.chunks.contains_key(key)
    }

    /// Returns the summary recorded for `key`.
    #[must_use]
    pub fn summary(&self, key: &ChunkKey) -> Option<ChunkSummary> {
        self.chunks.get(key).map(|entry| entry.summary)
    }

    /// Returns the stored per-column totals for `key`, if known.
    #[must_use]
    pub fn totals(&self, key: &ChunkKey) -> Option<&ChunkTotals> {
        self.chunks.get(key)?.totals.as_deref()
    }

    /// Replaces the totals for a known chunk.
    pub fn set_totals(&mut self, key: &ChunkKey, totals: Option<Arc<ChunkTotals>>) {
        if let Some(entry) = self.chunks.get_mut(key) {
            entry.totals = totals;
        }
    }

    /// Records one more populated cell in `key`, adding the chunk if needed.
    pub fn include(&mut self, key: ChunkKey, local: LocalCellPosition) {
        self.chunks
            .entry(key)
            .and_modify(|entry| entry.summary.include(local))
            .or_insert_with(|| DirectoryEntry::new(ChunkSummary::single(local)));
    }

    /// Records that one populated cell of `key` was cleared.
    pub fn note_cleared(&mut self, key: &ChunkKey) {
        if let Some(entry) = self.chunks.get_mut(key) {
            entry.summary.cells = entry.summary.cells.saturating_sub(1);
        }
    }

    /// Replaces the summary for `key`, adding the chunk if needed.
    pub fn set_summary(&mut self, key: ChunkKey, summary: ChunkSummary) {
        self.chunks
            .entry(key)
            .and_modify(|entry| entry.summary = summary)
            .or_insert_with(|| DirectoryEntry::new(summary));
    }

    /// Removes a key after the matching empty generation is acknowledged.
    pub fn remove(&mut self, key: &ChunkKey) -> bool {
        self.chunks.remove(key).is_some()
    }

    /// Returns the number of allocated chunks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    /// Returns whether no chunks are allocated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// Iterates allocated chunks and their summaries in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&ChunkKey, &ChunkSummary)> {
        self.chunks.iter().map(|(key, entry)| (key, &entry.summary))
    }

    /// Iterates allocated chunks whose row block is in `first..=last`.
    pub fn row_band(
        &self,
        first: u64,
        last: u64,
    ) -> impl Iterator<Item = (&ChunkKey, &ChunkSummary)> {
        self.chunks
            .range(ChunkKey::new(first, 0)..=ChunkKey::new(last, u64::MAX))
            .map(|(key, entry)| (key, &entry.summary))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CellRegion, ChunkDirectory, ChunkKey, ChunkShape, ChunkSummary, DecodedChunk,
        LocalCellPosition,
    };
    use crate::{Cell, CellId, CellValue, SheetError};

    #[test]
    fn address_conversion_crosses_every_chunk_boundary() {
        let shape = ChunkShape::new(4096, 64).unwrap_or_default();
        let cases = [
            (
                CellId::new(0, 0),
                ChunkKey::new(0, 0),
                LocalCellPosition::new(0, 0),
            ),
            (
                CellId::new(4095, 63),
                ChunkKey::new(0, 0),
                LocalCellPosition::new(4095, 63),
            ),
            (
                CellId::new(4096, 64),
                ChunkKey::new(1, 1),
                LocalCellPosition::new(0, 0),
            ),
            (
                CellId::new(8191, 127),
                ChunkKey::new(1, 1),
                LocalCellPosition::new(4095, 63),
            ),
            (
                CellId::new(5_000_000, 65_537),
                ChunkKey::new(1220, 1024),
                LocalCellPosition::new(2880, 1),
            ),
            (
                CellId::new(u64::MAX - 1, u64::MAX - 1),
                shape.maximum_key(),
                LocalCellPosition::new(4094, 62),
            ),
        ];

        for (position, key, local) in cases {
            assert_eq!(shape.address(position), (key, local));
            assert_eq!(shape.global_id(key, local), Ok(position));
        }
    }

    #[test]
    fn zero_sized_chunks_and_reversed_regions_are_rejected() {
        assert!(matches!(
            ChunkShape::new(0, 64),
            Err(SheetError::InvalidChunkShape { .. })
        ));
        assert!(matches!(
            CellRegion::new(2, 1, 0, 1),
            Err(SheetError::InvalidCellRegion)
        ));
    }

    #[test]
    fn sparse_chunks_store_only_populated_cells() {
        let mut chunk = DecodedChunk::default();
        let first = LocalCellPosition::new(0, 0);
        let second = LocalCellPosition::new(4095, 63);
        let _ = chunk.set_cell(first, Cell::new(CellValue::Text("A1".to_owned())));
        let _ = chunk.set_cell(second, Cell::new(CellValue::Number(2.0)));

        assert_eq!(chunk.len(), 2);
        assert!(chunk.estimated_decoded_bytes() >= std::mem::size_of::<DecodedChunk>());
        assert!(chunk.clear_cell(first).is_some());
        assert!(chunk.clear_cell(second).is_some());
        assert!(chunk.is_empty());
    }

    fn full_scan_estimate(chunk: &DecodedChunk) -> usize {
        let bucket_bytes =
            (std::mem::size_of::<LocalCellPosition>() + std::mem::size_of::<Cell>() + 1)
                * chunk.cells.capacity();
        chunk.cells.values().fold(
            std::mem::size_of::<DecodedChunk>() + bucket_bytes,
            |total, cell| match &cell.value {
                CellValue::Text(text) => total + text.capacity(),
                _ => total,
            },
        )
    }

    #[test]
    fn estimated_bytes_track_every_mutation_without_rescanning() {
        let mut chunk = DecodedChunk::default();
        let mut long = String::with_capacity(512);
        long.push_str("long text");
        let steps: Vec<(LocalCellPosition, Option<CellValue>)> = vec![
            (
                LocalCellPosition::new(0, 0),
                Some(CellValue::Text("a".to_owned())),
            ),
            (LocalCellPosition::new(0, 1), Some(CellValue::Number(1.0))),
            (LocalCellPosition::new(0, 0), Some(CellValue::Text(long))),
            (LocalCellPosition::new(0, 0), Some(CellValue::Number(2.0))),
            (
                LocalCellPosition::new(3, 3),
                Some(CellValue::Text("x".repeat(40))),
            ),
            (LocalCellPosition::new(3, 3), None),
            (LocalCellPosition::new(9, 9), None),
        ];
        for (local, value) in steps {
            match value {
                Some(value) => {
                    let _ = chunk.set_cell(local, Cell::new(value));
                }
                None => {
                    let _ = chunk.clear_cell(local);
                }
            }
            assert_eq!(chunk.estimated_decoded_bytes(), full_scan_estimate(&chunk));
        }
    }

    #[test]
    fn equality_ignores_string_capacity() {
        let mut roomy = String::with_capacity(256);
        roomy.push_str("same");
        let mut left = DecodedChunk::default();
        let mut right = DecodedChunk::default();
        let local = LocalCellPosition::new(1, 1);
        let _ = left.set_cell(local, Cell::new(CellValue::Text(roomy)));
        let _ = right.set_cell(local, Cell::new(CellValue::Text("same".to_owned())));
        assert_eq!(left, right);
    }

    #[test]
    fn directory_is_sparse() {
        let keys = [ChunkKey::new(0, 0), ChunkKey::new(1_220, 0)];
        let directory = ChunkDirectory::from_keys(keys, ChunkShape::default());
        assert_eq!(directory.len(), 2);
        assert!(!directory.contains(&ChunkKey::new(500, 0)));
    }

    #[test]
    fn summaries_cover_populated_cells_exactly() {
        let mut chunk = DecodedChunk::default();
        assert_eq!(chunk.summary(), None);
        for (row, column) in [(7, 3), (2, 9), (40, 5)] {
            let _ = chunk.set_cell(
                LocalCellPosition::new(row, column),
                Cell::new(CellValue::Number(1.0)),
            );
        }
        assert_eq!(
            chunk.summary(),
            Some(ChunkSummary {
                cells: 3,
                first_row: 2,
                last_row: 40,
                first_column: 3,
                last_column: 9,
            })
        );
    }

    #[test]
    fn directory_widens_summaries_and_starts_unknown_chunks_conservatively() {
        let shape = ChunkShape::default();
        let key = ChunkKey::new(3, 1);
        let mut directory = ChunkDirectory::from_keys([key], shape);
        assert_eq!(directory.summary(&key), Some(ChunkSummary::whole(shape)));

        let fresh = ChunkKey::new(9, 9);
        directory.include(fresh, LocalCellPosition::new(10, 4));
        directory.include(fresh, LocalCellPosition::new(2, 6));
        assert_eq!(
            directory.summary(&fresh),
            Some(ChunkSummary {
                cells: 2,
                first_row: 2,
                last_row: 10,
                first_column: 4,
                last_column: 6,
            })
        );
        directory.set_summary(fresh, ChunkSummary::single(LocalCellPosition::new(1, 1)));
        assert_eq!(
            directory.summary(&fresh).map(|summary| summary.cells),
            Some(1)
        );
        let ordered = directory.iter().map(|(key, _)| *key).collect::<Vec<_>>();
        assert_eq!(ordered, [key, fresh], "keys iterate in order");
    }
}
