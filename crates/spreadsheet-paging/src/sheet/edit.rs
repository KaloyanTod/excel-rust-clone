//! Cell edits, batches, region scans and sizes.

use super::*;

impl VirtualSheet {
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
                let Ok(id) = self.chunk_shape.global_id(key, local) else {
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

    /// Sets the height of the row shown at `row`; returns whether it changed.
    pub fn set_row_height(&mut self, row: u64, size: f32) -> Result<bool, SheetError> {
        self.ensure_open()?;
        let id = self.rows.id_of(row).ok_or(SheetError::CoordinateOverflow)?;
        let changed = self
            .dimensions
            .rows_mut()
            .set(DimensionAxis::Row, id, size)?;
        self.dimensions_changed(changed)
    }

    /// Sets the width of the column shown at `column`; returns whether it changed.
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

    /// Marks the metadata as unsaved if a size changed. Passes `changed` on.
    pub(super) fn dimensions_changed(&mut self, changed: bool) -> Result<bool, SheetError> {
        if changed {
            self.document_changed();
            self.mark_metadata_dirty()?;
        }
        Ok(changed)
    }
}
