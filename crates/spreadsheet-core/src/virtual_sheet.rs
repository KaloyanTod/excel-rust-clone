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
//!   never interpreted as empty.
//! - Coordinate math is checked or saturating and never wraps.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use lru::LruCache;

use crate::{
    Cell, CellPosition, CellRegion, CellValue, ChunkDirectory, ChunkKey, ChunkShape, DecodedChunk,
    DimensionAxis, SheetDimensions, SheetError, SheetView,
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
}

/// Cache-only availability for correctness-sensitive editing code.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CellAvailability<'a> {
    /// The chunk is known and ready; `None` is a confirmed empty cell.
    Ready(Option<&'a Cell>),
    /// Existing persisted data must be loaded before editing.
    Loading(ChunkKey),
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

/// Immutable metadata handed to persistence rather than serializing live state.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkbookMetadataSnapshot {
    /// UI-side dirty generation; codecs intentionally do not serialize it.
    pub generation: u64,
    pub chunk_shape: ChunkShape,
    pub active_cell: CellPosition,
    pub populated_cell_count: u64,
    pub default_row_height: f32,
    pub default_column_width: f32,
    pub row_height_overrides: Vec<(u64, f32)>,
    pub column_width_overrides: Vec<(u64, f32)>,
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
    interaction_pins: HashSet<ChunkKey>,
    in_flight_reads: HashMap<ChunkKey, RequestId>,
    in_flight_read_batches: HashSet<RequestId>,
    pending_writes: HashMap<RequestId, PendingWrite>,
    active_cell: CellPosition,
    dimensions: SheetDimensions,
    populated_cell_count: u64,
    metadata_generation: u64,
    persisted_metadata_generation: u64,
    metadata_write_in_flight: Option<u64>,
    close_checkpoint: Option<CloseCheckpoint>,
    open_state: OpenState,
    next_request_id: RequestId,
    next_flush_id: FlushId,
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
            interaction_pins: HashSet::new(),
            in_flight_reads: HashMap::new(),
            in_flight_read_batches: HashSet::new(),
            pending_writes: HashMap::new(),
            active_cell: CellPosition::default(),
            dimensions: SheetDimensions::default(),
            populated_cell_count: 0,
            metadata_generation: 0,
            persisted_metadata_generation: 0,
            metadata_write_in_flight: None,
            close_checkpoint: None,
            open_state,
            next_request_id: 1,
            next_flush_id: 1,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    /// Installs metadata and the key-only directory returned by storage open.
    pub fn install_opened(
        &mut self,
        metadata: Option<WorkbookMetadataSnapshot>,
        allocated_chunks: impl IntoIterator<Item = ChunkKey>,
    ) -> Result<(), SheetError> {
        let (shape, active_cell, populated_cell_count, dimensions) = match metadata {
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
        self.active_cell = active_cell;
        self.populated_cell_count = populated_cell_count;
        self.dimensions = dimensions;
        self.directory = ChunkDirectory::from_keys(allocated_chunks);
        self.cache.clear();
        self.resident_bytes = 0;
        self.pinned_keys.clear();
        self.interaction_pins.clear();
        self.in_flight_reads.clear();
        self.in_flight_read_batches.clear();
        self.pending_writes.clear();
        self.metadata_generation = 0;
        self.persisted_metadata_generation = 0;
        self.metadata_write_in_flight = None;
        self.close_checkpoint = None;
        self.open_state = OpenState::Open;
        Ok(())
    }

    #[must_use]
    pub const fn chunk_shape(&self) -> ChunkShape {
        self.chunk_shape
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

    /// Pins the chunk needed by an in-progress editor or deferred interaction.
    pub fn pin_cell(&mut self, position: CellPosition) -> Result<(), SheetError> {
        if !position.is_valid() {
            return Err(SheetError::CoordinateOverflow);
        }
        self.interaction_pins
            .insert(self.chunk_shape.address(position).0);
        Ok(())
    }

    /// Releases a non-frame pin after an interaction commits or is canceled.
    pub fn unpin_cell(&mut self, position: CellPosition) {
        if position.is_valid() {
            self.interaction_pins
                .remove(&self.chunk_shape.address(position).0);
            self.maintain_cache();
        }
    }

    /// Returns only resident or confirmed-empty data; it never submits I/O.
    #[must_use]
    pub fn availability(&self, position: CellPosition) -> CellAvailability<'_> {
        if self.open_state == OpenState::Opening {
            return CellAvailability::WorkbookOpening;
        }
        let (key, local) = self.chunk_shape.address(position);
        if let Some(entry) = self.cache.peek(&key) {
            CellAvailability::Ready(entry.data.cell(local))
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
        let (key, local) = self.chunk_shape.address(position);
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
        self.directory.insert(key);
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
        let (key, local) = self.chunk_shape.address(position);
        self.ensure_resident_for_mutation(key)?;
        let Some(entry) = self.cache.get_mut(&key) else {
            return Ok(MutationOutcome {
                previous: None,
                populated_cell_count: self.populated_cell_count,
                chunk_key: key,
                generation: 0,
            });
        };
        let previous = Arc::make_mut(&mut entry.data).clear_cell(local);
        if previous.is_none() {
            return Ok(MutationOutcome {
                previous,
                populated_cell_count: self.populated_cell_count,
                chunk_key: key,
                generation: entry.generation,
            });
        }
        entry.generation = entry
            .generation
            .checked_add(1)
            .ok_or(SheetError::CoordinateOverflow)?;
        let generation = entry.generation;
        self.populated_cell_count = self.populated_cell_count.saturating_sub(1);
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
        if input.is_empty() {
            self.clear_cell(position)
        } else {
            self.set_cell(position, Cell::new(CellValue::parse_editor_input(input)))
        }
    }

    pub fn set_active_cell(&mut self, position: CellPosition) -> Result<bool, SheetError> {
        self.ensure_open()?;
        if !position.is_valid() {
            return Err(SheetError::CoordinateOverflow);
        }
        if self.active_cell == position {
            return Ok(false);
        }
        self.active_cell = position;
        self.mark_metadata_dirty()?;
        Ok(true)
    }

    pub fn move_active_cell(&mut self, row_delta: i64, column_delta: i64) -> bool {
        if self.open_state != OpenState::Open {
            return false;
        }
        let next = CellPosition::new(
            move_axis(self.active_cell.row, row_delta),
            move_axis(self.active_cell.column, column_delta),
        );
        self.set_active_cell(next).unwrap_or(false)
    }

    pub fn set_row_height(&mut self, row: u64, size: f32) -> Result<bool, SheetError> {
        self.ensure_open()?;
        if row == u64::MAX {
            return Err(SheetError::CoordinateOverflow);
        }
        let changed = self
            .dimensions
            .rows_mut()
            .set(DimensionAxis::Row, row, size)?;
        if changed {
            self.mark_metadata_dirty()?;
        }
        Ok(changed)
    }

    pub fn set_default_row_height(&mut self, size: f32) -> Result<bool, SheetError> {
        self.ensure_open()?;
        let changed = self
            .dimensions
            .rows_mut()
            .set_default(DimensionAxis::Row, size)?;
        if changed {
            self.mark_metadata_dirty()?;
        }
        Ok(changed)
    }

    pub fn set_column_width(&mut self, column: u64, size: f32) -> Result<bool, SheetError> {
        self.ensure_open()?;
        if column == u64::MAX {
            return Err(SheetError::CoordinateOverflow);
        }
        let changed = self
            .dimensions
            .columns_mut()
            .set(DimensionAxis::Column, column, size)?;
        if changed {
            self.mark_metadata_dirty()?;
        }
        Ok(changed)
    }

    pub fn set_default_column_width(&mut self, size: f32) -> Result<bool, SheetError> {
        self.ensure_open()?;
        let changed = self
            .dimensions
            .columns_mut()
            .set_default(DimensionAxis::Column, size)?;
        if changed {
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

        let visible = chunk_bounds(self.chunk_shape, region);
        let visible_keys = collect_keys(visible, usize::MAX);
        self.pinned_keys = visible_keys.iter().copied().collect();
        let margin = u64::from(self.cache_config.prefetch_chunk_margin);
        let maximum = self.chunk_shape.maximum_key();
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

        let mut keys = self.interaction_pins.iter().copied().collect::<Vec<_>>();
        keys.sort_unstable();
        let mut seen = keys.iter().copied().collect::<HashSet<_>>();
        for key in visible_keys {
            if seen.insert(key) {
                keys.push(key);
            }
        }
        for key in collect_keys(expanded, MAX_READ_BATCH_KEYS.saturating_mul(4)) {
            if seen.insert(key) {
                keys.push(key);
            }
        }
        stats.required_chunks = self.pinned_keys.union(&self.interaction_pins).count();
        let mut requested = Vec::new();
        for key in keys {
            let required = self.pinned_keys.contains(&key) || self.interaction_pins.contains(&key);
            if self.cache.get(&key).is_some() {
                self.hits = self.hits.saturating_add(1);
                if required {
                    stats.resident_chunks += 1;
                }
            } else if !self.directory.contains(&key) {
                if required {
                    stats.confirmed_empty_chunks += 1;
                }
            } else {
                self.misses = self.misses.saturating_add(1);
                if required {
                    stats.ready = false;
                }
                if !self.in_flight_reads.contains_key(&key)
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
    pub fn complete_load(
        &mut self,
        request_id: RequestId,
        _view_epoch: u64,
        chunks: impl IntoIterator<Item = LoadedChunk>,
    ) {
        self.in_flight_read_batches.remove(&request_id);
        for loaded in chunks {
            if self.in_flight_reads.get(&loaded.key).copied() == Some(request_id) {
                self.in_flight_reads.remove(&loaded.key);
            }
            if self
                .cache
                .peek(&loaded.key)
                .is_some_and(CacheEntry::is_dirty)
            {
                continue;
            }
            match loaded.data {
                Some(data) if !data.is_empty() => {
                    self.directory.insert(loaded.key);
                    self.insert_clean_entry_arc(loaded.key, data);
                }
                Some(_) | None => {
                    self.directory.remove(&loaded.key);
                    self.remove_entry(loaded.key);
                }
            }
        }
        self.maintain_cache();
    }

    /// Clears markers for a failed read so a later frame can retry it.
    pub fn fail_load(&mut self, request_id: RequestId) {
        self.in_flight_read_batches.remove(&request_id);
        self.in_flight_reads
            .retain(|_, in_flight| *in_flight != request_id);
    }

    /// Snapshots dirty chunks and metadata, coalescing generations already sent.
    pub fn take_writeback_plan(&mut self) -> Option<WritebackPlan> {
        if self.open_state == OpenState::Opening {
            return None;
        }
        let keys = self.cache.iter().map(|(key, _)| *key).collect::<Vec<_>>();
        let mut chunks = Vec::new();
        for key in keys {
            let Some(entry) = self.cache.peek_mut(&key) else {
                continue;
            };
            if entry.is_dirty()
                && entry.write_in_flight.is_none()
                && chunks.len() < MAX_WRITE_BATCH_CHUNKS
            {
                entry.write_in_flight = Some(entry.generation);
                chunks.push(ChunkWriteSnapshot {
                    key,
                    generation: entry.generation,
                    data: Arc::clone(&entry.data),
                });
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
            if let Some(entry) = self.cache.peek_mut(&key) {
                if entry.write_in_flight == Some(generation) {
                    entry.write_in_flight = None;
                }
                entry.persisted_generation = entry.persisted_generation.max(generation);
                if entry.generation == generation {
                    if entry.data.is_empty() {
                        remove_directory = true;
                        empty_entries.push(key);
                    } else {
                        self.directory.insert(key);
                    }
                }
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
            || self.cache.iter().any(|(_, entry)| entry.is_dirty())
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
    pub fn begin_closing(&mut self) -> Result<(), SheetError> {
        self.ensure_open()?;
        let chunks = self
            .cache
            .iter()
            .filter(|(_, entry)| entry.is_dirty())
            .map(|(key, entry)| ChunkWriteSnapshot {
                key: *key,
                generation: entry.generation,
                data: Arc::clone(&entry.data),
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
                let is_empty = snapshot.data.is_empty();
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
                if is_empty {
                    self.directory.remove(&snapshot.key);
                } else {
                    self.directory.insert(snapshot.key);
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
            active_cell: self.active_cell,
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
            dirty_chunks: self
                .cache
                .iter()
                .filter(|(_, entry)| entry.is_dirty())
                .count(),
            in_flight_reads: self.in_flight_reads.len(),
            in_flight_writes: self.pending_writes.len(),
        }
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
        if self.directory.contains(&key) && self.cache.peek(&key).is_none() {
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
                || self.interaction_pins.contains(&key)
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
        let (key, local) = self.chunk_shape.address(position);
        self.cache.peek(&key)?.data.cell(local)
    }

    fn active_cell(&self) -> CellPosition {
        self.active_cell
    }

    fn row_height(&self, row: u64) -> f32 {
        self.dimensions.row_height(row)
    }

    fn column_width(&self, column: u64) -> f32 {
        self.dimensions.column_width(column)
    }
}

#[derive(Debug, Clone, Copy)]
struct ChunkBounds {
    start_row: u64,
    end_row: u64,
    start_column: u64,
    end_column: u64,
}

fn chunk_bounds(shape: ChunkShape, region: CellRegion) -> ChunkBounds {
    let first = shape
        .address(CellPosition::new(region.start_row, region.start_column))
        .0;
    let last = shape
        .address(CellPosition::new(
            region.end_row.saturating_sub(1),
            region.end_column.saturating_sub(1),
        ))
        .0;
    ChunkBounds {
        start_row: first.row_block,
        end_row: last.row_block,
        start_column: first.column_block,
        end_column: last.column_block,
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

fn move_axis(current: u64, delta: i64) -> u64 {
    if delta >= 0 {
        current.saturating_add(delta as u64).min(u64::MAX - 1)
    } else {
        current.saturating_sub(delta.unsigned_abs())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::{
        CacheConfig, Cell, CellAvailability, CellPosition, CellRegion, CellValue, ChunkKey,
        ChunkShape, DecodedChunk, LoadedChunk, LocalCellPosition, SheetError, SheetView,
        VirtualSheet,
    };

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
        let shape = ChunkShape::default();
        let key = shape.address(position).0;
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
        let key = ChunkShape::default().address(pending_position).0;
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
        let (key, local) = ChunkShape::default().address(position);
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
        sheet.directory.insert(first_key);
        sheet.directory.insert(second_key);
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
            sheet.directory.insert(key);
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
        sheet.directory.insert(key);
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
        sheet
            .set_active_cell(CellPosition::new(1, 0))
            .expect("first metadata edit");
        let first = sheet.take_writeback_plan().expect("metadata write");
        assert_eq!(
            first.metadata.as_ref().map(|metadata| metadata.generation),
            Some(1)
        );
        sheet
            .set_active_cell(CellPosition::new(2, 0))
            .expect("newer metadata edit");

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
    fn open_snapshot_reconstructs_active_cell_dimensions_and_directory() {
        let mut source = VirtualSheet::new(config(1024 * 1024));
        source
            .set_active_cell(CellPosition::new(5_000_000, 70))
            .expect("active cell");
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
        assert_eq!(reopened.active_cell(), CellPosition::new(5_000_000, 70));
        assert_eq!(reopened.row_height(5_000_000), 31.0);
        assert_eq!(reopened.column_width(70), 155.0);
        assert_eq!(reopened.populated_cell_count(), 1);
        assert!(matches!(
            reopened.availability(CellPosition::new(5_000_000, 70)),
            CellAvailability::Loading(key) if key == mutation.chunk_key
        ));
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
}
