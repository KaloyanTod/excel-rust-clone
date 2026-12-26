//! [`VirtualSheet`]: one struct, its methods grouped by concern in the
//! child modules.

mod aggregate;
mod cache;
mod edit;
mod jump;
mod loading;
mod open;
mod structure;
mod view;
mod writeback;

#[cfg(test)]
mod tests;

pub use jump::{Jump, JumpStep};

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use lru::LruCache;
use spreadsheet_core::{
    AxisMap, Cell, CellId, CellPosition, CellRegion, CellValue, ChunkKey, ChunkShape, ChunkSummary,
    ChunkTotals, ChunkWriteSnapshot, ColumnTotals, DecodedChunk, DimensionAxis, FlushId, IdRange,
    LoadedChunk, LocalCellPosition, NeumaierSum, RangeTotals, RequestId, SHEET_COLUMNS, SHEET_ROWS,
    SheetDimensions, SheetError, SheetView, WorkbookMetadataSnapshot,
};

use crate::{
    CacheConfig, CellAvailability, CellChange, ChunkCacheStats, ChunkDirectory, LoadPlan,
    MutationOutcome, PrepareRegionStats, RangeAggregate, ReclaimStep, StructureEdit, WritebackPlan,
};

/// Most chunks in one read request.
const MAX_READ_BATCH_KEYS: usize = 256;
/// Most chunks in one write transaction.
const MAX_WRITE_BATCH_CHUNKS: usize = 64;
/// Read requests that may wait at the same time. Without a limit, quick
/// scrolling would queue reads for places that are long out of view.
const MAX_IN_FLIGHT_READ_BATCHES: usize = 4;

/// Rows or columns that were deleted but whose cells are still stored. While
/// `pinned`, undo can bring them back; afterwards the reclaimer clears them.
#[derive(Debug, Clone)]
struct Detached {
    axis: DimensionAxis,
    range: IdRange,
    pinned: bool,
    /// Last chunk the reclaimer finished, in key order.
    cursor: Option<ChunkKey>,
}

/// Whether the sheet can be used: `Opening` knows nothing yet, `Closing` is
/// frozen while the last changes are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenState {
    Opening,
    Open,
    Closing,
}

/// One chunk in memory. Every change raises `generation`; the entry is unsaved
/// until storage has confirmed that same generation, so an answer about an
/// older write cannot mark newer changes as saved.
#[derive(Debug, Clone)]
struct CacheEntry {
    data: Arc<DecodedChunk>,
    estimated_bytes: usize,
    generation: u64,
    persisted_generation: u64,
    write_in_flight: Option<u64>,
}

impl CacheEntry {
    /// Wraps a chunk that matches what is on disk.
    fn clean(data: DecodedChunk) -> Self {
        Self::clean_arc(Arc::new(data))
    }

    /// Like [`Self::clean`], for a chunk that is already shared.
    fn clean_arc(data: Arc<DecodedChunk>) -> Self {
        let estimated_bytes = data.estimated_decoded_bytes();
        Self {
            data,
            estimated_bytes,
            generation: 0,
            persisted_generation: 0,
            write_in_flight: None,
        }
    }

    /// Whether the chunk has changes that are not confirmed as saved.
    fn is_dirty(&self) -> bool {
        self.generation != self.persisted_generation
    }
}

/// What a write request contained, to be confirmed or repeated.
#[derive(Debug)]
struct PendingWrite {
    chunks: Vec<(ChunkKey, u64)>,
    metadata_generation: Option<u64>,
    restore_point: Option<CellPosition>,
}

/// What was unsaved when closing began. If the final flush fails, these chunks
/// are unsaved again, although each write had been confirmed.
#[derive(Debug)]
struct CloseCheckpoint {
    chunks: Vec<ChunkWriteSnapshot>,
    metadata_generation: Option<u64>,
}

/// Sparse, pageable sheet state owned exclusively by the engine thread.
#[derive(Debug)]
pub struct VirtualSheet {
    chunk_shape: ChunkShape,
    directory: ChunkDirectory,
    cache: LruCache<ChunkKey, CacheEntry>,
    cache_config: CacheConfig,
    resident_bytes: usize,
    pinned_keys: HashSet<ChunkKey>,
    interaction_pins: HashMap<ChunkKey, usize>,
    in_flight_reads: HashMap<ChunkKey, RequestId>,
    in_flight_read_batches: HashSet<RequestId>,
    deferred_reads: HashSet<ChunkKey>,
    unreadable: HashSet<ChunkKey>,
    dirty_keys: HashSet<ChunkKey>,
    pending_writes: HashMap<RequestId, PendingWrite>,
    restore_point: CellPosition,
    persisted_restore_point: CellPosition,
    rows: AxisMap,
    columns: AxisMap,
    detached: Vec<Detached>,
    reclaim_pin: Option<ChunkKey>,
    dimensions: SheetDimensions,
    populated_cell_count: u64,
    metadata_generation: u64,
    persisted_metadata_generation: u64,
    metadata_write_in_flight: Option<u64>,
    close_checkpoint: Option<CloseCheckpoint>,
    open_state: OpenState,
    next_request_id: RequestId,
    next_flush_id: FlushId,
    revision: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl VirtualSheet {
    /// Rows and columns per chunk in this workbook.
    #[must_use]
    pub const fn chunk_shape(&self) -> ChunkShape {
        self.chunk_shape
    }

    /// Returns the visible ↔ ID map of one axis.
    #[must_use]
    pub const fn axis_map(&self, axis: DimensionAxis) -> &AxisMap {
        match axis {
            DimensionAxis::Row => &self.rows,
            DimensionAxis::Column => &self.columns,
        }
    }

    /// Returns the chunk storing the cell shown at `position`.
    #[must_use]
    pub fn chunk_key_of(&self, position: CellPosition) -> Option<ChunkKey> {
        self.locate(position).map(|(key, _)| key)
    }

    /// The chunk and the place in it that store the cell shown at `position`.
    fn locate(&self, position: CellPosition) -> Option<(ChunkKey, LocalCellPosition)> {
        let row = self.rows.id_of(position.row)?;
        let column = self.columns.id_of(position.column)?;
        Some(self.chunk_shape.address(CellId::new(row, column)))
    }

    /// Which chunks are stored, with their bounds and totals.
    #[must_use]
    pub const fn directory(&self) -> &ChunkDirectory {
        &self.directory
    }

    /// Row heights and column widths, by ID.
    #[must_use]
    pub const fn dimensions(&self) -> &SheetDimensions {
        &self.dimensions
    }

    /// Number of filled cells in the whole workbook.
    #[must_use]
    pub const fn populated_cell_count(&self) -> u64 {
        self.populated_cell_count
    }

    /// Returns whether metadata and the directory have been installed.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open_state == OpenState::Open
    }

    /// Counts every document mutation (cells and dimensions). View state such
    /// as the restore point does not change it. Owners compare revisions to
    /// decide when to debounce writeback.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Returns the selection restore point loaded from or saved to storage.
    #[must_use]
    pub const fn restore_point(&self) -> CellPosition {
        self.restore_point
    }

    /// Records where the selection should reopen. This never schedules a write
    /// by itself; the value is included in the next metadata write and is
    /// persisted on close.
    pub fn set_restore_point(&mut self, position: CellPosition) {
        self.restore_point = CellPosition::new(
            position.row.min(SHEET_ROWS - 1),
            position.column.min(SHEET_COLUMNS - 1),
        );
    }

    /// Returns only resident or confirmed-empty data; it never submits I/O.
    #[must_use]
    pub fn availability(&self, position: CellPosition) -> CellAvailability<'_> {
        if self.open_state == OpenState::Opening {
            return CellAvailability::WorkbookOpening;
        }
        let Some((key, local)) = self.locate(position) else {
            return CellAvailability::Ready(None);
        };
        if let Some(entry) = self.cache.peek(&key) {
            CellAvailability::Ready(entry.data.cell(local))
        } else if self.unreadable.contains(&key) {
            CellAvailability::Unreadable(key)
        } else if self.directory.contains(&key) {
            CellAvailability::Loading(key)
        } else {
            CellAvailability::Ready(None)
        }
    }

    /// Chunk-key rectangles covering a visible region, one per pair of
    /// row and column ID segments (a single rectangle on unedited axes).
    fn region_chunk_bounds(&self, region: CellRegion) -> Vec<ChunkBounds> {
        if !region.is_valid() || region.is_empty() {
            return Vec::new();
        }
        let rows_per_chunk = u64::from(self.chunk_shape.rows);
        let columns_per_chunk = u64::from(self.chunk_shape.columns);
        let column_spans = self
            .columns
            .segments(region.start_column, region.end_column)
            .into_iter()
            .map(|segment| {
                (
                    segment.first_id / columns_per_chunk,
                    (segment.first_id + (segment.len - 1)) / columns_per_chunk,
                )
            })
            .collect::<Vec<_>>();
        let mut bounds = Vec::new();
        for segment in self.rows.segments(region.start_row, region.end_row) {
            let start_row = segment.first_id / rows_per_chunk;
            let end_row = (segment.first_id + (segment.len - 1)) / rows_per_chunk;
            for &(start_column, end_column) in &column_spans {
                bounds.push(ChunkBounds {
                    start_row,
                    end_row,
                    start_column,
                    end_column,
                });
            }
        }
        bounds
    }

    /// Refuses changes before the workbook is open and while it closes.
    fn ensure_open(&self) -> Result<(), SheetError> {
        match self.open_state {
            OpenState::Open => Ok(()),
            OpenState::Opening => Err(SheetError::WorkbookNotOpen),
            OpenState::Closing => Err(SheetError::WorkbookClosing),
        }
    }

    /// Refuses changes to a closed workbook or to a cell off the sheet.
    fn ensure_mutable(&self, position: CellPosition) -> Result<(), SheetError> {
        self.ensure_open()?;
        if position.is_valid() {
            Ok(())
        } else {
            Err(SheetError::CoordinateOverflow)
        }
    }

    /// Refuses to change a stored chunk that is not loaded: writing it back would
    /// lose the cells nobody has seen.
    fn ensure_resident_for_mutation(&self, key: ChunkKey) -> Result<(), SheetError> {
        if self.cache.contains(&key) {
            Ok(())
        } else if self.unreadable.contains(&key) {
            Err(SheetError::ChunkUnreadable(key))
        } else if self.directory.contains(&key) {
            Err(SheetError::ChunkNotReady(key))
        } else {
            Ok(())
        }
    }

    /// Counts one change of the document.
    fn document_changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// Has the metadata written with the next save.
    fn mark_metadata_dirty(&mut self) -> Result<(), SheetError> {
        self.metadata_generation = self
            .metadata_generation
            .checked_add(1)
            .ok_or(SheetError::CoordinateOverflow)?;
        Ok(())
    }

    /// A number that connects a request with its answer.
    fn allocate_request_id(&mut self) -> RequestId {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1).max(1);
        id
    }
}

impl Default for VirtualSheet {
    fn default() -> Self {
        Self::new(CacheConfig::default())
    }
}

impl SheetView for VirtualSheet {
    fn cell(&self, position: CellPosition) -> Option<&Cell> {
        let (key, local) = self.locate(position)?;
        self.cache.peek(&key)?.data.cell(local)
    }

    fn row_height(&self, row: u64) -> f32 {
        self.rows.id_of(row).map_or_else(
            || self.dimensions.rows().default_size(),
            |id| self.dimensions.row_height(id),
        )
    }

    fn column_width(&self, column: u64) -> f32 {
        self.columns.id_of(column).map_or_else(
            || self.dimensions.columns().default_size(),
            |id| self.dimensions.column_width(id),
        )
    }
}

/// A rectangle of chunk keys; all four sides are included.
#[derive(Debug, Clone, Copy)]
struct ChunkBounds {
    start_row: u64,
    end_row: u64,
    start_column: u64,
    end_column: u64,
}

impl ChunkBounds {
    /// Whether the rectangle contains this chunk.
    const fn contains(self, key: ChunkKey) -> bool {
        key.row_block >= self.start_row
            && key.row_block <= self.end_row
            && key.column_block >= self.start_column
            && key.column_block <= self.end_column
    }
}

/// Lists the keys of a rectangle row by row, up to `limit`.
fn collect_keys(bounds: ChunkBounds, limit: usize) -> Vec<ChunkKey> {
    let mut keys = Vec::new();
    let mut row = bounds.start_row;
    loop {
        let mut column = bounds.start_column;
        loop {
            if keys.len() == limit {
                return keys;
            }
            keys.push(ChunkKey::new(row, column));
            if column == bounds.end_column {
                break;
            }
            column = column.saturating_add(1);
        }
        if row == bounds.end_row {
            break;
        }
        row = row.saturating_add(1);
    }
    keys
}
