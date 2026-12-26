//! Inserting and deleting rows and columns, undo of both, and reclamation.

use super::*;

impl VirtualSheet {
    /// Returns one past the last visible index on `axis` holding cell data or
    /// a custom size. Derived from chunk summaries; never loads a chunk.
    #[must_use]
    pub fn content_end(&self, axis: DimensionAxis) -> u64 {
        let mut end = self
            .directory
            .iter()
            .filter_map(|(key, summary)| self.last_index_of(axis, key, summary))
            .max()
            .map_or(0, |last| last.saturating_add(1));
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

    /// Returns the last visible index a chunk's bounds reach on `axis`, or
    /// `None` if none of its cells can be visible.
    pub(super) fn last_index_of(
        &self,
        axis: DimensionAxis,
        key: &ChunkKey,
        summary: &ChunkSummary,
    ) -> Option<u64> {
        if summary.cells == 0 {
            return None;
        }
        let rows = self.row_ids(key, summary);
        let columns = self.column_ids(key, summary);
        let row = self.rows.last_visible_in(rows.0, rows.1)?;
        let column = self.columns.last_visible_in(columns.0, columns.1)?;
        Some(match axis {
            DimensionAxis::Row => row,
            DimensionAxis::Column => column,
        })
    }

    /// First and last row ID within a chunk's bounds.
    pub(super) fn row_ids(&self, key: &ChunkKey, summary: &ChunkSummary) -> (u64, u64) {
        let base = key
            .row_block
            .saturating_mul(u64::from(self.chunk_shape.rows));
        (
            base.saturating_add(u64::from(summary.first_row)),
            base.saturating_add(u64::from(summary.last_row)),
        )
    }

    /// First and last column ID within a chunk's bounds.
    pub(super) fn column_ids(&self, key: &ChunkKey, summary: &ChunkSummary) -> (u64, u64) {
        let base = key
            .column_block
            .saturating_mul(u64::from(self.chunk_shape.columns));
        (
            base.saturating_add(u64::from(summary.first_column)),
            base.saturating_add(u64::from(summary.last_column)),
        )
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

    /// The next stored chunk after `cursor` whose bounds touch the deleted IDs.
    pub(super) fn next_reclaim_key(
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

    /// Clears the cells of deleted rows or columns in one loaded chunk.
    pub(super) fn clear_detached_cells(
        &mut self,
        key: ChunkKey,
        axis: DimensionAxis,
        range: IdRange,
    ) {
        let shape = self.chunk_shape;
        let Some(entry) = self.cache.peek(&key) else {
            return;
        };
        let map = self.axis_map(axis);
        let doomed = entry
            .data
            .iter()
            .filter_map(|(local, _)| {
                let id = shape.global_id(key, local).ok()?;
                let own = match axis {
                    DimensionAxis::Row => id.row,
                    DimensionAxis::Column => id.column,
                };
                (range.contains(own) && map.visible_of(own).is_none()).then_some(local)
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

    /// Forgets the custom sizes of deleted rows or columns.
    pub(super) fn drop_detached_sizes(&mut self, axis: DimensionAxis, range: IdRange) {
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

    /// The map of one axis, for changing it.
    pub(super) fn axis_map_mut(&mut self, axis: DimensionAxis) -> &mut AxisMap {
        match axis {
            DimensionAxis::Row => &mut self.rows,
            DimensionAxis::Column => &mut self.columns,
        }
    }

    /// Records a document change that must reach storage through metadata.
    pub(super) fn structure_changed(&mut self) {
        self.document_changed();
        // Overflow would need 2^64 metadata changes in one session.
        let _ = self.mark_metadata_dirty();
    }
}
