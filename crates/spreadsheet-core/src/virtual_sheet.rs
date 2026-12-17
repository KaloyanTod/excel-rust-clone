//! UI-owned virtual sheet, decoded chunk cache, and non-blocking I/O plans.
//!
//! Only the application thread mutates this state. Missing directory entries
//! are confirmed-empty chunks and never cause reads. Missing resident entries
//! whose keys are allocated are loading—not empty—and cannot be mutated.
//!
//! # Invariants
//!
//! - Missing cells and chunks are completely default and consume no padding.
//! - Chunks appear on the first populated cell and persisted empty generations
//!   delete them after acknowledgement.
//! - `SheetView::cell` is cache-only; storage and codec work never occurs while
//!   rendering.
//! - The UI thread is the sole owner and mutator of cache and sheet state.
//! - Frame-visible and interaction-required chunks are protected from eviction.
//! - Dirty chunks remain resident until their exact generation is acknowledged;
//!   stale acknowledgements cannot clean newer data.
//! - Allocated non-resident chunks must load before mutation, so unknown data is
//!   never interpreted as empty. Chunks that fail to decode are quarantined as
//!   unreadable: they are never re-requested, never edited, and never written.
//! - A failed read batch is deferred until the owner explicitly retries it, so
//!   a persistent storage failure cannot become a hot request loop.
//! - Selection is view state. Only a lazily persisted restore point is kept
//!   here, and moving it never schedules a write by itself.
//! - Public methods take visible positions; chunks, cells and custom sizes are
//!   keyed by permanent row and column IDs. Inserting or deleting rows or
//!   columns rewrites only the [`AxisMap`]s, never stored chunks.
//! - Coordinate math is checked or saturating and never wraps.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use lru::LruCache;

use crate::{
    AxisLayout, AxisMap, Cell, CellId, CellPosition, CellRegion, ChunkDirectory, ChunkKey,
    ChunkShape, ChunkSummary, ChunkTotals, DecodedChunk, DimensionAxis, IdRange, LocalCellPosition,
    RangeAggregate, SHEET_COLUMNS, SHEET_ROWS, SheetDimensions, SheetError, SheetView,
    aggregate::RangeAccumulator,
};

/// Correlates a model plan with one storage completion.
pub type RequestId = u64;

/// Correlates an explicit asynchronous durability barrier.
pub type FlushId = u64;

const DEFAULT_MAX_ESTIMATED_DECODED_BYTES: usize = 128 * 1024 * 1024;
const MAX_READ_BATCH_KEYS: usize = 256;
const MAX_WRITE_BATCH_CHUNKS: usize = 64;
const MAX_IN_FLIGHT_READ_BATCHES: usize = 4;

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
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub resident_chunks: usize,
    pub resident_bytes: usize,
    pub dirty_chunks: usize,
    pub in_flight_reads: usize,
    pub in_flight_writes: usize,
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
    pub previous: Option<Cell>,
    pub populated_cell_count: u64,
    pub chunk_key: ChunkKey,
    pub generation: u64,
}

/// One cell assignment inside an atomic batch. `cell: None` clears the cell.
#[derive(Debug, Clone, PartialEq)]
pub struct CellChange {
    pub position: CellPosition,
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

/// Immutable metadata handed to persistence rather than serializing live state.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkbookMetadataSnapshot {
    /// UI-side dirty generation; codecs intentionally do not serialize it.
    pub generation: u64,
    pub chunk_shape: ChunkShape,
    /// Selection restore point. It is view state: it is written only as part
    /// of document metadata writes and on close.
    pub active_cell: CellPosition,
    pub populated_cell_count: u64,
    pub default_row_height: f32,
    pub default_column_width: f32,
    /// Custom row heights keyed by row ID.
    pub row_height_overrides: Vec<(u64, f32)>,
    /// Custom column widths keyed by column ID.
    pub column_width_overrides: Vec<(u64, f32)>,
    /// Visible row ↔ row ID map.
    pub row_layout: AxisLayout,
    /// Visible column ↔ column ID map.
    pub column_layout: AxisLayout,
    /// Deleted row IDs whose stored cells await reclamation.
    pub detached_rows: Vec<IdRange>,
    /// Deleted column IDs whose stored cells await reclamation.
    pub detached_columns: Vec<IdRange>,
}

/// An insert or delete applied to one axis, with what undo and redo need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructureEdit {
    pub axis: DimensionAxis,
    /// The map before the edit; apply it to undo.
    pub before: AxisMap,
    /// The map after the edit; apply it together with `detached` to redo.
    pub after: AxisMap,
    /// IDs the edit removed from the axis. Their cells stay stored, pinned,
    /// until [`VirtualSheet::release_detached`] lets the reclaimer clear them.
    pub detached: Vec<IdRange>,
}

/// Result of one [`VirtualSheet::reclaim_step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReclaimStep {
    /// No released detached rows or columns hold stored cells.
    Idle,
    /// One chunk was cleaned or skipped; call again.
    Progress,
    /// The next chunk to clean is pinned and must load first.
    Waiting(ChunkKey),
}

#[derive(Debug, Clone)]
struct Detached {
    axis: DimensionAxis,
    range: IdRange,
    pinned: bool,
    /// Last chunk the reclaimer finished, in key order.
    cursor: Option<ChunkKey>,
}

/// One immutable chunk generation handed to a storage worker.
#[derive(Debug, Clone)]
pub struct ChunkWriteSnapshot {
    pub key: ChunkKey,
    pub generation: u64,
    pub data: Arc<DecodedChunk>,
}

/// A deduplicated non-blocking chunk read request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadPlan {
    pub request_id: RequestId,
    pub view_epoch: u64,
    pub keys: Vec<ChunkKey>,
}

/// One loaded key; `None` confirms it disappeared from persistence.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedChunk {
    pub key: ChunkKey,
    pub data: Option<Arc<DecodedChunk>>,
}

/// A coalesced write request and its matching metadata generation.
#[derive(Debug, Clone)]
pub struct WritebackPlan {
    pub request_id: RequestId,
    pub chunks: Vec<ChunkWriteSnapshot>,
    pub metadata: Option<WorkbookMetadataSnapshot>,
}

/// Region planner diagnostics for tracing and tests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PrepareRegionStats {
    pub required_chunks: usize,
    pub resident_chunks: usize,
    pub confirmed_empty_chunks: usize,
    pub unreadable_chunks: usize,
    pub requested_chunks: usize,
    pub ready: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenState {
    Opening,
    Open,
    Closing,
}

#[derive(Debug, Clone)]
struct CacheEntry {
    data: Arc<DecodedChunk>,
    estimated_bytes: usize,
    generation: u64,
    persisted_generation: u64,
    write_in_flight: Option<u64>,
}

impl CacheEntry {
    fn clean(data: DecodedChunk) -> Self {
        Self::clean_arc(Arc::new(data))
    }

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

    fn is_dirty(&self) -> bool {
        self.generation != self.persisted_generation
    }
}

#[derive(Debug)]
struct PendingWrite {
    chunks: Vec<(ChunkKey, u64)>,
    metadata_generation: Option<u64>,
    restore_point: Option<CellPosition>,
}

#[derive(Debug)]
struct CloseCheckpoint {
    chunks: Vec<ChunkWriteSnapshot>,
    metadata_generation: Option<u64>,
}

/// Sparse, pageable sheet state owned exclusively by the UI thread.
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
    /// Creates an already-open empty virtual sheet, useful for memory backends.
    #[must_use]
    pub fn new(cache_config: CacheConfig) -> Self {
        Self::with_open_state(cache_config, OpenState::Open)
    }

    /// Creates a sheet that rejects edits until [`Self::install_opened`].
    #[must_use]
    pub fn opening(cache_config: CacheConfig) -> Self {
        Self::with_open_state(cache_config, OpenState::Opening)
    }

    fn with_open_state(cache_config: CacheConfig, open_state: OpenState) -> Self {
        Self {
            chunk_shape: ChunkShape::default(),
            directory: ChunkDirectory::new(),
            cache: LruCache::unbounded(),
            cache_config,
            resident_bytes: 0,
            pinned_keys: HashSet::new(),
            interaction_pins: HashMap::new(),
            in_flight_reads: HashMap::new(),
            in_flight_read_batches: HashSet::new(),
            deferred_reads: HashSet::new(),
            unreadable: HashSet::new(),
            dirty_keys: HashSet::new(),
            pending_writes: HashMap::new(),
            restore_point: CellPosition::default(),
            persisted_restore_point: CellPosition::default(),
            rows: AxisMap::identity(SHEET_ROWS),
            columns: AxisMap::identity(SHEET_COLUMNS),
            detached: Vec::new(),
            reclaim_pin: None,
            dimensions: SheetDimensions::default(),
            populated_cell_count: 0,
            metadata_generation: 0,
            persisted_metadata_generation: 0,
            metadata_write_in_flight: None,
            close_checkpoint: None,
            open_state,
            next_request_id: 1,
            next_flush_id: 1,
            revision: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    /// Installs metadata and the key-only directory returned by storage open.
    ///
    /// Chunks start with conservative whole-chunk summaries; call
    /// [`Self::install_chunk_summaries`] with any stored summaries.
    pub fn install_opened(
        &mut self,
        metadata: Option<WorkbookMetadataSnapshot>,
        allocated_chunks: impl IntoIterator<Item = ChunkKey>,
    ) -> Result<(), SheetError> {
        let mut rows = AxisMap::identity(SHEET_ROWS);
        let mut columns = AxisMap::identity(SHEET_COLUMNS);
        let mut detached = Vec::new();
        let (shape, restore_point, populated_cell_count, dimensions) = match metadata {
            Some(snapshot) => {
                let shape =
                    ChunkShape::new(snapshot.chunk_shape.rows, snapshot.chunk_shape.columns)?;
                if !snapshot.active_cell.is_valid() {
                    return Err(SheetError::CoordinateOverflow);
                }
                let dimensions = SheetDimensions::from_parts(
                    snapshot.default_row_height,
                    snapshot.default_column_width,
                    snapshot.row_height_overrides,
                    snapshot.column_width_overrides,
                )?;
                rows = AxisMap::from_layout(SHEET_ROWS, snapshot.row_layout)?;
                columns = AxisMap::from_layout(SHEET_COLUMNS, snapshot.column_layout)?;
                for (axis, ranges) in [
                    (DimensionAxis::Row, snapshot.detached_rows),
                    (DimensionAxis::Column, snapshot.detached_columns),
                ] {
                    detached.extend(ranges.into_iter().filter(|range| range.len > 0).map(
                        |range| Detached {
                            axis,
                            range,
                            pinned: false,
                            cursor: None,
                        },
                    ));
                }
                (
                    shape,
                    snapshot.active_cell,
                    snapshot.populated_cell_count,
                    dimensions,
                )
            }
            None => (
                ChunkShape::default(),
                CellPosition::default(),
                0,
                SheetDimensions::default(),
            ),
        };
        self.chunk_shape = shape;
        self.restore_point = restore_point;
        self.persisted_restore_point = restore_point;
        self.populated_cell_count = populated_cell_count;
        self.dimensions = dimensions;
        self.rows = rows;
        self.columns = columns;
        self.detached = detached;
        self.reclaim_pin = None;
        self.directory = ChunkDirectory::from_keys(allocated_chunks, shape);
        self.cache.clear();
        self.resident_bytes = 0;
        self.pinned_keys.clear();
        self.interaction_pins.clear();
        self.in_flight_reads.clear();
        self.in_flight_read_batches.clear();
        self.deferred_reads.clear();
        self.unreadable.clear();
        self.dirty_keys.clear();
        self.pending_writes.clear();
        self.metadata_generation = 0;
        self.persisted_metadata_generation = 0;
        self.metadata_write_in_flight = None;
        self.close_checkpoint = None;
        self.open_state = OpenState::Open;
        Ok(())
    }

    /// Replaces conservative summaries with ones read from storage.
    /// Summaries for unknown chunks or outside the chunk shape are ignored.
    pub fn install_chunk_summaries(
        &mut self,
        summaries: impl IntoIterator<Item = (ChunkKey, ChunkSummary)>,
    ) {
        for (key, summary) in summaries {
            if self.directory.contains(&key) && summary.fits(self.chunk_shape) {
                self.directory.set_summary(key, summary);
            }
        }
    }

    /// Installs per-column totals read from storage, after the summaries.
    /// Totals for unknown chunks, or that disagree with the chunk's summary,
    /// are ignored: aggregates then load that chunk instead.
    pub fn install_chunk_totals(
        &mut self,
        totals: impl IntoIterator<Item = (ChunkKey, ChunkTotals)>,
    ) {
        for (key, totals) in totals {
            let consistent = self
                .directory
                .summary(&key)
                .is_some_and(|summary| totals.is_consistent_with(&summary));
            if consistent {
                self.directory.set_totals(&key, Some(Arc::new(totals)));
            }
        }
    }

    /// Counts, sums and finds the extremes of the visible `region`.
    ///
    /// Clean chunks whose populated rows lie entirely inside the region
    /// contribute their stored per-column totals without being loaded. Other
    /// chunks are scanned if resident and reported in
    /// [`RangeAggregate::missing`] otherwise, so the cost is bounded by the
    /// chunks at the region's edges, not by its size.
    #[must_use]
    pub fn aggregate(&self, region: CellRegion) -> RangeAggregate {
        let mut accumulator = RangeAccumulator::default();
        let mut missing = Vec::new();
        let mut scanned = Vec::new();
        if !region.is_valid() || region.is_empty() {
            return RangeAggregate::default();
        }
        let rows_per_chunk = u64::from(self.chunk_shape.rows);
        let columns_per_chunk = u64::from(self.chunk_shape.columns);
        let id_ranges = |map: &AxisMap, start: u64, end: u64| {
            let mut ranges = map
                .segments(start, end)
                .into_iter()
                .map(|segment| IdRange::new(segment.first_id, segment.len))
                .collect::<Vec<_>>();
            ranges.sort_unstable();
            ranges
        };
        let row_ids = id_ranges(&self.rows, region.start_row, region.end_row);
        let column_ids = id_ranges(&self.columns, region.start_column, region.end_column);
        for key in self.allocated_chunks_in(region) {
            let Some(summary) = self.directory.summary(&key) else {
                continue;
            };
            if summary.cells == 0 {
                continue;
            }
            let row_base = key.row_block.saturating_mul(rows_per_chunk);
            let rows_covered = covers(
                &row_ids,
                row_base.saturating_add(u64::from(summary.first_row)),
                row_base.saturating_add(u64::from(summary.last_row)),
            );
            let clean = !self.dirty_keys.contains(&key);
            if clean
                && rows_covered
                && let Some(totals) = self.directory.totals(&key)
            {
                let column_base = key.column_block.saturating_mul(columns_per_chunk);
                for (local_column, column) in totals.columns() {
                    if contains(
                        &column_ids,
                        column_base.saturating_add(u64::from(*local_column)),
                    ) {
                        accumulator.add_column(column);
                    }
                }
                continue;
            }
            let Some(entry) = self.cache.peek(&key) else {
                missing.push(key);
                continue;
            };
            scanned.push(key);
            for (local, cell) in entry.data.iter() {
                let Ok(id) = self.chunk_shape.global_id(key, *local) else {
                    continue;
                };
                if let (Some(row), Some(column)) = (
                    self.rows.visible_of(id.row),
                    self.columns.visible_of(id.column),
                ) && region.contains(CellPosition::new(row, column))
                {
                    accumulator.add_value(&cell.value);
                }
            }
        }
        RangeAggregate {
            totals: accumulator.finish(),
            missing,
            scanned,
        }
    }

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

    fn locate(&self, position: CellPosition) -> Option<(ChunkKey, LocalCellPosition)> {
        let row = self.rows.id_of(position.row)?;
        let column = self.columns.id_of(position.column)?;
        Some(self.chunk_shape.address(CellId::new(row, column)))
    }

    #[must_use]
    pub const fn directory(&self) -> &ChunkDirectory {
        &self.directory
    }

    #[must_use]
    pub const fn dimensions(&self) -> &SheetDimensions {
        &self.dimensions
    }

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

    /// Pins the chunk needed by an in-progress editor or deferred interaction.
    /// Pins are reference counted; release each with [`Self::unpin_cell`].
    pub fn pin_cell(&mut self, position: CellPosition) -> Result<(), SheetError> {
        let key = self
            .chunk_key_of(position)
            .ok_or(SheetError::CoordinateOverflow)?;
        self.pin_chunk(key);
        Ok(())
    }

    /// Releases one pin taken by [`Self::pin_cell`].
    pub fn unpin_cell(&mut self, position: CellPosition) {
        if let Some(key) = self.chunk_key_of(position) {
            self.unpin_chunk(key);
        }
    }

    /// Pins one chunk for a deferred multi-cell interaction.
    pub fn pin_chunk(&mut self, key: ChunkKey) {
        let count = self.interaction_pins.entry(key).or_insert(0);
        *count = count.saturating_add(1);
    }

    /// Releases one pin taken by [`Self::pin_chunk`].
    pub fn unpin_chunk(&mut self, key: ChunkKey) {
        self.release_pin(key);
        self.maintain_cache();
    }

    fn release_pin(&mut self, key: ChunkKey) {
        if let Some(count) = self.interaction_pins.get_mut(&key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.interaction_pins.remove(&key);
            }
        }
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

    /// Mutates a populated cell only when existing data is known.
    pub fn set_cell(
        &mut self,
        position: CellPosition,
        cell: Cell,
    ) -> Result<MutationOutcome, SheetError> {
        self.ensure_mutable(position)?;
        let (key, local) = self
            .locate(position)
            .ok_or(SheetError::CoordinateOverflow)?;
        self.ensure_resident_for_mutation(key)?;
        let entry = self.ensure_entry(key);
        let generation = entry
            .generation
            .checked_add(1)
            .ok_or(SheetError::CoordinateOverflow)?;
        let previous = Arc::make_mut(&mut entry.data).set_cell(local, cell);
        entry.generation = generation;
        let population_changed = previous.is_none();
        if population_changed {
            self.populated_cell_count = self
                .populated_cell_count
                .checked_add(1)
                .ok_or(SheetError::CoordinateOverflow)?;
        }
        if population_changed || !self.directory.contains(&key) {
            self.directory.include(key, local);
        }
        self.dirty_keys.insert(key);
        self.document_changed();
        self.finish_entry_mutation(key);
        if population_changed {
            self.mark_metadata_dirty()?;
        }
        Ok(MutationOutcome {
            previous,
            populated_cell_count: self.populated_cell_count,
            chunk_key: key,
            generation,
        })
    }

    /// Clears a cell without materializing a confirmed-empty chunk.
    pub fn clear_cell(&mut self, position: CellPosition) -> Result<MutationOutcome, SheetError> {
        self.ensure_mutable(position)?;
        let (key, local) = self
            .locate(position)
            .ok_or(SheetError::CoordinateOverflow)?;
        self.ensure_resident_for_mutation(key)?;
        let Some(entry) = self.cache.get_mut(&key) else {
            return Ok(MutationOutcome {
                previous: None,
                populated_cell_count: self.populated_cell_count,
                chunk_key: key,
                generation: 0,
            });
        };
        if entry.data.cell(local).is_none() {
            return Ok(MutationOutcome {
                previous: None,
                populated_cell_count: self.populated_cell_count,
                chunk_key: key,
                generation: entry.generation,
            });
        }
        let previous = Arc::make_mut(&mut entry.data).clear_cell(local);
        entry.generation = entry
            .generation
            .checked_add(1)
            .ok_or(SheetError::CoordinateOverflow)?;
        let generation = entry.generation;
        self.populated_cell_count = self.populated_cell_count.saturating_sub(1);
        self.directory.note_cleared(&key);
        self.dirty_keys.insert(key);
        self.document_changed();
        self.finish_entry_mutation(key);
        self.mark_metadata_dirty()?;
        Ok(MutationOutcome {
            previous,
            populated_cell_count: self.populated_cell_count,
            chunk_key: key,
            generation,
        })
    }

    /// Parses editor input, treating an empty string as cell deletion.
    pub fn commit_input(
        &mut self,
        position: CellPosition,
        input: &str,
    ) -> Result<MutationOutcome, SheetError> {
        match Cell::from_input(input) {
            Some(cell) => self.set_cell(position, cell),
            None => self.clear_cell(position),
        }
    }

    /// Filters `keys` to the allocated, non-resident, readable chunks.
    #[must_use]
    pub fn keys_requiring_load(&self, keys: impl IntoIterator<Item = ChunkKey>) -> Vec<ChunkKey> {
        let mut keys = keys
            .into_iter()
            .filter(|key| {
                self.directory.contains(key)
                    && !self.cache.contains(key)
                    && !self.unreadable.contains(key)
            })
            .collect::<Vec<_>>();
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    /// Returns the first unreadable chunk among `keys`, if any.
    #[must_use]
    pub fn first_unreadable(&self, keys: impl IntoIterator<Item = ChunkKey>) -> Option<ChunkKey> {
        keys.into_iter().find(|key| self.unreadable.contains(key))
    }

    /// Applies every change or none of them.
    ///
    /// All target chunks are validated before the first mutation and pinned
    /// while the batch runs, so cache maintenance cannot evict a chunk midway.
    /// Returns the inverse batch, in application order, that restores the
    /// previous values (suitable for undo).
    pub fn apply_changes(&mut self, changes: &[CellChange]) -> Result<Vec<CellChange>, SheetError> {
        self.ensure_open()?;
        let mut keys = Vec::with_capacity(changes.len());
        for change in changes {
            if !change.position.is_valid() {
                return Err(SheetError::CoordinateOverflow);
            }
            let key = self
                .chunk_key_of(change.position)
                .ok_or(SheetError::CoordinateOverflow)?;
            self.ensure_resident_for_mutation(key)?;
            keys.push(key);
        }
        keys.sort_unstable();
        keys.dedup();
        for key in &keys {
            self.pin_chunk(*key);
        }
        let mut inverse = Vec::with_capacity(changes.len());
        let mut failure = None;
        for change in changes {
            let outcome = match &change.cell {
                Some(cell) => self.set_cell(change.position, cell.clone()),
                None => self.clear_cell(change.position),
            };
            match outcome {
                Ok(outcome) => inverse.push(CellChange {
                    position: change.position,
                    cell: outcome.previous,
                }),
                // Unreachable after validation except for generation overflow.
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        for key in &keys {
            self.release_pin(*key);
        }
        self.maintain_cache();
        if let Some(error) = failure {
            return Err(error);
        }
        inverse.reverse();
        Ok(inverse)
    }

    /// Lists allocated chunks storing cells of the visible `region`, sorted
    /// by key. The cost is bounded by stored chunks, not by region size.
    #[must_use]
    pub fn allocated_chunks_in(&self, region: CellRegion) -> Vec<ChunkKey> {
        let mut keys = Vec::new();
        for bounds in self.region_chunk_bounds(region) {
            keys.extend(
                self.directory
                    .row_band(bounds.start_row, bounds.end_row)
                    .map(|(key, _)| *key)
                    .filter(|key| bounds.contains(*key)),
            );
        }
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    /// Lists populated visible positions inside `region`, sorted row-major.
    ///
    /// Every allocated chunk intersecting the region must be resident.
    pub fn populated_cells_in(&self, region: CellRegion) -> Result<Vec<CellPosition>, SheetError> {
        let mut positions = Vec::new();
        for key in self.allocated_chunks_in(region) {
            if self.unreadable.contains(&key) {
                return Err(SheetError::ChunkUnreadable(key));
            }
            let Some(entry) = self.cache.peek(&key) else {
                return Err(SheetError::ChunkNotReady(key));
            };
            for (local, _) in entry.data.iter() {
                let Ok(id) = self.chunk_shape.global_id(key, *local) else {
                    continue;
                };
                if let (Some(row), Some(column)) = (
                    self.rows.visible_of(id.row),
                    self.columns.visible_of(id.column),
                ) {
                    let position = CellPosition::new(row, column);
                    if region.contains(position) {
                        positions.push(position);
                    }
                }
            }
        }
        positions.sort_unstable_by_key(|position| (position.row, position.column));
        Ok(positions)
    }

    pub fn set_row_height(&mut self, row: u64, size: f32) -> Result<bool, SheetError> {
        self.ensure_open()?;
        let id = self.rows.id_of(row).ok_or(SheetError::CoordinateOverflow)?;
        let changed = self
            .dimensions
            .rows_mut()
            .set(DimensionAxis::Row, id, size)?;
        self.dimensions_changed(changed)
    }

    pub fn set_column_width(&mut self, column: u64, size: f32) -> Result<bool, SheetError> {
        self.ensure_open()?;
        let id = self
            .columns
            .id_of(column)
            .ok_or(SheetError::CoordinateOverflow)?;
        let changed = self
            .dimensions
            .columns_mut()
            .set(DimensionAxis::Column, id, size)?;
        self.dimensions_changed(changed)
    }

    /// Sets the size of the row or column with permanent `id`. A row or
    /// column that is no longer shown is left alone.
    pub fn set_size(
        &mut self,
        axis: DimensionAxis,
        id: u64,
        size: f32,
    ) -> Result<bool, SheetError> {
        self.ensure_open()?;
        if self.axis_map(axis).visible_of(id).is_none() {
            return Ok(false);
        }
        let sizes = match axis {
            DimensionAxis::Row => self.dimensions.rows_mut(),
            DimensionAxis::Column => self.dimensions.columns_mut(),
        };
        let changed = sizes.set(axis, id, size)?;
        self.dimensions_changed(changed)
    }

    /// The permanent ID of the cell shown at `position`.
    #[must_use]
    pub fn cell_id(&self, position: CellPosition) -> Option<CellId> {
        Some(CellId::new(
            self.rows.id_of(position.row)?,
            self.columns.id_of(position.column)?,
        ))
    }

    /// Where the cell with permanent `id` is shown, or `None` once its row
    /// or column was deleted.
    #[must_use]
    pub fn position_of(&self, id: CellId) -> Option<CellPosition> {
        Some(CellPosition::new(
            self.rows.visible_of(id.row)?,
            self.columns.visible_of(id.column)?,
        ))
    }

    /// Row and column maps and sizes for the screen.
    #[must_use]
    pub fn geometry(&self, version: u64) -> crate::Geometry {
        crate::Geometry {
            version,
            shape: self.chunk_shape,
            rows: self.rows.clone(),
            columns: self.columns.clone(),
            dimensions: self.dimensions.clone(),
        }
    }

    /// Chunks covering `region`, widened by `margin` chunks on every side,
    /// without duplicates and capped at `limit` keys.
    #[must_use]
    pub fn view_keys(&self, region: CellRegion, margin: u64, limit: usize) -> Vec<ChunkKey> {
        let maximum = self.chunk_shape.maximum_key();
        let mut seen = HashSet::new();
        let mut keys = Vec::new();
        for bounds in self.region_chunk_bounds(region) {
            let widened = ChunkBounds {
                start_row: bounds.start_row.saturating_sub(margin),
                end_row: bounds.end_row.saturating_add(margin).min(maximum.row_block),
                start_column: bounds.start_column.saturating_sub(margin),
                end_column: bounds
                    .end_column
                    .saturating_add(margin)
                    .min(maximum.column_block),
            };
            for key in collect_keys(widened, limit.saturating_sub(keys.len())) {
                if seen.insert(key) {
                    keys.push(key);
                }
            }
            if keys.len() >= limit {
                break;
            }
        }
        keys
    }

    /// What the screen may show for `key`: its resident cells, confirmed
    /// emptiness, or unreadability. `None` while it is unknown (not loaded).
    #[must_use]
    pub fn view_chunk(&self, key: ChunkKey) -> Option<crate::ViewChunk> {
        if self.open_state != OpenState::Open {
            return None;
        }
        if let Some(entry) = self.cache.peek(&key) {
            Some(crate::ViewChunk::Data(Arc::clone(&entry.data)))
        } else if self.unreadable.contains(&key) {
            Some(crate::ViewChunk::Unreadable)
        } else if self.directory.contains(&key) {
            None
        } else {
            Some(crate::ViewChunk::Empty)
        }
    }

    fn dimensions_changed(&mut self, changed: bool) -> Result<bool, SheetError> {
        if changed {
            self.document_changed();
            self.mark_metadata_dirty()?;
        }
        Ok(changed)
    }

    /// Plans visible and prefetched reads without performing any I/O.
    pub fn plan_region(
        &mut self,
        region: CellRegion,
        view_epoch: u64,
    ) -> (PrepareRegionStats, Option<LoadPlan>) {
        let mut stats = PrepareRegionStats {
            ready: self.open_state == OpenState::Open,
            ..PrepareRegionStats::default()
        };
        if self.open_state != OpenState::Open || !region.is_valid() || region.is_empty() {
            return (stats, None);
        }

        let visible_bounds = self.region_chunk_bounds(region);
        let mut visible_keys = Vec::new();
        for bounds in &visible_bounds {
            visible_keys.extend(collect_keys(*bounds, usize::MAX));
        }
        self.pinned_keys = visible_keys.iter().copied().collect();
        let margin = u64::from(self.cache_config.prefetch_chunk_margin);
        let maximum = self.chunk_shape.maximum_key();
        let mut prefetch_keys = Vec::new();
        for visible in &visible_bounds {
            let expanded = ChunkBounds {
                start_row: visible.start_row.saturating_sub(margin),
                end_row: visible
                    .end_row
                    .saturating_add(margin)
                    .min(maximum.row_block),
                start_column: visible.start_column.saturating_sub(margin),
                end_column: visible
                    .end_column
                    .saturating_add(margin)
                    .min(maximum.column_block),
            };
            prefetch_keys.extend(collect_keys(
                expanded,
                MAX_READ_BATCH_KEYS.saturating_mul(4),
            ));
        }

        let mut keys = self.interaction_pins.keys().copied().collect::<Vec<_>>();
        keys.sort_unstable();
        let mut seen = keys.iter().copied().collect::<HashSet<_>>();
        for key in visible_keys {
            if seen.insert(key) {
                keys.push(key);
            }
        }
        for key in prefetch_keys {
            if seen.insert(key) {
                keys.push(key);
            }
        }
        stats.required_chunks = self
            .pinned_keys
            .iter()
            .chain(
                self.interaction_pins
                    .keys()
                    .filter(|key| !self.pinned_keys.contains(key)),
            )
            .count();
        let mut requested = Vec::new();
        for key in keys {
            let required =
                self.pinned_keys.contains(&key) || self.interaction_pins.contains_key(&key);
            if self.cache.get(&key).is_some() {
                self.hits = self.hits.saturating_add(1);
                if required {
                    stats.resident_chunks += 1;
                }
            } else if !self.directory.contains(&key) {
                if required {
                    stats.confirmed_empty_chunks += 1;
                }
            } else if self.unreadable.contains(&key) {
                if required {
                    stats.unreadable_chunks += 1;
                    stats.ready = false;
                }
            } else {
                self.misses = self.misses.saturating_add(1);
                if required {
                    stats.ready = false;
                }
                if !self.in_flight_reads.contains_key(&key)
                    && !self.deferred_reads.contains(&key)
                    && requested.len() < MAX_READ_BATCH_KEYS
                    && self.in_flight_read_batches.len() < MAX_IN_FLIGHT_READ_BATCHES
                {
                    requested.push(key);
                }
            }
        }
        stats.requested_chunks = requested.len();
        self.maintain_cache();
        if requested.is_empty() {
            return (stats, None);
        }
        let request_id = self.allocate_request_id();
        for key in &requested {
            self.in_flight_reads.insert(*key, request_id);
        }
        self.in_flight_read_batches.insert(request_id);
        (
            stats,
            Some(LoadPlan {
                request_id,
                view_epoch,
                keys: requested,
            }),
        )
    }

    /// Merges a read completion. Stale view epochs are still valid data.
    ///
    /// Every in-flight marker of `request_id` is released, including keys the
    /// completion did not mention, so no key can stay "in flight" forever.
    pub fn complete_load(
        &mut self,
        request_id: RequestId,
        _view_epoch: u64,
        chunks: impl IntoIterator<Item = LoadedChunk>,
    ) {
        self.in_flight_read_batches.remove(&request_id);
        for loaded in chunks {
            if self.unreadable.contains(&loaded.key)
                || self
                    .cache
                    .peek(&loaded.key)
                    .is_some_and(CacheEntry::is_dirty)
            {
                continue;
            }
            match loaded.data {
                Some(data) if !data.is_empty() => {
                    if let Some(summary) = data.summary() {
                        self.directory.set_summary(loaded.key, summary);
                        self.directory
                            .set_totals(&loaded.key, Some(Arc::new(ChunkTotals::of(&data))));
                    }
                    self.insert_clean_entry_arc(loaded.key, data);
                }
                Some(_) | None => {
                    self.directory.remove(&loaded.key);
                    self.remove_entry(loaded.key);
                }
            }
        }
        self.in_flight_reads
            .retain(|_, in_flight| *in_flight != request_id);
        self.maintain_cache();
    }

    /// Quarantines chunks whose persisted bytes could not be decoded.
    ///
    /// They stay allocated (their data still exists on disk), are never
    /// re-requested, and reject mutation until the workbook is reopened.
    pub fn mark_unreadable(&mut self, keys: impl IntoIterator<Item = ChunkKey>) {
        for key in keys {
            self.in_flight_reads.remove(&key);
            self.deferred_reads.remove(&key);
            self.unreadable.insert(key);
        }
    }

    /// Returns the number of quarantined chunks.
    #[must_use]
    pub fn unreadable_chunk_count(&self) -> usize {
        self.unreadable.len()
    }

    /// Defers the keys of a failed read batch until [`Self::retry_deferred_loads`].
    pub fn fail_load(&mut self, request_id: RequestId) {
        self.in_flight_read_batches.remove(&request_id);
        let failed = self
            .in_flight_reads
            .iter()
            .filter(|(_, in_flight)| **in_flight == request_id)
            .map(|(key, _)| *key)
            .collect::<Vec<_>>();
        for key in failed {
            self.in_flight_reads.remove(&key);
            self.deferred_reads.insert(key);
        }
    }

    /// Returns whether failed reads are waiting for a retry.
    #[must_use]
    pub fn has_deferred_loads(&self) -> bool {
        !self.deferred_reads.is_empty()
    }

    /// Makes deferred reads eligible for the next [`Self::plan_region`].
    pub fn retry_deferred_loads(&mut self) {
        self.deferred_reads.clear();
    }

    /// Snapshots dirty chunks and metadata, coalescing generations already sent.
    pub fn take_writeback_plan(&mut self) -> Option<WritebackPlan> {
        if self.open_state == OpenState::Opening {
            return None;
        }
        let mut keys = self.dirty_keys.iter().copied().collect::<Vec<_>>();
        keys.sort_unstable();
        let mut chunks = Vec::new();
        for key in keys {
            if chunks.len() == MAX_WRITE_BATCH_CHUNKS {
                break;
            }
            let Some(entry) = self.cache.peek_mut(&key) else {
                continue;
            };
            if entry.is_dirty() && entry.write_in_flight.is_none() {
                entry.write_in_flight = Some(entry.generation);
                chunks.push(ChunkWriteSnapshot {
                    key,
                    generation: entry.generation,
                    data: Arc::clone(&entry.data),
                });
            }
        }
        // Writing a chunk costs a full encode anyway; tighten its bounds and
        // record the totals the stored copy will have.
        for snapshot in &chunks {
            if let Some(summary) = snapshot.data.summary() {
                self.directory.set_summary(snapshot.key, summary);
                self.directory.set_totals(
                    &snapshot.key,
                    Some(Arc::new(ChunkTotals::of(&snapshot.data))),
                );
            }
        }
        let metadata_generation = if self.metadata_generation != self.persisted_metadata_generation
            && self.metadata_write_in_flight.is_none()
        {
            self.metadata_write_in_flight = Some(self.metadata_generation);
            Some(self.metadata_generation)
        } else {
            None
        };
        if chunks.is_empty() && metadata_generation.is_none() {
            return None;
        }
        let metadata = metadata_generation.map(|_| self.metadata_snapshot());
        let request_id = self.allocate_request_id();
        self.pending_writes.insert(
            request_id,
            PendingWrite {
                chunks: chunks
                    .iter()
                    .map(|snapshot| (snapshot.key, snapshot.generation))
                    .collect(),
                metadata_generation,
                restore_point: metadata.as_ref().map(|snapshot| snapshot.active_cell),
            },
        );
        Some(WritebackPlan {
            request_id,
            chunks,
            metadata,
        })
    }

    /// Acknowledges exactly the generations represented by `request_id`.
    pub fn acknowledge_write(&mut self, request_id: RequestId) {
        let Some(pending) = self.pending_writes.remove(&request_id) else {
            return;
        };
        let mut empty_entries = Vec::new();
        for (key, generation) in pending.chunks {
            let mut remove_directory = false;
            let mut clean = false;
            if let Some(entry) = self.cache.peek_mut(&key) {
                if entry.write_in_flight == Some(generation) {
                    entry.write_in_flight = None;
                }
                entry.persisted_generation = entry.persisted_generation.max(generation);
                clean = !entry.is_dirty();
                if entry.generation == generation {
                    if entry.data.is_empty() {
                        remove_directory = true;
                        empty_entries.push(key);
                    } else if !self.directory.contains(&key)
                        && let Some(summary) = entry.data.summary()
                    {
                        self.directory.set_summary(key, summary);
                    }
                }
            }
            if clean {
                self.dirty_keys.remove(&key);
            }
            if remove_directory {
                self.directory.remove(&key);
            }
        }
        for key in empty_entries {
            self.remove_entry(key);
        }
        if let Some(generation) = pending.metadata_generation {
            if self.metadata_write_in_flight == Some(generation) {
                self.metadata_write_in_flight = None;
            }
            self.persisted_metadata_generation = self.persisted_metadata_generation.max(generation);
            if let Some(restore_point) = pending.restore_point {
                self.persisted_restore_point = restore_point;
            }
        }
        self.maintain_cache();
    }

    /// Retains dirty state after a failed atomic write.
    pub fn fail_write(&mut self, request_id: RequestId) {
        let Some(pending) = self.pending_writes.remove(&request_id) else {
            return;
        };
        for (key, generation) in pending.chunks {
            if let Some(entry) = self.cache.peek_mut(&key)
                && entry.write_in_flight == Some(generation)
            {
                entry.write_in_flight = None;
            }
        }
        if pending
            .metadata_generation
            .is_some_and(|generation| self.metadata_write_in_flight == Some(generation))
        {
            self.metadata_write_in_flight = None;
        }
    }

    /// Reports whether any chunk or metadata generation still needs an exact
    /// storage acknowledgement before a durable flush can be requested.
    #[must_use]
    pub fn has_pending_writeback(&self) -> bool {
        self.metadata_generation != self.persisted_metadata_generation
            || self.metadata_write_in_flight.is_some()
            || !self.pending_writes.is_empty()
            || !self.dirty_keys.is_empty()
    }

    /// Returns whether [`Self::take_writeback_plan`] would produce a plan now:
    /// some dirty chunk or metadata has no write in flight.
    #[must_use]
    pub fn has_submittable_writeback(&self) -> bool {
        (self.metadata_generation != self.persisted_metadata_generation
            && self.metadata_write_in_flight.is_none())
            || self.dirty_keys.iter().any(|key| {
                self.cache
                    .peek(key)
                    .is_some_and(|entry| entry.is_dirty() && entry.write_in_flight.is_none())
            })
    }

    /// Returns whether any dirty generation is not covered by an in-flight
    /// write, including generations blocked behind an older in-flight write.
    #[must_use]
    pub fn has_unsubmitted_writeback(&self) -> bool {
        (self.metadata_generation != self.persisted_metadata_generation
            && self.metadata_write_in_flight != Some(self.metadata_generation))
            || self.dirty_keys.iter().any(|key| {
                self.cache.peek(key).is_some_and(|entry| {
                    entry.is_dirty() && entry.write_in_flight != Some(entry.generation)
                })
            })
    }

    /// Returns whether decoded bytes exceed the cache budget. Dirty chunks
    /// cannot be evicted, so owners should write back promptly when true.
    #[must_use]
    pub const fn is_over_budget(&self) -> bool {
        self.resident_bytes > self.cache_config.max_estimated_decoded_bytes
    }

    /// Allocates an explicit flush id without waiting for storage.
    pub fn request_flush(&mut self) -> Result<FlushId, SheetError> {
        self.ensure_open()?;
        let id = self.next_flush_id;
        self.next_flush_id = self
            .next_flush_id
            .checked_add(1)
            .ok_or(SheetError::CoordinateOverflow)?;
        Ok(id)
    }

    /// Rejects new edits while the controller persists and flushes for close.
    ///
    /// A moved restore point is folded into the close-time metadata write.
    pub fn begin_closing(&mut self) -> Result<(), SheetError> {
        self.ensure_open()?;
        if self.restore_point != self.persisted_restore_point {
            self.mark_metadata_dirty()?;
        }
        let mut keys = self.dirty_keys.iter().copied().collect::<Vec<_>>();
        keys.sort_unstable();
        let chunks = keys
            .into_iter()
            .filter_map(|key| {
                self.cache.peek(&key).map(|entry| ChunkWriteSnapshot {
                    key,
                    generation: entry.generation,
                    data: Arc::clone(&entry.data),
                })
            })
            .collect();
        let metadata_generation = (self.metadata_generation != self.persisted_metadata_generation)
            .then_some(self.metadata_generation);
        self.close_checkpoint = Some(CloseCheckpoint {
            chunks,
            metadata_generation,
        });
        self.open_state = OpenState::Closing;
        Ok(())
    }

    /// Restores editability when close is canceled by a storage failure.
    pub fn cancel_closing(&mut self) {
        if self.open_state == OpenState::Closing {
            self.close_checkpoint = None;
            self.open_state = OpenState::Open;
        }
    }

    /// Reinstates the close-time dirty snapshots when a durability barrier
    /// fails after their individual write acknowledgements.
    pub fn restore_after_flush_failure(&mut self) {
        if self.open_state != OpenState::Closing {
            return;
        }
        let checkpoint = self.close_checkpoint.take();
        if let Some(checkpoint) = checkpoint {
            for snapshot in checkpoint.chunks {
                self.remove_entry(snapshot.key);
                let estimated_bytes = snapshot.data.estimated_decoded_bytes();
                let summary = snapshot.data.summary();
                let totals = Arc::new(ChunkTotals::of(&snapshot.data));
                self.resident_bytes = self.resident_bytes.saturating_add(estimated_bytes);
                self.cache.put(
                    snapshot.key,
                    CacheEntry {
                        data: snapshot.data,
                        estimated_bytes,
                        generation: snapshot.generation,
                        persisted_generation: snapshot.generation.saturating_sub(1),
                        write_in_flight: None,
                    },
                );
                self.dirty_keys.insert(snapshot.key);
                match summary {
                    Some(summary) => {
                        self.directory.set_summary(snapshot.key, summary);
                        self.directory.set_totals(&snapshot.key, Some(totals));
                    }
                    None => {
                        self.directory.remove(&snapshot.key);
                    }
                }
            }
            if let Some(generation) = checkpoint.metadata_generation {
                self.metadata_generation = self.metadata_generation.max(generation);
                self.persisted_metadata_generation = self
                    .persisted_metadata_generation
                    .min(generation.saturating_sub(1));
                self.metadata_write_in_flight = None;
            }
        }
        self.open_state = OpenState::Open;
        self.maintain_cache();
    }

    /// Discards retry snapshots after the close-time durability barrier.
    pub fn finish_closing(&mut self) {
        if self.open_state == OpenState::Closing {
            self.close_checkpoint = None;
        }
    }

    #[must_use]
    pub fn metadata_snapshot(&self) -> WorkbookMetadataSnapshot {
        WorkbookMetadataSnapshot {
            generation: self.metadata_generation,
            chunk_shape: self.chunk_shape,
            active_cell: self.restore_point,
            populated_cell_count: self.populated_cell_count,
            default_row_height: self.dimensions.rows().default_size(),
            default_column_width: self.dimensions.columns().default_size(),
            row_height_overrides: self
                .dimensions
                .rows()
                .overrides()
                .iter()
                .map(|(index, size)| (*index, *size))
                .collect(),
            column_width_overrides: self
                .dimensions
                .columns()
                .overrides()
                .iter()
                .map(|(index, size)| (*index, *size))
                .collect(),
            row_layout: self.rows.layout(),
            column_layout: self.columns.layout(),
            detached_rows: self.detached_ranges(DimensionAxis::Row),
            detached_columns: self.detached_ranges(DimensionAxis::Column),
        }
    }

    fn detached_ranges(&self, axis: DimensionAxis) -> Vec<IdRange> {
        self.detached
            .iter()
            .filter(|detached| detached.axis == axis)
            .map(|detached| detached.range)
            .collect()
    }

    #[must_use]
    pub fn cache_stats(&self) -> ChunkCacheStats {
        ChunkCacheStats {
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            resident_chunks: self.cache.len(),
            resident_bytes: self.resident_bytes,
            dirty_chunks: self.dirty_keys.len(),
            in_flight_reads: self.in_flight_reads.len(),
            in_flight_writes: self.pending_writes.len(),
            unreadable_chunks: self.unreadable.len(),
        }
    }

    // ----- Structure: insert, delete, undo, reclamation ------------------

    /// Returns one past the last visible index on `axis` holding cell data or
    /// a custom size. Derived from chunk summaries; never loads a chunk.
    #[must_use]
    pub fn content_end(&self, axis: DimensionAxis) -> u64 {
        let rows_per_chunk = u64::from(self.chunk_shape.rows);
        let columns_per_chunk = u64::from(self.chunk_shape.columns);
        let mut end = 0_u64;
        for (key, summary) in self.directory.iter() {
            if summary.cells == 0 {
                continue;
            }
            let row_base = key.row_block.saturating_mul(rows_per_chunk);
            let column_base = key.column_block.saturating_mul(columns_per_chunk);
            let row_last = self.rows.last_visible_in(
                row_base.saturating_add(u64::from(summary.first_row)),
                row_base.saturating_add(u64::from(summary.last_row)),
            );
            let column_last = self.columns.last_visible_in(
                column_base.saturating_add(u64::from(summary.first_column)),
                column_base.saturating_add(u64::from(summary.last_column)),
            );
            let (own, other) = match axis {
                DimensionAxis::Row => (row_last, column_last),
                DimensionAxis::Column => (column_last, row_last),
            };
            if let (Some(last), Some(_)) = (own, other) {
                end = end.max(last.saturating_add(1));
            }
        }
        let (map, overrides) = match axis {
            DimensionAxis::Row => (&self.rows, self.dimensions.rows().overrides()),
            DimensionAxis::Column => (&self.columns, self.dimensions.columns().overrides()),
        };
        for id in overrides.keys() {
            if let Some(visible) = map.visible_of(*id) {
                end = end.max(visible.saturating_add(1));
            }
        }
        end
    }

    /// Inserts `count` empty rows or columns at visible index `at`.
    ///
    /// Returns `Ok(None)` when nothing at or after `at` has content, so the
    /// map stays unfragmented. Refuses an insert that would push content
    /// past the end of the sheet.
    pub fn insert(
        &mut self,
        axis: DimensionAxis,
        at: u64,
        count: u64,
    ) -> Result<Option<StructureEdit>, SheetError> {
        self.ensure_open()?;
        let limit = self.axis_map(axis).limit();
        if count == 0 {
            return Ok(None);
        }
        if at >= limit || count > limit - at {
            return Err(SheetError::AxisRangeOutOfBounds { at, count });
        }
        let end = self.content_end(axis);
        if at >= end {
            return Ok(None);
        }
        if count > limit - end {
            return Err(SheetError::ContentWouldLeaveSheet { axis });
        }
        let before = self.axis_map(axis).clone();
        // The IDs pushed off the end hold no content (checked above).
        let _pushed_off = self.axis_map_mut(axis).insert(at, count)?;
        let after = self.axis_map(axis).clone();
        self.structure_changed();
        Ok(Some(StructureEdit {
            axis,
            before,
            after,
            detached: Vec::new(),
        }))
    }

    /// Deletes `count` rows or columns at visible index `at`.
    ///
    /// The range is clamped to the content end, so deleting empty space past
    /// the data is a no-op (`Ok(None)`). Deleted IDs keep their stored cells,
    /// pinned for undo, until released.
    pub fn delete(
        &mut self,
        axis: DimensionAxis,
        at: u64,
        count: u64,
    ) -> Result<Option<StructureEdit>, SheetError> {
        self.ensure_open()?;
        let limit = self.axis_map(axis).limit();
        if count == 0 {
            return Ok(None);
        }
        if at >= limit || count > limit - at {
            return Err(SheetError::AxisRangeOutOfBounds { at, count });
        }
        let end = self.content_end(axis);
        let effective = (at + count).min(end).saturating_sub(at);
        if effective == 0 {
            return Ok(None);
        }
        let before = self.axis_map(axis).clone();
        let detached = self.axis_map_mut(axis).delete(at, effective)?;
        let after = self.axis_map(axis).clone();
        for range in &detached {
            self.detached.push(Detached {
                axis,
                range: *range,
                pinned: true,
                cursor: None,
            });
        }
        self.structure_changed();
        Ok(Some(StructureEdit {
            axis,
            before,
            after,
            detached,
        }))
    }

    /// Replaces an axis map, for undo and redo of a [`StructureEdit`].
    ///
    /// `detached` lists IDs the new map removes (a redone delete); they are
    /// pinned again. Detached ranges the new map shows again are forgotten.
    pub fn apply_axis(&mut self, axis: DimensionAxis, map: &AxisMap, detached: &[IdRange]) {
        self.axis_map_mut(axis).restore(map);
        for range in detached {
            if !self
                .detached
                .iter()
                .any(|known| known.axis == axis && known.range == *range)
            {
                self.detached.push(Detached {
                    axis,
                    range: *range,
                    pinned: true,
                    cursor: None,
                });
            }
        }
        let rows = &self.rows;
        let columns = &self.columns;
        self.detached.retain(|known| {
            let map = match known.axis {
                DimensionAxis::Row => rows,
                DimensionAxis::Column => columns,
            };
            !map.is_mapped(known.range)
        });
        self.structure_changed();
    }

    /// Lets the reclaimer clear detached IDs that undo can no longer restore.
    pub fn release_detached(&mut self, axis: DimensionAxis, ranges: &[IdRange]) {
        for known in &mut self.detached {
            if known.axis == axis && ranges.contains(&known.range) {
                known.pinned = false;
            }
        }
    }

    /// Returns whether released detached rows or columns may still hold cells.
    #[must_use]
    pub fn has_reclaim_work(&self) -> bool {
        self.open_state == OpenState::Open && self.detached.iter().any(|known| !known.pinned)
    }

    /// Clears stored cells of released detached rows or columns, one chunk
    /// per call. A chunk that is not resident is pinned so the next
    /// [`Self::plan_region`] requests it.
    pub fn reclaim_step(&mut self) -> ReclaimStep {
        if self.open_state != OpenState::Open {
            return ReclaimStep::Idle;
        }
        loop {
            let Some(index) = self.detached.iter().position(|known| !known.pinned) else {
                return ReclaimStep::Idle;
            };
            let Detached {
                axis,
                range,
                cursor,
                ..
            } = self.detached[index].clone();
            let Some(key) = self.next_reclaim_key(axis, range, cursor) else {
                let _ = self.detached.remove(index);
                self.drop_detached_sizes(axis, range);
                self.structure_changed();
                continue;
            };
            if self.unreadable.contains(&key) {
                self.detached[index].cursor = Some(key);
                return ReclaimStep::Progress;
            }
            if !self.cache.contains(&key) {
                if self.reclaim_pin != Some(key) {
                    if let Some(previous) = self.reclaim_pin.take() {
                        self.release_pin(previous);
                    }
                    self.pin_chunk(key);
                    self.reclaim_pin = Some(key);
                }
                return ReclaimStep::Waiting(key);
            }
            self.clear_detached_cells(key, axis, range);
            self.detached[index].cursor = Some(key);
            if self.reclaim_pin == Some(key) {
                self.reclaim_pin = None;
                self.release_pin(key);
            }
            self.maintain_cache();
            return ReclaimStep::Progress;
        }
    }

    fn next_reclaim_key(
        &self,
        axis: DimensionAxis,
        range: IdRange,
        cursor: Option<ChunkKey>,
    ) -> Option<ChunkKey> {
        let rows_per_chunk = u64::from(self.chunk_shape.rows);
        let columns_per_chunk = u64::from(self.chunk_shape.columns);
        let after_cursor = |key: &ChunkKey| cursor.is_none_or(|done| *key > done);
        let overlaps = |key: &ChunkKey, summary: &ChunkSummary| match axis {
            DimensionAxis::Row => {
                let base = key.row_block.saturating_mul(rows_per_chunk);
                range.overlaps(
                    base.saturating_add(u64::from(summary.first_row)),
                    base.saturating_add(u64::from(summary.last_row)),
                )
            }
            DimensionAxis::Column => {
                let base = key.column_block.saturating_mul(columns_per_chunk);
                range.overlaps(
                    base.saturating_add(u64::from(summary.first_column)),
                    base.saturating_add(u64::from(summary.last_column)),
                )
            }
        };
        match axis {
            DimensionAxis::Row => self
                .directory
                .row_band(range.first / rows_per_chunk, range.last() / rows_per_chunk)
                .find(|(key, summary)| after_cursor(key) && overlaps(key, summary))
                .map(|(key, _)| *key),
            DimensionAxis::Column => self
                .directory
                .iter()
                .find(|(key, summary)| after_cursor(key) && overlaps(key, summary))
                .map(|(key, _)| *key),
        }
    }

    fn clear_detached_cells(&mut self, key: ChunkKey, axis: DimensionAxis, range: IdRange) {
        let shape = self.chunk_shape;
        let Some(entry) = self.cache.peek(&key) else {
            return;
        };
        let map = self.axis_map(axis);
        let doomed = entry
            .data
            .iter()
            .filter_map(|(local, _)| {
                let id = shape.global_id(key, *local).ok()?;
                let own = match axis {
                    DimensionAxis::Row => id.row,
                    DimensionAxis::Column => id.column,
                };
                (range.contains(own) && map.visible_of(own).is_none()).then_some(*local)
            })
            .collect::<Vec<_>>();
        if doomed.is_empty() {
            return;
        }
        let Some(entry) = self.cache.peek_mut(&key) else {
            return;
        };
        let data = Arc::make_mut(&mut entry.data);
        let removed = doomed
            .iter()
            .filter(|local| data.clear_cell(**local).is_some())
            .count() as u64;
        entry.generation = entry.generation.saturating_add(1);
        let summary = entry.data.summary();
        self.populated_cell_count = self.populated_cell_count.saturating_sub(removed);
        match summary {
            Some(summary) => self.directory.set_summary(key, summary),
            None => {
                if let Some(mut empty) = self.directory.summary(&key) {
                    empty.cells = 0;
                    self.directory.set_summary(key, empty);
                }
            }
        }
        self.dirty_keys.insert(key);
        self.finish_entry_mutation(key);
        self.structure_changed();
    }

    fn drop_detached_sizes(&mut self, axis: DimensionAxis, range: IdRange) {
        let sizes = match axis {
            DimensionAxis::Row => self.dimensions.rows_mut(),
            DimensionAxis::Column => self.dimensions.columns_mut(),
        };
        let ids = sizes
            .overrides()
            .range(range.first..=range.last())
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in ids {
            let _ = sizes.reset(id);
        }
    }

    fn axis_map_mut(&mut self, axis: DimensionAxis) -> &mut AxisMap {
        match axis {
            DimensionAxis::Row => &mut self.rows,
            DimensionAxis::Column => &mut self.columns,
        }
    }

    /// Records a document change that must reach storage through metadata.
    fn structure_changed(&mut self) {
        self.document_changed();
        // Overflow would need 2^64 metadata changes in one session.
        let _ = self.mark_metadata_dirty();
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

    fn ensure_open(&self) -> Result<(), SheetError> {
        match self.open_state {
            OpenState::Open => Ok(()),
            OpenState::Opening => Err(SheetError::WorkbookNotOpen),
            OpenState::Closing => Err(SheetError::WorkbookClosing),
        }
    }

    fn ensure_mutable(&self, position: CellPosition) -> Result<(), SheetError> {
        self.ensure_open()?;
        if position.is_valid() {
            Ok(())
        } else {
            Err(SheetError::CoordinateOverflow)
        }
    }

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

    fn ensure_entry(&mut self, key: ChunkKey) -> &mut CacheEntry {
        if !self.cache.contains(&key) {
            let entry = CacheEntry::clean(DecodedChunk::default());
            self.resident_bytes = self.resident_bytes.saturating_add(entry.estimated_bytes);
            self.cache.put(key, entry);
        }
        self.cache
            .get_mut(&key)
            .expect("entry was inserted immediately above")
    }

    fn finish_entry_mutation(&mut self, key: ChunkKey) {
        if let Some(entry) = self.cache.peek_mut(&key) {
            self.resident_bytes = self.resident_bytes.saturating_sub(entry.estimated_bytes);
            entry.estimated_bytes = entry.data.estimated_decoded_bytes();
            self.resident_bytes = self.resident_bytes.saturating_add(entry.estimated_bytes);
        }
        self.maintain_cache();
    }

    fn insert_clean_entry_arc(&mut self, key: ChunkKey, data: Arc<DecodedChunk>) {
        self.remove_entry(key);
        let entry = CacheEntry::clean_arc(data);
        self.resident_bytes = self.resident_bytes.saturating_add(entry.estimated_bytes);
        self.cache.put(key, entry);
    }

    fn remove_entry(&mut self, key: ChunkKey) {
        if let Some(entry) = self.cache.pop(&key) {
            self.resident_bytes = self.resident_bytes.saturating_sub(entry.estimated_bytes);
        }
        self.dirty_keys.remove(&key);
    }

    fn maintain_cache(&mut self) {
        let attempts = self.cache.len();
        for _ in 0..attempts {
            if self.resident_bytes <= self.cache_config.max_estimated_decoded_bytes {
                break;
            }
            let Some((key, entry)) = self.cache.pop_lru() else {
                break;
            };
            let protected = self.pinned_keys.contains(&key)
                || self.interaction_pins.contains_key(&key)
                || entry.is_dirty()
                || entry.write_in_flight.is_some();
            if protected {
                self.cache.put(key, entry);
            } else {
                self.resident_bytes = self.resident_bytes.saturating_sub(entry.estimated_bytes);
                self.evictions = self.evictions.saturating_add(1);
            }
        }
    }

    fn document_changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    fn mark_metadata_dirty(&mut self) -> Result<(), SheetError> {
        self.metadata_generation = self
            .metadata_generation
            .checked_add(1)
            .ok_or(SheetError::CoordinateOverflow)?;
        Ok(())
    }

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

#[derive(Debug, Clone, Copy)]
struct ChunkBounds {
    start_row: u64,
    end_row: u64,
    start_column: u64,
    end_column: u64,
}

impl ChunkBounds {
    const fn contains(self, key: ChunkKey) -> bool {
        key.row_block >= self.start_row
            && key.row_block <= self.end_row
            && key.column_block >= self.start_column
            && key.column_block <= self.end_column
    }
}

/// Returns whether ID ranges sorted by first ID cover every ID in `first..=last`.
fn covers(ranges: &[IdRange], first: u64, last: u64) -> bool {
    let mut needed = first;
    for range in ranges {
        if range.first > needed {
            return false;
        }
        if range.last() >= needed {
            if range.last() >= last {
                return true;
            }
            needed = range.last() + 1;
        }
    }
    false
}

/// Returns whether ID ranges sorted by first ID contain `id`.
fn contains(ranges: &[IdRange], id: u64) -> bool {
    let slot = ranges.partition_point(|range| range.first <= id);
    slot.checked_sub(1)
        .is_some_and(|index| ranges[index].contains(id))
}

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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::{
        CacheConfig, Cell, CellAvailability, CellChange, CellId, CellPosition, CellRegion,
        CellValue, ChunkKey, ChunkShape, ChunkSummary, DecodedChunk, DimensionAxis, IdRange,
        LoadedChunk, LocalCellPosition, ReclaimStep, SHEET_ROWS, SheetError, SheetView,
        VirtualSheet,
    };

    /// Chunk address of a visible position on a sheet that was never restructured.
    fn address(position: CellPosition) -> (ChunkKey, LocalCellPosition) {
        ChunkShape::default().address(CellId::new(position.row, position.column))
    }

    fn known(key: ChunkKey) -> ChunkSummary {
        let _ = key;
        ChunkSummary::single(LocalCellPosition::new(0, 0))
    }

    fn config(bytes: usize) -> CacheConfig {
        CacheConfig {
            max_estimated_decoded_bytes: bytes,
            prefetch_chunk_margin: 0,
        }
    }

    fn text(value: &str) -> Cell {
        Cell::new(CellValue::Text(value.to_owned()))
    }

    fn one_cell_region(position: CellPosition) -> CellRegion {
        CellRegion::single(position).expect("valid test coordinate")
    }

    fn decoded(local: LocalCellPosition, value: &str) -> Arc<DecodedChunk> {
        let mut chunk = DecodedChunk::default();
        let _ = chunk.set_cell(local, text(value));
        Arc::new(chunk)
    }

    #[test]
    fn confirmed_empty_region_submits_no_read() {
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        let (stats, plan) = sheet.plan_region(one_cell_region(CellPosition::new(5_000_000, 0)), 1);
        assert_eq!(stats.required_chunks, 1);
        assert_eq!(stats.confirmed_empty_chunks, 1);
        assert_eq!(stats.requested_chunks, 0);
        assert!(stats.ready);
        assert!(plan.is_none());
        assert_eq!(sheet.cache_stats().in_flight_reads, 0);
    }

    #[test]
    fn directory_absent_cell_is_immediately_editable() {
        let position = CellPosition::new(5_000_000, 70);
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        assert!(matches!(
            sheet.availability(position),
            CellAvailability::Ready(None)
        ));
        let mutation = sheet.commit_input(position, "new").expect("immediate edit");
        assert_eq!(sheet.directory.len(), 1);
        assert!(sheet.directory.contains(&mutation.chunk_key));
        assert_eq!(sheet.cell(position), Some(&text("new")));
    }

    #[test]
    fn allocated_unloaded_chunk_is_deduplicated_and_cannot_be_edited() {
        let position = CellPosition::new(4096, 64);
        let key = address(position).0;
        let mut sheet = VirtualSheet::opening(config(1024 * 1024));
        sheet
            .install_opened(None, [key])
            .expect("valid empty metadata");

        assert!(matches!(
            sheet.availability(position),
            CellAvailability::Loading(found) if found == key
        ));
        assert!(matches!(
            sheet.commit_input(position, "do not overwrite"),
            Err(SheetError::ChunkNotReady(found)) if found == key
        ));

        let (_, first) = sheet.plan_region(one_cell_region(position), 7);
        let first = first.expect("allocated key loads");
        assert_eq!(first.keys, vec![key]);
        let (stats, duplicate) = sheet.plan_region(one_cell_region(position), 7);
        assert!(duplicate.is_none());
        assert_eq!(stats.requested_chunks, 0);
        let cache_stats = sheet.cache_stats();
        assert_eq!(cache_stats.misses, 2);
        assert_eq!(cache_stats.in_flight_reads, 1);
    }

    #[test]
    fn every_visible_key_is_considered_before_capped_prefetch_candidates() {
        let shape = ChunkShape::default();
        let last_key = ChunkKey::new(0, 1_024);
        let mut sheet = VirtualSheet::opening(config(1024 * 1024));
        sheet.install_opened(None, [last_key]).expect("opens");
        let region = CellRegion::new(0, 1, 0, 1_025_u64 * u64::from(shape.columns))
            .expect("wide visible region");

        let (stats, plan) = sheet.plan_region(region, 1);
        let plan = plan.expect("the final visible allocated key is not truncated");
        assert_eq!(stats.required_chunks, 1_025);
        assert_eq!(plan.keys, vec![last_key]);
    }

    #[test]
    fn deferred_interaction_requests_its_chunk_after_viewport_moves_away() {
        let pending_position = CellPosition::new(5_000_000, 0);
        let key = address(pending_position).0;
        let mut sheet = VirtualSheet::opening(config(1024 * 1024));
        sheet.install_opened(None, [key]).expect("opens");
        sheet.pin_cell(pending_position).expect("interaction pin");

        let (_, plan) = sheet.plan_region(one_cell_region(CellPosition::new(0, 0)), 4);
        let plan = plan.expect("interaction chunk is requested offscreen");
        assert!(plan.keys.contains(&key));
    }

    #[test]
    fn stale_view_completion_is_merged_but_not_allowed_to_replace_dirty_data() {
        let position = CellPosition::new(0, 0);
        let local = LocalCellPosition::new(0, 0);
        let key = ChunkKey::new(0, 0);
        let mut sheet = VirtualSheet::opening(config(1024 * 1024));
        sheet.install_opened(None, [key]).expect("opens");
        let (_, plan) = sheet.plan_region(one_cell_region(position), 10);
        let plan = plan.expect("load planned");
        sheet.complete_load(
            plan.request_id,
            9,
            [LoadedChunk {
                key,
                data: Some(decoded(local, "persisted")),
            }],
        );
        assert_eq!(
            sheet.cell(position),
            Some(&text("persisted")),
            "older view epochs still contain valid workbook data"
        );

        sheet
            .commit_input(position, "newer")
            .expect("resident edit");
        sheet.complete_load(
            plan.request_id,
            8,
            [LoadedChunk {
                key,
                data: Some(decoded(local, "stale")),
            }],
        );
        assert_eq!(sheet.cell(position), Some(&text("newer")));
    }

    #[test]
    fn navigating_away_unpins_and_evicts_a_stale_completion_normally() {
        let position = CellPosition::new(5_000_000, 70);
        let (key, local) = address(position);
        let mut sheet = VirtualSheet::opening(config(0));
        sheet.install_opened(None, [key]).expect("opens");
        let (_, plan) = sheet.plan_region(one_cell_region(position), 10);
        let plan = plan.expect("distant load");

        let _ = sheet.plan_region(one_cell_region(CellPosition::new(0, 0)), 11);
        sheet.complete_load(
            plan.request_id,
            plan.view_epoch,
            [LoadedChunk {
                key,
                data: Some(decoded(local, "stale but valid")),
            }],
        );

        assert!(sheet.cache.peek(&key).is_none());
        assert!(sheet.directory.contains(&key));
        assert_eq!(sheet.cache_stats().evictions, 1);
        assert!(matches!(
            sheet.availability(position),
            CellAvailability::Loading(found) if found == key
        ));
    }

    #[test]
    fn visible_keys_remain_pinned_while_clean_offscreen_keys_evict() {
        let mut first = DecodedChunk::default();
        let _ = first.set_cell(LocalCellPosition::new(0, 0), text("first"));
        let bytes = first.estimated_decoded_bytes();
        let mut sheet = VirtualSheet::new(config(bytes));
        let first_key = ChunkKey::new(0, 0);
        let second_key = ChunkKey::new(1, 0);
        sheet.directory.set_summary(first_key, known(first_key));
        sheet.directory.set_summary(second_key, known(second_key));
        sheet.insert_clean_entry_arc(first_key, Arc::new(first));
        let _ = sheet.plan_region(one_cell_region(CellPosition::new(0, 0)), 1);
        sheet.insert_clean_entry_arc(second_key, decoded(LocalCellPosition::new(0, 0), "second"));
        sheet.maintain_cache();

        assert!(sheet.cache.peek(&first_key).is_some());
        assert!(sheet.cache.peek(&second_key).is_none());
        let stats = sheet.cache_stats();
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.evictions, 1);
        assert!(stats.resident_bytes <= bytes);
    }

    #[test]
    fn all_pinned_and_oversized_cache_maintenance_terminates_over_budget() {
        let mut sheet = VirtualSheet::new(config(0));
        for key in [ChunkKey::new(0, 0), ChunkKey::new(0, 1)] {
            sheet.directory.set_summary(key, known(key));
            sheet.insert_clean_entry_arc(key, decoded(LocalCellPosition::new(0, 0), "oversized"));
        }
        let region = CellRegion::new(0, 1, 0, 65).expect("two column chunks");
        let _ = sheet.plan_region(region, 1);
        sheet.maintain_cache();
        let stats = sheet.cache_stats();
        assert_eq!(stats.resident_chunks, 2);
        assert!(stats.resident_bytes > 0);
    }

    #[test]
    fn interaction_pin_survives_viewport_changes_until_explicit_release() {
        let position = CellPosition::new(0, 0);
        let key = ChunkKey::new(0, 0);
        let mut sheet = VirtualSheet::new(config(0));
        sheet.directory.set_summary(key, known(key));
        sheet.insert_clean_entry_arc(key, decoded(LocalCellPosition::new(0, 0), "being edited"));
        sheet.pin_cell(position).expect("valid pin");
        let _ = sheet.plan_region(one_cell_region(CellPosition::new(5_000_000, 0)), 2);
        assert!(sheet.cache.peek(&key).is_some());

        sheet.unpin_cell(position);
        assert!(sheet.cache.peek(&key).is_none());
    }

    #[test]
    fn dirty_entry_is_not_evicted_until_exact_write_acknowledgement() {
        let position = CellPosition::new(0, 0);
        let mut sheet = VirtualSheet::new(config(0));
        sheet
            .commit_input(position, "dirty")
            .expect("edit succeeds");
        assert_eq!(sheet.cache_stats().dirty_chunks, 1);
        assert_eq!(sheet.cache_stats().resident_chunks, 1);

        let plan = sheet.take_writeback_plan().expect("dirty write planned");
        sheet.acknowledge_write(plan.request_id);
        let stats = sheet.cache_stats();
        assert_eq!(stats.dirty_chunks, 0);
        assert_eq!(stats.resident_chunks, 0);
        assert!(matches!(
            sheet.availability(position),
            CellAvailability::Loading(_)
        ));
    }

    #[test]
    fn stale_write_acknowledgement_never_cleans_newer_generation() {
        let position = CellPosition::new(0, 0);
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        let first = sheet.commit_input(position, "one").expect("first edit");
        let first_plan = sheet.take_writeback_plan().expect("first write");
        let second = sheet.commit_input(position, "two").expect("second edit");
        assert!(second.generation > first.generation);

        sheet.acknowledge_write(first_plan.request_id);
        assert!(sheet.has_pending_writeback());
        assert_eq!(sheet.cache_stats().dirty_chunks, 1);
        let second_plan = sheet.take_writeback_plan().expect("newer write remains");
        assert_eq!(second_plan.chunks[0].generation, second.generation);
        sheet.acknowledge_write(second_plan.request_id);
        assert!(!sheet.has_pending_writeback());
    }

    #[test]
    fn stale_metadata_acknowledgement_keeps_newer_metadata_dirty() {
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        sheet.set_row_height(1, 30.0).expect("first metadata edit");
        let first = sheet.take_writeback_plan().expect("metadata write");
        assert_eq!(
            first.metadata.as_ref().map(|metadata| metadata.generation),
            Some(1)
        );
        sheet.set_row_height(2, 31.0).expect("newer metadata edit");

        sheet.acknowledge_write(first.request_id);
        let second = sheet
            .take_writeback_plan()
            .expect("newer metadata stays dirty");
        assert_eq!(
            second.metadata.as_ref().map(|metadata| metadata.generation),
            Some(2)
        );
    }

    #[test]
    fn failed_write_releases_in_flight_markers_but_preserves_dirty_state() {
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        sheet
            .commit_input(CellPosition::new(0, 0), "retry")
            .expect("edit");
        let failed = sheet.take_writeback_plan().expect("first attempt");
        sheet.fail_write(failed.request_id);
        assert_eq!(sheet.cache_stats().dirty_chunks, 1);
        assert_eq!(sheet.cache_stats().in_flight_writes, 0);
        assert!(sheet.take_writeback_plan().is_some());
    }

    #[test]
    fn clearing_last_cell_deletes_directory_and_decoded_entry_after_ack() {
        let position = CellPosition::new(5_000_000, 0);
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        let inserted = sheet.commit_input(position, "value").expect("insert");
        let write = sheet.take_writeback_plan().expect("insert write");
        sheet.acknowledge_write(write.request_id);
        assert!(sheet.directory.contains(&inserted.chunk_key));

        sheet.commit_input(position, "").expect("clear");
        let deletion = sheet.take_writeback_plan().expect("deletion write");
        assert!(deletion.chunks[0].data.is_empty());
        sheet.acknowledge_write(deletion.request_id);
        assert!(!sheet.directory.contains(&inserted.chunk_key));
        assert_eq!(sheet.cache_stats().resident_chunks, 0);
        assert_eq!(sheet.populated_cell_count(), 0);
    }

    #[test]
    fn open_snapshot_reconstructs_restore_point_dimensions_and_directory() {
        let mut source = VirtualSheet::new(config(1024 * 1024));
        source.set_restore_point(CellPosition::new(5_000_000, 70));
        source.set_row_height(5_000_000, 31.0).expect("row size");
        source.set_column_width(70, 155.0).expect("column size");
        let mutation = source
            .commit_input(CellPosition::new(5_000_000, 70), "persisted")
            .expect("cell");
        let snapshot = source.metadata_snapshot();

        let mut reopened = VirtualSheet::opening(config(1024 * 1024));
        reopened
            .install_opened(Some(snapshot), [mutation.chunk_key])
            .expect("metadata validates");
        assert_eq!(reopened.restore_point(), CellPosition::new(5_000_000, 70));
        assert_eq!(reopened.row_height(5_000_000), 31.0);
        assert_eq!(reopened.column_width(70), 155.0);
        assert_eq!(reopened.populated_cell_count(), 1);
        assert!(matches!(
            reopened.availability(CellPosition::new(5_000_000, 70)),
            CellAvailability::Loading(key) if key == mutation.chunk_key
        ));
    }

    #[test]
    fn moving_the_restore_point_never_schedules_a_write() {
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        let before = sheet.revision();
        for row in 0..100 {
            sheet.set_restore_point(CellPosition::new(row, 3));
        }
        assert_eq!(sheet.revision(), before);
        assert!(!sheet.has_pending_writeback());
        assert!(sheet.take_writeback_plan().is_none());
    }

    #[test]
    fn restore_point_rides_along_with_the_next_metadata_write() {
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        sheet.set_restore_point(CellPosition::new(9, 4));
        sheet.set_column_width(4, 150.0).expect("width");
        let plan = sheet.take_writeback_plan().expect("metadata write");
        assert_eq!(
            plan.metadata.map(|metadata| metadata.active_cell),
            Some(CellPosition::new(9, 4))
        );
    }

    #[test]
    fn closing_persists_a_moved_restore_point_exactly_once() {
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        sheet.set_restore_point(CellPosition::new(40, 2));
        sheet.begin_closing().expect("closing starts");
        let plan = sheet
            .take_writeback_plan()
            .expect("close writes view state");
        assert_eq!(
            plan.metadata.map(|metadata| metadata.active_cell),
            Some(CellPosition::new(40, 2))
        );
        sheet.acknowledge_write(plan.request_id);
        assert!(!sheet.has_pending_writeback());

        let mut unchanged = VirtualSheet::new(config(1024 * 1024));
        unchanged.begin_closing().expect("closing starts");
        assert!(unchanged.take_writeback_plan().is_none());
    }

    #[test]
    fn revision_counts_document_mutations_only() {
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        let start = sheet.revision();
        sheet
            .commit_input(CellPosition::new(0, 0), "a")
            .expect("edit");
        let after_edit = sheet.revision();
        assert!(after_edit > start);
        sheet
            .commit_input(CellPosition::new(7, 7), "")
            .expect("no-op clear");
        assert_eq!(sheet.revision(), after_edit);
        sheet.set_row_height(3, 40.0).expect("height");
        assert!(sheet.revision() > after_edit);
    }

    #[test]
    fn interaction_pins_are_reference_counted() {
        let position = CellPosition::new(0, 0);
        let key = ChunkKey::new(0, 0);
        let mut sheet = VirtualSheet::new(config(0));
        sheet.directory.set_summary(key, known(key));
        sheet.insert_clean_entry_arc(key, decoded(LocalCellPosition::new(0, 0), "shared"));
        sheet.pin_cell(position).expect("editor pin");
        sheet.pin_cell(position).expect("pending action pin");
        let _ = sheet.plan_region(one_cell_region(CellPosition::new(5_000_000, 0)), 2);

        sheet.unpin_cell(position);
        assert!(sheet.cache.peek(&key).is_some(), "one pin is still held");
        sheet.unpin_cell(position);
        assert!(sheet.cache.peek(&key).is_none());
    }

    #[test]
    fn unreadable_chunk_is_quarantined_instead_of_treated_as_empty() {
        let position = CellPosition::new(5_000_000, 0);
        let key = address(position).0;
        let mut sheet = VirtualSheet::opening(config(1024 * 1024));
        sheet.install_opened(None, [key]).expect("opens");
        let (_, plan) = sheet.plan_region(one_cell_region(position), 1);
        let plan = plan.expect("load planned");

        sheet.mark_unreadable([key]);
        sheet.complete_load(plan.request_id, plan.view_epoch, []);

        assert_eq!(sheet.unreadable_chunk_count(), 1);
        assert!(matches!(
            sheet.availability(position),
            CellAvailability::Unreadable(found) if found == key
        ));
        assert!(matches!(
            sheet.commit_input(position, "would overwrite"),
            Err(SheetError::ChunkUnreadable(found)) if found == key
        ));
        let (stats, again) = sheet.plan_region(one_cell_region(position), 2);
        assert!(again.is_none(), "an unreadable chunk is never re-requested");
        assert!(!stats.ready);
        assert!(sheet.take_writeback_plan().is_none());
    }

    #[test]
    fn failed_batch_waits_for_an_explicit_retry() {
        let position = CellPosition::new(0, 0);
        let key = ChunkKey::new(0, 0);
        let mut sheet = VirtualSheet::opening(config(1024 * 1024));
        sheet.install_opened(None, [key]).expect("opens");
        let (_, plan) = sheet.plan_region(one_cell_region(position), 1);
        sheet.fail_load(plan.expect("load planned").request_id);

        let (_, deferred) = sheet.plan_region(one_cell_region(position), 1);
        assert!(deferred.is_none(), "no hot retry loop after a failure");
        assert!(sheet.has_deferred_loads());

        sheet.retry_deferred_loads();
        let (_, retried) = sheet.plan_region(one_cell_region(position), 1);
        assert_eq!(retried.expect("retry planned").keys, vec![key]);
    }

    #[test]
    fn batch_changes_apply_all_or_nothing() {
        let ready = CellPosition::new(0, 0);
        let loading = CellPosition::new(5_000_000, 0);
        let loading_key = address(loading).0;
        let mut sheet = VirtualSheet::opening(config(1024 * 1024));
        sheet.install_opened(None, [loading_key]).expect("opens");
        let changes = vec![
            CellChange::set(ready, text("one")),
            CellChange::set(loading, text("two")),
        ];

        assert_eq!(
            sheet.keys_requiring_load(
                changes
                    .iter()
                    .filter_map(|change| sheet.chunk_key_of(change.position))
            ),
            vec![loading_key]
        );
        assert!(matches!(
            sheet.apply_changes(&changes),
            Err(SheetError::ChunkNotReady(found)) if found == loading_key
        ));
        assert_eq!(sheet.cell(ready), None, "nothing was applied");

        let (_, plan) = sheet.plan_region(one_cell_region(loading), 1);
        sheet.complete_load(
            plan.expect("load").request_id,
            1,
            [LoadedChunk {
                key: loading_key,
                data: Some(decoded(address(loading).1, "persisted")),
            }],
        );
        let inverse = sheet.apply_changes(&changes).expect("all chunks ready");
        assert_eq!(sheet.cell(ready), Some(&text("one")));
        assert_eq!(sheet.cell(loading), Some(&text("two")));
        assert_eq!(
            inverse,
            vec![
                CellChange::set(loading, text("persisted")),
                CellChange::clear(ready),
            ]
        );
        sheet.apply_changes(&inverse).expect("inverse applies");
        assert_eq!(sheet.cell(ready), None);
        assert_eq!(sheet.cell(loading), Some(&text("persisted")));
    }

    #[test]
    fn region_scan_finds_populated_cells_in_allocated_chunks_only() {
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        for position in [
            CellPosition::new(1, 1),
            CellPosition::new(4_100, 1),
            CellPosition::new(9_000_000, 9_000_000),
        ] {
            sheet.commit_input(position, "x").expect("edit");
        }
        let region = CellRegion::new(0, 5_000, 0, u64::MAX).expect("tall wide region");
        assert_eq!(
            sheet.allocated_chunks_in(region),
            vec![ChunkKey::new(0, 0), ChunkKey::new(1, 0)]
        );
        assert_eq!(
            sheet.populated_cells_in(region).expect("resident"),
            vec![CellPosition::new(1, 1), CellPosition::new(4_100, 1)]
        );
    }

    #[test]
    fn writeback_state_distinguishes_submittable_from_blocked_generations() {
        let position = CellPosition::new(0, 0);
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        assert!(!sheet.has_submittable_writeback());
        assert!(!sheet.has_unsubmitted_writeback());

        sheet.commit_input(position, "one").expect("edit");
        assert!(sheet.has_submittable_writeback());
        let first = sheet.take_writeback_plan().expect("write");
        assert!(!sheet.has_submittable_writeback());
        assert!(!sheet.has_unsubmitted_writeback());

        sheet.commit_input(position, "two").expect("newer edit");
        assert!(
            !sheet.has_submittable_writeback(),
            "the chunk and metadata already have writes in flight"
        );
        assert!(sheet.has_unsubmitted_writeback());

        sheet.acknowledge_write(first.request_id);
        assert!(sheet.has_submittable_writeback());
    }

    #[test]
    fn closing_rejects_edits_and_cancel_restores_dirty_state() {
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        let first_flush = sheet.request_flush().expect("flush id");
        let second_flush = sheet.request_flush().expect("flush id");
        assert!(second_flush > first_flush);
        sheet.begin_closing().expect("closing starts");
        assert!(matches!(
            sheet.commit_input(CellPosition::new(0, 0), "late edit"),
            Err(SheetError::WorkbookClosing)
        ));
        sheet.cancel_closing();
        sheet
            .commit_input(CellPosition::new(0, 0), "allowed again")
            .expect("close cancellation restores edits");
    }

    #[test]
    fn flush_failure_restores_acknowledged_close_snapshots_for_retry() {
        let position = CellPosition::new(5_000_000, 70);
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        sheet.commit_input(position, "temporary").expect("insert");
        let initial = sheet.take_writeback_plan().expect("initial write");
        sheet.acknowledge_write(initial.request_id);
        sheet.commit_input(position, "").expect("dirty deletion");

        sheet.begin_closing().expect("close checkpoint");
        let deletion = sheet.take_writeback_plan().expect("close write");
        assert!(deletion.chunks[0].data.is_empty());
        sheet.acknowledge_write(deletion.request_id);
        assert!(!sheet.has_pending_writeback());

        sheet.restore_after_flush_failure();
        assert!(sheet.has_pending_writeback());
        let retry = sheet
            .take_writeback_plan()
            .expect("retry after flush failure");
        assert_eq!(retry.chunks.len(), 1);
        assert!(retry.chunks[0].data.is_empty());
        assert!(retry.metadata.is_some());
    }

    fn clean_sheet_with(cells: &[(u64, u64, &str)]) -> VirtualSheet {
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        for (row, column, value) in cells {
            sheet
                .commit_input(CellPosition::new(*row, *column), value)
                .expect("edit");
        }
        while let Some(plan) = sheet.take_writeback_plan() {
            sheet.acknowledge_write(plan.request_id);
        }
        sheet
    }

    fn at(row: u64, column: u64) -> CellPosition {
        CellPosition::new(row, column)
    }

    #[test]
    fn inserting_rows_shifts_cells_and_sizes_without_rewriting_chunks() {
        let mut sheet = clean_sheet_with(&[(0, 0, "a"), (9, 0, "b")]);
        sheet.set_row_height(9, 40.0).expect("height");
        while let Some(plan) = sheet.take_writeback_plan() {
            sheet.acknowledge_write(plan.request_id);
        }

        let edit = sheet
            .insert(DimensionAxis::Row, 5, 3)
            .expect("valid insert")
            .expect("rows above content move");
        assert_eq!(edit.axis, DimensionAxis::Row);
        assert_eq!(sheet.cell(at(0, 0)), Some(&text("a")));
        assert_eq!(sheet.cell(at(9, 0)), None);
        assert_eq!(sheet.cell(at(12, 0)), Some(&text("b")));
        assert_eq!(sheet.row_height(12), 40.0);
        assert_eq!(sheet.row_height(9), crate::DEFAULT_ROW_HEIGHT);

        let plan = sheet.take_writeback_plan().expect("the new map is saved");
        assert!(plan.chunks.is_empty(), "no chunk is rewritten");
        assert!(plan.metadata.is_some());
    }

    #[test]
    fn inserting_past_the_content_changes_nothing() {
        let mut sheet = clean_sheet_with(&[(0, 0, "a"), (3, 2, "b")]);
        let revision = sheet.revision();
        assert_eq!(sheet.insert(DimensionAxis::Row, 4, 10), Ok(None));
        assert_eq!(sheet.insert(DimensionAxis::Column, 3, 1), Ok(None));
        assert_eq!(sheet.revision(), revision);
        assert!(sheet.take_writeback_plan().is_none());
    }

    #[test]
    fn an_insert_that_would_push_content_off_the_sheet_is_refused() {
        let mut sheet = clean_sheet_with(&[(SHEET_ROWS - 2, 0, "edge")]);
        assert!(matches!(
            sheet.insert(DimensionAxis::Row, 0, 5),
            Err(SheetError::ContentWouldLeaveSheet {
                axis: DimensionAxis::Row
            })
        ));
        assert_eq!(sheet.cell(at(SHEET_ROWS - 2, 0)), Some(&text("edge")));
    }

    #[test]
    fn deleting_rows_hides_cells_and_clamps_to_the_content() {
        let mut sheet = clean_sheet_with(&[(0, 0, "a"), (2, 0, "c"), (4, 0, "e")]);
        let edit = sheet
            .delete(DimensionAxis::Row, 2, 2)
            .expect("valid delete")
            .expect("content moves up");
        assert_eq!(edit.detached, [IdRange::new(2, 2)]);
        assert_eq!(sheet.cell(at(2, 0)), Some(&text("e")));
        assert_eq!(sheet.cell(at(4, 0)), None);

        let edit = sheet
            .delete(DimensionAxis::Row, 1, 1_000_000)
            .expect("valid delete")
            .expect("content moves up");
        assert_eq!(edit.detached, [IdRange::new(1, 1), IdRange::new(4, 1)]);
        assert_eq!(sheet.cell(at(0, 0)), Some(&text("a")));
        assert_eq!(sheet.content_end(DimensionAxis::Row), 1);
        assert_eq!(sheet.delete(DimensionAxis::Row, 5, 3), Ok(None));
    }

    #[test]
    fn undoing_a_delete_restores_hidden_cells_and_cancels_reclamation() {
        let mut sheet = clean_sheet_with(&[(0, 0, "a"), (1, 0, "b"), (2, 0, "c")]);
        let edit = sheet
            .delete(DimensionAxis::Row, 1, 1)
            .expect("delete")
            .expect("moves");
        assert_eq!(sheet.cell(at(1, 0)), Some(&text("c")));
        sheet.apply_axis(DimensionAxis::Row, &edit.before, &[]);
        assert_eq!(sheet.cell(at(1, 0)), Some(&text("b")));
        sheet.release_detached(DimensionAxis::Row, &edit.detached);
        assert_eq!(sheet.reclaim_step(), ReclaimStep::Idle);

        sheet.apply_axis(DimensionAxis::Row, &edit.after, &edit.detached);
        assert_eq!(sheet.cell(at(1, 0)), Some(&text("c")));
    }

    #[test]
    fn columns_shift_like_rows() {
        let mut sheet = clean_sheet_with(&[(1, 1, "x")]);
        sheet.set_column_width(1, 150.0).expect("width");
        let _ = sheet
            .insert(DimensionAxis::Column, 0, 2)
            .expect("insert")
            .expect("moves");
        assert_eq!(sheet.cell(at(1, 3)), Some(&text("x")));
        assert_eq!(sheet.column_width(3), 150.0);
        assert_eq!(sheet.content_end(DimensionAxis::Column), 4);
    }

    #[test]
    fn released_detached_rows_are_reclaimed_one_chunk_at_a_time() {
        let mut sheet = clean_sheet_with(&[(1, 0, "x"), (2, 0, "y"), (4, 1, "keep")]);
        let edit = sheet
            .delete(DimensionAxis::Row, 1, 2)
            .expect("delete")
            .expect("moves");
        assert_eq!(sheet.populated_cell_count(), 3);
        assert_eq!(sheet.reclaim_step(), ReclaimStep::Idle, "pinned by undo");

        sheet.release_detached(DimensionAxis::Row, &edit.detached);
        assert_eq!(sheet.reclaim_step(), ReclaimStep::Progress);
        assert_eq!(sheet.populated_cell_count(), 1);
        assert_eq!(sheet.cell(at(2, 1)), Some(&text("keep")));
        assert_eq!(sheet.reclaim_step(), ReclaimStep::Idle);
        let plan = sheet
            .take_writeback_plan()
            .expect("reclaimed chunk is saved");
        assert_eq!(plan.chunks.len(), 1);
        assert!(
            plan.metadata
                .expect("detached list changed")
                .detached_rows
                .is_empty()
        );
    }

    #[test]
    fn reclamation_waits_for_unloaded_chunks() {
        let position = at(5_000_000, 0);
        let (key, local) = address(position);
        let mut sheet = VirtualSheet::opening(config(1024 * 1024));
        let mut metadata = VirtualSheet::new(config(0)).metadata_snapshot();
        metadata.detached_rows = vec![IdRange::new(position.row, 1)];
        metadata.row_layout = {
            let mut map = crate::AxisMap::identity(SHEET_ROWS);
            let _ = map.delete(position.row, 1).expect("delete");
            map.layout()
        };
        sheet.install_opened(Some(metadata), [key]).expect("opens");

        assert_eq!(sheet.reclaim_step(), ReclaimStep::Waiting(key));
        let (_, plan) = sheet.plan_region(one_cell_region(at(0, 0)), 1);
        let plan = plan.expect("the reclaimer's chunk is requested");
        assert!(plan.keys.contains(&key));
        sheet.complete_load(
            plan.request_id,
            1,
            [LoadedChunk {
                key,
                data: Some(decoded(local, "detached")),
            }],
        );
        assert_eq!(sheet.reclaim_step(), ReclaimStep::Progress);
        assert_eq!(sheet.reclaim_step(), ReclaimStep::Idle);
        assert!(sheet.has_pending_writeback());
    }

    #[test]
    fn content_end_uses_chunk_summaries_through_the_maps() {
        let mut sheet = clean_sheet_with(&[(100, 3, "far")]);
        assert_eq!(sheet.content_end(DimensionAxis::Row), 101);
        assert_eq!(sheet.content_end(DimensionAxis::Column), 4);
        let _ = sheet
            .delete(DimensionAxis::Row, 100, 1)
            .expect("delete")
            .expect("moves");
        assert_eq!(sheet.content_end(DimensionAxis::Row), 0);
    }

    #[test]
    fn unknown_chunk_summaries_start_conservative_and_become_exact() {
        let (key, _) = address(at(0, 0));
        let mut sheet = VirtualSheet::opening(config(1024 * 1024));
        sheet.install_opened(None, [key]).expect("opens");
        assert_eq!(sheet.content_end(DimensionAxis::Row), 4096);
        sheet.install_chunk_summaries([(key, ChunkSummary::single(LocalCellPosition::new(2, 1)))]);
        assert_eq!(sheet.content_end(DimensionAxis::Row), 3);
        assert_eq!(sheet.content_end(DimensionAxis::Column), 2);
    }

    #[test]
    fn restructured_maps_survive_a_reopen() {
        let mut sheet = clean_sheet_with(&[(9, 0, "b")]);
        let _ = sheet
            .insert(DimensionAxis::Row, 0, 5)
            .expect("insert")
            .expect("moves");
        let snapshot = sheet.metadata_snapshot();
        let (key, local) = address(at(9, 0));

        let mut reopened = VirtualSheet::opening(config(1024 * 1024));
        reopened
            .install_opened(Some(snapshot), [key])
            .expect("valid metadata");
        assert!(matches!(
            reopened.availability(at(14, 0)),
            CellAvailability::Loading(found) if found == key
        ));
        let (_, plan) = reopened.plan_region(one_cell_region(at(14, 0)), 1);
        reopened.complete_load(
            plan.expect("load").request_id,
            1,
            [LoadedChunk {
                key,
                data: Some(decoded(local, "b")),
            }],
        );
        assert_eq!(reopened.cell(at(14, 0)), Some(&text("b")));
    }

    #[test]
    fn a_fully_resident_sheet_stays_sparse_across_distant_chunks() {
        let mut sheet = VirtualSheet::new(config(usize::MAX));
        let a1 = CellPosition::new(0, 0);
        let distant = CellPosition::new(5_000_000, 0);
        sheet.commit_input(a1, "A1").expect("edit");
        sheet.commit_input(distant, "5000000").expect("edit");
        assert_eq!(sheet.populated_cell_count(), 2);
        assert_eq!(sheet.directory().len(), 2);
        assert!(sheet.cell(CellPosition::new(2_500_000, 0)).is_none());
        sheet.commit_input(a1, "").expect("clear");
        // An emptied chunk leaves the directory once its deletion is written.
        write_all(&mut sheet);
        assert_eq!(sheet.populated_cell_count(), 1);
        assert_eq!(sheet.directory().len(), 1);
        assert_eq!(sheet.cache_stats().resident_chunks, 1);
    }

    #[test]
    fn sizes_reach_the_sheet_edge_and_are_validated() {
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        let last_column = crate::SHEET_COLUMNS - 1;
        sheet.set_row_height(5_000_000, 33.0).expect("valid height");
        sheet
            .set_column_width(last_column, 144.0)
            .expect("valid width");
        assert_eq!(sheet.row_height(5_000_000), 33.0);
        assert_eq!(sheet.column_width(last_column), 144.0);
        assert!(sheet.set_column_width(last_column + 1, 144.0).is_err());
        assert!(sheet.set_row_height(1, f32::NAN).is_err());
    }

    // ----- Screen helpers -----------------------------------------------

    #[test]
    fn ids_sizes_and_view_chunks_for_the_screen() {
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        sheet.commit_input(at(5, 1), "x").expect("edit");
        let id = sheet.cell_id(at(5, 1)).expect("mapped");
        let row_id = id.row;
        assert!(
            sheet
                .set_size(DimensionAxis::Row, row_id, 40.0)
                .expect("valid")
        );
        let _ = sheet
            .insert(DimensionAxis::Row, 0, 2)
            .expect("insert")
            .expect("moves");
        assert_eq!(sheet.position_of(id), Some(at(7, 1)));
        assert_eq!(sheet.row_height(7), 40.0, "the size followed its row");
        let _ = sheet.delete(DimensionAxis::Row, 7, 1).expect("delete");
        assert_eq!(sheet.position_of(id), None, "deleted");
        assert!(
            !sheet
                .set_size(DimensionAxis::Row, row_id, 50.0)
                .expect("valid"),
            "deleted rows keep their size"
        );

        let region = CellRegion::new(0, 10, 0, 3).expect("region");
        let keys = sheet.view_keys(region, 1, 100);
        assert!(keys.contains(&ChunkKey::new(0, 0)));
        assert!(keys.contains(&ChunkKey::new(1, 1)), "the margin");
        let mut unique = keys.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), keys.len());
        assert_eq!(sheet.view_keys(region, 1, 2).len(), 2, "capped");

        assert!(matches!(
            sheet.view_chunk(ChunkKey::new(0, 0)),
            Some(crate::ViewChunk::Data(_))
        ));
        assert_eq!(
            sheet.view_chunk(ChunkKey::new(9, 9)),
            Some(crate::ViewChunk::Empty)
        );
    }

    // ----- Aggregates ---------------------------------------------------

    fn number(sheet: &mut VirtualSheet, row: u64, column: u64, value: f64) {
        sheet
            .set_cell(at(row, column), Cell::new(CellValue::Number(value)))
            .expect("edit");
    }

    fn write_all(sheet: &mut VirtualSheet) {
        while let Some(plan) = sheet.take_writeback_plan() {
            sheet.acknowledge_write(plan.request_id);
        }
    }

    #[test]
    fn aggregates_over_unloaded_chunks_read_only_stored_totals() {
        let mut sheet = VirtualSheet::new(config(0));
        let mut expected = 0.0;
        for row in (0..5 * 4096).step_by(1000) {
            number(&mut sheet, row, 0, row as f64);
            expected += row as f64;
        }
        number(&mut sheet, 10, 1, 1_000_000.0);
        write_all(&mut sheet);
        assert_eq!(
            sheet.cache_stats().resident_chunks,
            0,
            "everything was evicted"
        );

        let region = CellRegion::new(0, 5 * 4096, 0, 1).expect("column A");
        let aggregate = sheet.aggregate(region);
        assert!(aggregate.missing.is_empty(), "{:?}", aggregate.missing);
        assert_eq!(aggregate.totals.sum, expected);
        assert_eq!(aggregate.totals.numbers, 21);
        assert_eq!(aggregate.totals.min, Some(0.0));
        assert_eq!(aggregate.totals.max, Some(20_000.0));
        assert_eq!(sheet.cache_stats().in_flight_reads, 0, "nothing was loaded");
    }

    #[test]
    fn reopened_sheets_aggregate_from_installed_totals() {
        let mut data = DecodedChunk::default();
        for row in [2_u32, 7] {
            let _ = data.set_cell(
                LocalCellPosition::new(row, 0),
                Cell::new(CellValue::Number(f64::from(row))),
            );
        }
        let summary = data.summary().expect("cells");
        let key = ChunkKey::new(0, 0);
        let region = CellRegion::new(0, 4096, 0, 1).expect("first chunk of A");
        let reopen = |totals: crate::ChunkTotals| {
            let mut sheet = VirtualSheet::opening(config(1024 * 1024));
            sheet.install_opened(None, [key]).expect("opens");
            sheet.install_chunk_summaries([(key, summary)]);
            sheet.install_chunk_totals([(key, totals)]);
            sheet.aggregate(region)
        };

        let stored = reopen(crate::ChunkTotals::of(&data));
        assert!(stored.is_complete());
        assert_eq!((stored.totals.cells, stored.totals.sum), (2, 9.0));

        let mut other = DecodedChunk::default();
        let _ = other.set_cell(
            LocalCellPosition::new(0, 0),
            Cell::new(CellValue::Number(1.0)),
        );
        let disagreeing = reopen(crate::ChunkTotals::of(&other));
        assert_eq!(disagreeing.missing, [key], "bad totals are not trusted");
    }

    #[test]
    fn edge_chunks_that_are_only_partly_covered_must_be_loaded() {
        let mut sheet = VirtualSheet::new(config(0));
        number(&mut sheet, 0, 0, 1.0);
        number(&mut sheet, 100, 0, 2.0);
        write_all(&mut sheet);
        let key = address(at(0, 0)).0;

        let region = CellRegion::new(50, 200, 0, 1).expect("rows 51 to 200");
        let aggregate = sheet.aggregate(region);
        assert_eq!(aggregate.missing, [key]);
        assert!(aggregate.scanned.is_empty());

        sheet.pin_chunk(key);
        let (_, plan) = sheet.plan_region(one_cell_region(at(9_000_000, 0)), 1);
        let mut data = DecodedChunk::default();
        let _ = data.set_cell(
            LocalCellPosition::new(0, 0),
            Cell::new(CellValue::Number(1.0)),
        );
        let _ = data.set_cell(
            LocalCellPosition::new(100, 0),
            Cell::new(CellValue::Number(2.0)),
        );
        sheet.complete_load(
            plan.expect("pinned chunk loads").request_id,
            1,
            [LoadedChunk {
                key,
                data: Some(Arc::new(data)),
            }],
        );
        let aggregate = sheet.aggregate(region);
        assert!(aggregate.missing.is_empty());
        assert_eq!(aggregate.totals.sum, 2.0);
        assert_eq!(aggregate.totals.cells, 1);
    }

    #[test]
    fn dirty_chunks_are_scanned_instead_of_trusting_old_totals() {
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        number(&mut sheet, 0, 0, 1.0);
        write_all(&mut sheet);
        number(&mut sheet, 1, 0, 10.0);
        sheet.commit_input(at(2, 0), "TRUE").expect("edit");
        let aggregate = sheet.aggregate(CellRegion::new(0, 10, 0, 1).expect("valid"));
        assert!(aggregate.missing.is_empty());
        assert_eq!(aggregate.totals.sum, 11.0);
        assert_eq!(aggregate.totals.cells, 3);
        assert_eq!(aggregate.totals.numbers, 2);
    }

    #[test]
    fn aggregates_follow_inserts_and_exclude_deleted_rows() {
        let mut sheet = VirtualSheet::new(config(1024 * 1024));
        for row in 0..10 {
            number(&mut sheet, row, 0, row as f64);
        }
        write_all(&mut sheet);
        let _ = sheet
            .delete(DimensionAxis::Row, 2, 3)
            .expect("delete")
            .expect("moves");
        let _ = sheet
            .insert(DimensionAxis::Row, 0, 4)
            .expect("insert")
            .expect("moves");
        let everything = sheet.aggregate(CellRegion::new(0, 100, 0, 1).expect("valid"));
        assert!(everything.missing.is_empty());
        assert_eq!(everything.totals.sum, 45.0 - 2.0 - 3.0 - 4.0);
        assert_eq!(everything.totals.cells, 7);
        let first_rows = sheet.aggregate(CellRegion::new(0, 6, 0, 1).expect("valid"));
        assert_eq!(first_rows.totals.sum, 1.0, "rows 0-3 are new, then 0 and 1");
    }

    /// A cache too small to keep anything: aggregates over unloaded chunks.
    #[test]
    fn random_aggregates_match_a_brute_force_model_with_evictions() {
        run_aggregate_model(600, 0x9e37_79b9_7f4a_7c15);
    }

    /// A roomy cache: chunks stay resident after writeback, so edits leave
    /// clean-then-dirty chunks whose stored totals are stale.
    #[test]
    fn random_aggregates_match_a_brute_force_model_with_resident_chunks() {
        run_aggregate_model(1024 * 1024, 0x2545_f491_4f6c_dd1d);
    }

    /// Random edits, structure changes, writebacks and evictions on a small
    /// chunk shape; every aggregate must match a brute-force sum once the
    /// chunks it asks for are loaded.
    fn run_aggregate_model(budget: usize, seed: u64) {
        use std::collections::{BTreeMap, HashMap};

        let mut state = seed;
        let mut next = move |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        const SIZE: u64 = 24;
        let mut metadata = VirtualSheet::new(config(0)).metadata_snapshot();
        metadata.chunk_shape = ChunkShape::new(4, 4).expect("small shape");
        let mut sheet = VirtualSheet::opening(config(budget));
        sheet.install_opened(Some(metadata), []).expect("opens");
        let mut model = BTreeMap::<(u64, u64), CellValue>::new();
        let mut disk = HashMap::<ChunkKey, Arc<DecodedChunk>>::new();

        let shift = |model: &mut BTreeMap<(u64, u64), CellValue>,
                     axis: DimensionAxis,
                     at: u64,
                     count: u64,
                     insert: bool| {
            let moved = std::mem::take(model);
            for ((row, column), value) in moved {
                let index = if axis == DimensionAxis::Row {
                    row
                } else {
                    column
                };
                let index = if insert {
                    if index >= at { index + count } else { index }
                } else if index < at {
                    index
                } else if index < at + count {
                    continue;
                } else {
                    index - count
                };
                let key = if axis == DimensionAxis::Row {
                    (index, column)
                } else {
                    (row, index)
                };
                let _ = model.insert(key, value);
            }
        };

        for step in 0..3_000 {
            match next(10) {
                0..=3 => {
                    let (row, column) = (next(SIZE), next(SIZE));
                    let value = match next(4) {
                        0 => CellValue::Text(format!("t{}", next(5))),
                        1 => CellValue::Bool(next(2) == 0),
                        _ => CellValue::Number((next(200) as f64 - 100.0) / 4.0),
                    };
                    if sheet
                        .set_cell(at(row, column), Cell::new(value.clone()))
                        .is_ok()
                    {
                        let _ = model.insert((row, column), value);
                    }
                }
                4 => {
                    let (row, column) = (next(SIZE), next(SIZE));
                    if sheet.clear_cell(at(row, column)).is_ok() {
                        let _ = model.remove(&(row, column));
                    }
                }
                5 => {
                    let axis = if next(2) == 0 {
                        DimensionAxis::Row
                    } else {
                        DimensionAxis::Column
                    };
                    let (place, count) = (next(SIZE), next(3) + 1);
                    if next(2) == 0 {
                        if sheet.insert(axis, place, count).is_ok() {
                            shift(&mut model, axis, place, count, true);
                        }
                    } else if sheet.delete(axis, place, count).is_ok() {
                        shift(&mut model, axis, place, count, false);
                    }
                }
                6 | 7 => {
                    while let Some(plan) = sheet.take_writeback_plan() {
                        for snapshot in &plan.chunks {
                            if snapshot.data.is_empty() {
                                let _ = disk.remove(&snapshot.key);
                            } else {
                                let _ = disk.insert(snapshot.key, Arc::clone(&snapshot.data));
                            }
                        }
                        sheet.acknowledge_write(plan.request_id);
                    }
                }
                _ => {
                    let (top, left) = (next(SIZE * 2), next(SIZE * 2));
                    let region =
                        CellRegion::new(top, top + next(SIZE) + 1, left, left + next(SIZE) + 1)
                            .expect("valid");
                    let mut aggregate = sheet.aggregate(region);
                    let mut pinned = Vec::new();
                    for _attempt in 0..3 {
                        if aggregate.is_complete() {
                            break;
                        }
                        for key in aggregate.needed().collect::<Vec<_>>() {
                            sheet.pin_chunk(key);
                            pinned.push(key);
                        }
                        let (_, plan) = sheet.plan_region(one_cell_region(at(1_000, 1_000)), 1);
                        let plan = plan.expect("missing chunks load");
                        let loaded = plan
                            .keys
                            .iter()
                            .map(|key| LoadedChunk {
                                key: *key,
                                data: disk.get(key).cloned(),
                            })
                            .collect::<Vec<_>>();
                        sheet.complete_load(plan.request_id, 1, loaded);
                        aggregate = sheet.aggregate(region);
                    }
                    for key in pinned {
                        sheet.unpin_chunk(key);
                    }
                    assert!(aggregate.is_complete(), "step {step}: still missing");
                    let inside = model
                        .iter()
                        .filter(|((row, column), _)| region.contains(at(*row, *column)))
                        .map(|(_, value)| value)
                        .collect::<Vec<_>>();
                    let numbers = inside
                        .iter()
                        .filter_map(|value| match value {
                            CellValue::Number(number) => Some(*number),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    let totals = aggregate.totals;
                    assert_eq!(totals.cells, inside.len() as u64, "step {step}: count");
                    assert_eq!(totals.numbers, numbers.len() as u64, "step {step}: numbers");
                    assert_eq!(totals.sum, numbers.iter().sum::<f64>(), "step {step}: sum");
                    assert_eq!(
                        totals.min,
                        numbers.iter().copied().reduce(f64::min),
                        "step {step}: min"
                    );
                    assert_eq!(
                        totals.max,
                        numbers.iter().copied().reduce(f64::max),
                        "step {step}: max"
                    );
                }
            }
        }
    }
}
