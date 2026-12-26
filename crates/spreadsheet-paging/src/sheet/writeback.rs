//! Writeback plans, acknowledgements, failures and the close protocol.

use super::*;

impl VirtualSheet {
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

    /// Everything about the workbook except its cells, as it is now. Storage gets
    /// this copy, so the sheet can go on changing while it is written.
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

    /// Deleted ID ranges on one axis that still have stored cells.
    pub(super) fn detached_ranges(&self, axis: DimensionAxis) -> Vec<IdRange> {
        self.detached
            .iter()
            .filter(|detached| detached.axis == axis)
            .map(|detached| detached.range)
            .collect()
    }
}
