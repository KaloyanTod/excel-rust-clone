//! Load plans, completions, unreadable chunks and retries.

use super::*;

impl VirtualSheet {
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

        // Visible chunks must stay in memory from now on; the ones that were
        // visible before may go.
        let visible_bounds = self.region_chunk_bounds(region);
        let mut visible_keys = Vec::new();
        for bounds in &visible_bounds {
            visible_keys.extend(collect_keys(*bounds, usize::MAX));
        }
        self.pinned_keys = visible_keys.iter().copied().collect();
        // Chunks around them are read ahead, so scrolling finds them loaded.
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

        // Most urgent first, because one request holds a limited number: chunks a
        // command waits for, then visible ones, then the ones read ahead.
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
        // Ask only for chunks that are stored, readable, not in memory and not on
        // their way already. Looking them up also marks them as recently used.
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

    /// Returns whether a visible or pinned chunk still has to load but no read
    /// covers it, because [`Self::plan_region`] ran into the read limits. The
    /// owner must plan again when a read completes, or it never loads.
    ///
    /// Prefetched chunks do not count: they can be evicted, so planning again
    /// for them could request the same chunks forever. Visible and pinned
    /// chunks stay once loaded, so planning again for them ends.
    #[must_use]
    pub fn has_unrequested_loads(&self) -> bool {
        let required = self.pinned_keys.iter().chain(self.interaction_pins.keys());
        self.keys_requiring_load(required.copied())
            .iter()
            .any(|key| {
                !self.in_flight_reads.contains_key(key) && !self.deferred_reads.contains(key)
            })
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
}
