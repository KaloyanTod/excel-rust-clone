//! [`VirtualSheet`]: one struct, its methods grouped by concern in the
//! child modules.

mod aggregate;
mod edit;
mod loading;
mod structure;
mod view;
mod writeback;

#[cfg(test)]
mod tests;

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

const MAX_READ_BATCH_KEYS: usize = 256;
const MAX_WRITE_BATCH_CHUNKS: usize = 64;
const MAX_IN_FLIGHT_READ_BATCHES: usize = 4;

#[derive(Debug, Clone)]
struct Detached {
    axis: DimensionAxis,
    range: IdRange,
    pinned: bool,
    /// Last chunk the reclaimer finished, in key order.
    cursor: Option<ChunkKey>,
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
