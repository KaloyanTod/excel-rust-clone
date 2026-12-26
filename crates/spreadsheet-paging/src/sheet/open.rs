//! Creating a sheet and installing what storage found when the workbook opened.

use super::*;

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

    /// An empty sheet with default sizes and unchanged row and column maps.
    pub(super) fn with_open_state(cache_config: CacheConfig, open_state: OpenState) -> Self {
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
}
