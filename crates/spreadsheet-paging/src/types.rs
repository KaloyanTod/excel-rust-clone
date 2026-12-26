//! Values the paged sheet takes and returns.

use spreadsheet_core::{
    AxisMap, Cell, CellPosition, ChunkKey, ChunkWriteSnapshot, DimensionAxis, IdRange, RangeTotals,
    RequestId, WorkbookMetadataSnapshot,
};

/// Default cache budget: 128 MiB, about 20 dense chunks of numbers.
const DEFAULT_MAX_ESTIMATED_DECODED_BYTES: usize = 128 * 1024 * 1024;

/// Byte and prefetch policy for decoded chunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheConfig {
    /// Approximate decoded bytes allowed after maintenance can make progress.
    pub max_estimated_decoded_bytes: usize,
    /// Chunk-coordinate margin requested around the visible region.
    pub prefetch_chunk_margin: u32,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_estimated_decoded_bytes: DEFAULT_MAX_ESTIMATED_DECODED_BYTES,
            prefetch_chunk_margin: 1,
        }
    }
}

/// Observable decoded-cache and asynchronous request counters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChunkCacheStats {
    /// Planned chunks that were in memory.
    pub hits: u64,
    /// Planned chunks that had to be read.
    pub misses: u64,
    /// Chunks dropped to stay within the budget.
    pub evictions: u64,
    /// Chunks in memory.
    pub resident_chunks: usize,
    /// Estimated memory of those chunks.
    pub resident_bytes: usize,
    /// Chunks with unsaved changes.
    pub dirty_chunks: usize,
    /// Chunks being read.
    pub in_flight_reads: usize,
    /// Write requests without an answer yet.
    pub in_flight_writes: usize,
    /// Chunks whose stored data could not be read.
    pub unreadable_chunks: usize,
}

/// Cache-only availability for correctness-sensitive editing code.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CellAvailability<'a> {
    /// The chunk is known and ready; `None` is a confirmed empty cell.
    Ready(Option<&'a Cell>),
    /// Existing persisted data must be loaded before editing.
    Loading(ChunkKey),
    /// Persisted data exists but could not be decoded. It stays read-only
    /// until the workbook is reopened, so it is never overwritten as empty.
    Unreadable(ChunkKey),
    /// Workbook metadata and the sparse directory have not arrived yet.
    WorkbookOpening,
}

/// Result of one populated-cell mutation.
#[derive(Debug, Clone, PartialEq)]
pub struct MutationOutcome {
    /// What the cell held before.
    pub previous: Option<Cell>,
    /// Filled cells in the workbook after the change.
    pub populated_cell_count: u64,
    /// The chunk that was changed.
    pub chunk_key: ChunkKey,
    /// The chunk's count of changes; 0 if nothing had to change.
    pub generation: u64,
}

/// One cell assignment inside an atomic batch. `cell: None` clears the cell.
#[derive(Debug, Clone, PartialEq)]
pub struct CellChange {
    /// Which cell.
    pub position: CellPosition,
    /// The new content.
    pub cell: Option<Cell>,
}

impl CellChange {
    /// Assigns a populated cell.
    #[must_use]
    pub const fn set(position: CellPosition, cell: Cell) -> Self {
        Self {
            position,
            cell: Some(cell),
        }
    }

    /// Clears a cell.
    #[must_use]
    pub const fn clear(position: CellPosition) -> Self {
        Self {
            position,
            cell: None,
        }
    }
}

/// An insert or delete applied to one axis, with what undo and redo need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructureEdit {
    /// Rows or columns.
    pub axis: DimensionAxis,
    /// The map before the edit; apply it to undo.
    pub before: AxisMap,
    /// The map after the edit; apply it together with `detached` to redo.
    pub after: AxisMap,
    /// IDs the edit removed from the axis. Their cells stay stored, pinned,
    /// until [`crate::VirtualSheet::release_detached`] lets the reclaimer clear them.
    pub detached: Vec<IdRange>,
}

/// Result of one [`crate::VirtualSheet::reclaim_step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReclaimStep {
    /// No released detached rows or columns hold stored cells.
    Idle,
    /// One chunk was cleaned or skipped; call again.
    Progress,
    /// The next chunk to clean is pinned and must load first.
    Waiting(ChunkKey),
}

/// A deduplicated non-blocking chunk read request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadPlan {
    /// Number the answer will carry.
    pub request_id: RequestId,
    /// The view the request was made for.
    pub view_epoch: u64,
    /// Chunks to read, the most urgent first.
    pub keys: Vec<ChunkKey>,
}

/// A coalesced write request and its matching metadata generation.
#[derive(Debug, Clone)]
pub struct WritebackPlan {
    /// Number the answer will carry.
    pub request_id: RequestId,
    /// Chunks to write or delete.
    pub chunks: Vec<ChunkWriteSnapshot>,
    /// Metadata, if it changed.
    pub metadata: Option<WorkbookMetadataSnapshot>,
}

/// Region planner diagnostics for tracing and tests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PrepareRegionStats {
    /// Chunks that are visible or pinned.
    pub required_chunks: usize,
    /// Of those, the ones in memory.
    pub resident_chunks: usize,
    /// Of those, the ones with nothing stored.
    pub confirmed_empty_chunks: usize,
    /// Of those, the ones that cannot be read.
    pub unreadable_chunks: usize,
    /// Chunks this plan asks for, including prefetched ones.
    pub requested_chunks: usize,
    /// Whether every required chunk is in memory or known to be empty.
    pub ready: bool,
}

/// Result of [`crate::VirtualSheet::aggregate`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RangeAggregate {
    /// Totals of everything that could be counted without loading.
    pub totals: RangeTotals,
    /// Chunks that must be resident before the totals are complete. Empty
    /// when `totals` covers the whole rectangle.
    pub missing: Vec<ChunkKey>,
    /// Resident chunks whose cells were scanned. A caller waiting for
    /// `missing` to load should pin these too, or loading may evict them.
    pub scanned: Vec<ChunkKey>,
}

impl RangeAggregate {
    /// Returns whether `totals` covers the whole rectangle.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.missing.is_empty()
    }

    /// Chunks that must stay resident for the next attempt to complete.
    pub fn needed(&self) -> impl Iterator<Item = ChunkKey> + '_ {
        self.missing.iter().chain(&self.scanned).copied()
    }
}
