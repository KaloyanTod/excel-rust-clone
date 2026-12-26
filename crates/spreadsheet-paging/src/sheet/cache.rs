//! The decoded chunk cache: residency, pins, eviction and statistics.

use super::*;

impl VirtualSheet {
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

    /// Drops one pin without evicting anything yet.
    pub(super) fn release_pin(&mut self, key: ChunkKey) {
        if let Some(count) = self.interaction_pins.get_mut(&key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.interaction_pins.remove(&key);
            }
        }
    }

    /// Counters for the status bar, logs and tests.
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

    /// The cached chunk, created empty if nothing is stored for it.
    pub(super) fn ensure_entry(&mut self, key: ChunkKey) -> &mut CacheEntry {
        if !self.cache.contains(&key) {
            let entry = CacheEntry::clean(DecodedChunk::default());
            self.resident_bytes = self.resident_bytes.saturating_add(entry.estimated_bytes);
            self.cache.put(key, entry);
        }
        self.cache
            .get_mut(&key)
            .expect("entry was inserted immediately above")
    }

    /// Counts the chunk's bytes again after a change and evicts others if needed.
    pub(super) fn finish_entry_mutation(&mut self, key: ChunkKey) {
        if let Some(entry) = self.cache.peek_mut(&key) {
            self.resident_bytes = self.resident_bytes.saturating_sub(entry.estimated_bytes);
            entry.estimated_bytes = entry.data.estimated_decoded_bytes();
            self.resident_bytes = self.resident_bytes.saturating_add(entry.estimated_bytes);
        }
        self.maintain_cache();
    }

    /// Caches a chunk exactly as it is on disk.
    pub(super) fn insert_clean_entry_arc(&mut self, key: ChunkKey, data: Arc<DecodedChunk>) {
        self.remove_entry(key);
        let entry = CacheEntry::clean_arc(data);
        self.resident_bytes = self.resident_bytes.saturating_add(entry.estimated_bytes);
        self.cache.put(key, entry);
    }

    /// Drops a chunk from the cache, along with any note that it is unsaved.
    pub(super) fn remove_entry(&mut self, key: ChunkKey) {
        if let Some(entry) = self.cache.pop(&key) {
            self.resident_bytes = self.resident_bytes.saturating_sub(entry.estimated_bytes);
        }
        self.dirty_keys.remove(&key);
    }

    /// Evicts the least recently used chunks until the cache fits its budget.
    /// Visible, pinned, unsaved and currently written chunks always stay, so the
    /// cache can be over its budget for a while.
    pub(super) fn maintain_cache(&mut self) {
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
}
