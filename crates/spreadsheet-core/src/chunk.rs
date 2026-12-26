//! Sparse logical chunk addressing and decoded data.
//!
//! A missing cell record is a completely default empty cell. A missing chunk
//! means its entire logical region is empty. [`DecodedChunk`] therefore stores
//! only populated cells and never allocates logical padding.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    mem::replace,
};

use crate::{Cell, CellId, CellPosition, CellValue, SheetError};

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

/// Rows covered by one block: one bit each in [`Block::present`].
const BLOCK_ROWS: u32 = u64::BITS;

/// The column above the row divided by [`BLOCK_ROWS`]: one integer that sorts
/// by column, then row. The map compares it faster than a pair.
type BlockKey = u64;

/// The populated cells of [`BLOCK_ROWS`] consecutive rows of one column.
#[derive(Debug, Clone, Default, PartialEq)]
struct Block {
    /// Bit `n` is set when the block's `n`th row holds a cell. Never zero in
    /// a stored block.
    present: u64,
    /// The populated cells in row order.
    cells: Vec<Cell>,
}

impl Block {
    /// Index in `cells` of the row with bit `bit`: the populated rows above it.
    const fn index_of(&self, bit: u64) -> usize {
        (self.present & (bit - 1)).count_ones() as usize
    }

    /// Adds a cell to the empty row with bit `bit`. Returns the bytes this
    /// added to the capacity.
    fn insert(&mut self, bit: u64, cell: Cell) -> usize {
        let (len, capacity) = (self.cells.len(), self.cells.capacity());
        if len == capacity {
            // `Vec` would start at four cells and could outgrow the block.
            self.cells
                .reserve_exact(len.clamp(1, BLOCK_ROWS as usize - len));
        }
        self.cells.insert(self.index_of(bit), cell);
        self.present |= bit;
        size_of::<Cell>() * (self.cells.capacity() - capacity)
    }
}

/// Splits a local position into its block and its bit in that block.
fn block_address(local: LocalCellPosition) -> (BlockKey, u64) {
    let block_row = u64::from(local.row / BLOCK_ROWS);
    (
        u64::from(local.column) << 32 | block_row,
        1 << (local.row % BLOCK_ROWS),
    )
}

/// A decoded sparse chunk containing populated cells only.
#[derive(Debug, Default)]
pub struct DecodedChunk {
    blocks: BTreeMap<BlockKey, Block>,
    /// Number of populated cells.
    len: usize,
    /// Sum of cell and text capacities, maintained on every mutation so
    /// memory estimates never rescan the chunk.
    cell_bytes: usize,
}

impl Clone for DecodedChunk {
    /// Cloned vectors and strings have no spare capacity, so the bytes are
    /// counted again.
    fn clone(&self) -> Self {
        Self::from_blocks(self.blocks.clone())
    }
}

impl PartialEq for DecodedChunk {
    fn eq(&self, other: &Self) -> bool {
        self.blocks == other.blocks
    }
}

impl DecodedChunk {
    /// Builds a chunk around finished blocks and counts its cells and bytes.
    fn from_blocks(blocks: BTreeMap<BlockKey, Block>) -> Self {
        let mut chunk = Self {
            blocks,
            ..Self::default()
        };
        for block in chunk.blocks.values() {
            chunk.len += block.cells.len();
            chunk.cell_bytes += size_of::<Cell>() * block.cells.capacity()
                + block.cells.iter().map(text_capacity).sum::<usize>();
        }
        chunk
    }

    /// Returns a populated local cell, or `None` for the default empty cell.
    #[must_use]
    pub fn cell(&self, local: LocalCellPosition) -> Option<&Cell> {
        let (key, bit) = block_address(local);
        let block = self.blocks.get(&key)?;
        (block.present & bit != 0).then(|| &block.cells[block.index_of(bit)])
    }

    /// Inserts or replaces one populated cell.
    pub fn set_cell(&mut self, local: LocalCellPosition, cell: Cell) -> Option<Cell> {
        let (key, bit) = block_address(local);
        let block = self.blocks.entry(key).or_default();
        self.cell_bytes += text_capacity(&cell);
        if block.present & bit != 0 {
            let index = block.index_of(bit);
            let previous = replace(&mut block.cells[index], cell);
            self.cell_bytes -= text_capacity(&previous);
            return Some(previous);
        }
        self.cell_bytes += block.insert(bit, cell);
        self.len += 1;
        None
    }

    /// Removes one populated cell.
    pub fn clear_cell(&mut self, local: LocalCellPosition) -> Option<Cell> {
        let (key, bit) = block_address(local);
        let Entry::Occupied(mut entry) = self.blocks.entry(key) else {
            return None;
        };
        let block = entry.get_mut();
        if block.present & bit == 0 {
            return None;
        }
        let previous = block.cells.remove(block.index_of(bit));
        block.present ^= bit;
        self.len -= 1;
        self.cell_bytes -= text_capacity(&previous);
        if block.present == 0 {
            self.cell_bytes -= size_of::<Cell>() * block.cells.capacity();
            let _ = entry.remove();
        }
        Some(previous)
    }

    /// Returns whether the chunk has no populated records.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the number of populated cell records.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Iterates populated records in column order, then row order.
    ///
    /// Persistence and per-column totals rely on this order.
    pub fn iter(&self) -> impl Iterator<Item = (LocalCellPosition, &Cell)> {
        self.blocks.iter().flat_map(|(key, block)| {
            let (column, block_row) = ((key >> 32) as u32, *key as u32);
            let mut rest = block.present;
            block.cells.iter().map(move |cell| {
                let row = block_row * BLOCK_ROWS + rest.trailing_zeros();
                rest &= rest - 1;
                (LocalCellPosition::new(row, column), cell)
            })
        })
    }

    /// Validates all stored local positions against `shape`.
    pub fn validate_for_shape(&self, shape: ChunkShape) -> Result<(), SheetError> {
        for (local, _) in self.iter() {
            if !shape.contains_local(local) {
                return Err(SheetError::LocalPositionOutOfBounds { local, shape });
            }
        }
        Ok(())
    }

    /// Computes the exact summary of populated cells, or `None` when empty.
    #[must_use]
    pub fn summary(&self) -> Option<ChunkSummary> {
        let mut locals = self.iter().map(|(local, _)| local);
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
    /// the chunk value, the block map at its lowest possible occupancy, and
    /// the capacity of every cell vector and text string.
    ///
    /// The estimate is maintained incrementally and costs O(1).
    #[must_use]
    pub fn estimated_decoded_bytes(&self) -> usize {
        size_of::<Self>() + map_bytes(self.blocks.len()) + self.cell_bytes
    }
}

/// Builds a chunk from cells already in [`DecodedChunk::iter`] order, without
/// searching for the place of each one.
#[derive(Debug, Default)]
pub struct ChunkBuilder {
    blocks: Vec<(BlockKey, Block)>,
}

impl ChunkBuilder {
    /// Adds the next cell.
    ///
    /// # Panics
    ///
    /// Panics unless `local` comes after every cell added before.
    pub fn push(&mut self, local: LocalCellPosition, cell: Cell) {
        let (key, bit) = block_address(local);
        if self.blocks.last().is_none_or(|(last, _)| *last < key) {
            self.blocks.push((key, Block::default()));
        }
        let (last, block) = self.blocks.last_mut().expect("a block was just added");
        assert!(
            *last == key && block.present < bit,
            "{local:?} is out of order"
        );
        let _ = block.insert(bit, cell);
    }

    /// Returns the chunk holding every added cell.
    #[must_use]
    pub fn finish(self) -> DecodedChunk {
        DecodedChunk::from_blocks(self.blocks.into_iter().collect())
    }
}

/// The most a standard B-tree map of `blocks` blocks can occupy: its nodes
/// have room for 11 entries and all but the root hold at least 5.
const fn map_bytes(blocks: usize) -> usize {
    /// Bytes of a map node that are not entries.
    const NODE_HEADER: usize = 16;
    blocks.div_ceil(5) * (NODE_HEADER + 11 * size_of::<(BlockKey, Block)>())
}

/// Heap bytes of a cell's text; other values have none.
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
    /// First row with a cell, counted from the start of the chunk.
    pub first_row: u32,
    /// Last row with a cell.
    pub last_row: u32,
    /// First column with a cell.
    pub first_column: u32,
    /// Last column with a cell.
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        CellRegion, ChunkBuilder, ChunkKey, ChunkShape, ChunkSummary, DecodedChunk,
        LocalCellPosition, map_bytes,
    };
    use crate::{Cell, CellId, CellValue, ErrorKind, SheetError};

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
        let mut total = size_of::<DecodedChunk>() + map_bytes(chunk.blocks.len());
        for block in chunk.blocks.values() {
            assert!(!block.cells.is_empty(), "empty blocks are removed");
            total += size_of::<Cell>() * block.cells.capacity();
            for cell in &block.cells {
                if let CellValue::Text(text) = &cell.value {
                    total += text.capacity();
                }
            }
        }
        total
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

    /// Compares the chunk with a sorted map over random edits, at the block
    /// boundaries and at the ends of the coordinate range.
    #[test]
    fn random_edits_match_a_naive_model() {
        const COLUMNS: [u32; 3] = [0, 63, u32::MAX];
        const FAR_ROWS: [u32; 6] = [191, 192, 4094, 4095, u32::MAX - 1, u32::MAX];
        let rows = (0..130).chain(FAR_ROWS).collect::<Vec<_>>();
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        // The low bits of successive xorshift states are not independent.
        let mut next = move |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as usize % bound
        };
        let shape = ChunkShape::default();
        let mut chunk = DecodedChunk::default();
        // Keyed by column, then row: the documented iteration order.
        let mut model = BTreeMap::<(u32, u32), Cell>::new();
        for step in 0..6_000 {
            let (row, column) = (rows[next(rows.len())], COLUMNS[next(COLUMNS.len())]);
            let local = LocalCellPosition::new(row, column);
            // Phases of almost only sets, then almost only clears, take
            // blocks from empty to full and back.
            let clear = (next(30) == 0) == (step / 1_500 % 2 == 0);
            let before = chunk.clone();
            let (previous, expected) = if clear {
                (chunk.clear_cell(local), model.remove(&(column, row)))
            } else {
                let cell = Cell::new(match next(4) {
                    0 => {
                        let mut roomy = String::with_capacity(next(40));
                        roomy.push_str(["a", "longer text"][next(2)]);
                        CellValue::Text(roomy)
                    }
                    1 => CellValue::Bool(next(2) == 0),
                    2 => CellValue::Error(ErrorKind::ALL[next(10)]),
                    _ => CellValue::Number(f64::from(step)),
                });
                (
                    chunk.set_cell(local, cell.clone()),
                    model.insert((column, row), cell),
                )
            };
            assert_eq!(previous, expected, "step {step}: previous cell");
            assert_eq!(
                chunk == before,
                previous.as_ref() == model.get(&(column, row)),
                "step {step}: equal only when nothing changed"
            );
            assert_eq!(chunk.len(), model.len(), "step {step}: length");
            assert_eq!(chunk.is_empty(), model.is_empty(), "step {step}");
            assert_eq!(
                chunk.estimated_decoded_bytes(),
                full_scan_estimate(&chunk),
                "step {step}: bytes"
            );
            if step % 5 != 0 {
                continue;
            }

            assert!(
                chunk
                    .iter()
                    .map(|(local, cell)| ((local.column, local.row), cell))
                    .eq(model.iter().map(|(key, cell)| (*key, cell))),
                "step {step}: iteration order and content"
            );
            for column in COLUMNS {
                for row in &rows {
                    assert_eq!(
                        chunk.cell(LocalCellPosition::new(*row, column)),
                        model.get(&(column, *row)),
                        "step {step}: row {row} of column {column}"
                    );
                }
            }
            let mut positions = model
                .keys()
                .map(|(column, row)| LocalCellPosition::new(*row, *column))
                .collect::<Vec<_>>();
            assert_eq!(
                chunk.validate_for_shape(shape).is_ok(),
                positions.iter().all(|local| shape.contains_local(*local)),
                "step {step}: validation"
            );
            let summary = positions.split_first().map(|(first, rest)| {
                let mut summary = ChunkSummary::single(*first);
                rest.iter().for_each(|local| summary.include(*local));
                summary
            });
            assert_eq!(chunk.summary(), summary, "step {step}: summary");

            positions.sort_unstable();
            let mut row_major = DecodedChunk::default();
            for local in positions {
                let cell = model[&(local.column, local.row)].clone();
                let _ = row_major.set_cell(local, cell);
            }
            assert_eq!(chunk, row_major, "step {step}: insertion order matters");

            let copy = chunk.clone();
            assert_eq!(copy, chunk, "step {step}: clone");
            assert_eq!(
                copy.estimated_decoded_bytes(),
                full_scan_estimate(&copy),
                "step {step}: bytes of a clone"
            );
            let mut builder = ChunkBuilder::default();
            for (local, cell) in chunk.iter() {
                builder.push(local, cell.clone());
            }
            let built = builder.finish();
            assert_eq!(built, chunk, "step {step}: built in order");
            assert_eq!(built.len(), chunk.len(), "step {step}: built length");
            assert_eq!(
                built.estimated_decoded_bytes(),
                full_scan_estimate(&built),
                "step {step}: bytes of a built chunk"
            );
            match next(20) {
                0 => chunk = copy,
                1 => chunk = built,
                _ => {}
            }
        }
    }

    #[test]
    fn builders_refuse_cells_out_of_order() {
        let first = LocalCellPosition::new(70, 1);
        for (row, column) in [(70, 1), (69, 1), (5, 1), (4095, 0)] {
            let pushed = std::panic::catch_unwind(|| {
                let mut builder = ChunkBuilder::default();
                builder.push(first, Cell::new(CellValue::Number(1.0)));
                builder.push(
                    LocalCellPosition::new(row, column),
                    Cell::new(CellValue::Number(2.0)),
                );
            });
            assert!(pushed.is_err(), "row {row} of column {column}");
        }
    }

    /// The cache budget has to hold the nine chunks around a dense view.
    #[test]
    fn decoded_chunks_cost_little_more_than_their_cells() {
        let bytes_per_cell = |row_step: usize| {
            let mut chunk = DecodedChunk::default();
            for row in (0..4096).step_by(row_step) {
                for column in 0..64 {
                    let _ = chunk.set_cell(
                        LocalCellPosition::new(row, column),
                        Cell::new(CellValue::Number(1.0)),
                    );
                }
            }
            chunk.estimated_decoded_bytes() / chunk.len()
        };
        let dense = bytes_per_cell(1);
        assert!(dense <= 32, "dense: {dense} bytes per cell");
        // The worst case: every block holds a single cell.
        let scattered = bytes_per_cell(64);
        assert!(scattered <= 128, "scattered: {scattered} bytes per cell");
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
}
