//! Which chunks hold data, where, and their stored totals.

use std::{cmp::Ordering, collections::BTreeMap, sync::Arc};

use spreadsheet_core::{
    ChunkKey, ChunkShape, ChunkSummary, ChunkTotals, DimensionAxis, LocalCellPosition,
};

/// UI-side directory of chunks known to have persisted or pending data, each
/// with its [`ChunkSummary`] and, when known, its per-column [`ChunkTotals`].
/// Keys iterate in `(row_block, column_block)` order.
///
/// Totals describe the chunk's last persisted or loaded data. They are exact
/// for clean chunks; dirty chunks are always resident and must be scanned.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChunkDirectory {
    chunks: BTreeMap<ChunkKey, DirectoryEntry>,
}

/// What is known about a stored chunk without loading it.
#[derive(Debug, Clone, PartialEq)]
struct DirectoryEntry {
    summary: ChunkSummary,
    totals: Option<Arc<ChunkTotals>>,
}

impl DirectoryEntry {
    /// An entry whose totals are not known.
    const fn new(summary: ChunkSummary) -> Self {
        Self {
            summary,
            totals: None,
        }
    }
}

impl ChunkDirectory {
    /// Creates an empty directory.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a directory from keys returned by storage at workbook open,
    /// with conservative whole-chunk summaries.
    #[must_use]
    pub fn from_keys(keys: impl IntoIterator<Item = ChunkKey>, shape: ChunkShape) -> Self {
        let whole = ChunkSummary::whole(shape);
        Self {
            chunks: keys
                .into_iter()
                .map(|key| (key, DirectoryEntry::new(whole)))
                .collect(),
        }
    }

    /// Returns whether storage or a pending local write owns `key`.
    #[must_use]
    pub fn contains(&self, key: &ChunkKey) -> bool {
        self.chunks.contains_key(key)
    }

    /// Returns the summary recorded for `key`.
    #[must_use]
    pub fn summary(&self, key: &ChunkKey) -> Option<ChunkSummary> {
        self.chunks.get(key).map(|entry| entry.summary)
    }

    /// Returns the stored per-column totals for `key`, if known.
    #[must_use]
    pub fn totals(&self, key: &ChunkKey) -> Option<&ChunkTotals> {
        self.chunks.get(key)?.totals.as_deref()
    }

    /// Replaces the totals for a known chunk.
    pub fn set_totals(&mut self, key: &ChunkKey, totals: Option<Arc<ChunkTotals>>) {
        if let Some(entry) = self.chunks.get_mut(key) {
            entry.totals = totals;
        }
    }

    /// Records one more populated cell in `key`, adding the chunk if needed.
    pub fn include(&mut self, key: ChunkKey, local: LocalCellPosition) {
        self.chunks
            .entry(key)
            .and_modify(|entry| entry.summary.include(local))
            .or_insert_with(|| DirectoryEntry::new(ChunkSummary::single(local)));
    }

    /// Records that one populated cell of `key` was cleared.
    pub fn note_cleared(&mut self, key: &ChunkKey) {
        if let Some(entry) = self.chunks.get_mut(key) {
            entry.summary.cells = entry.summary.cells.saturating_sub(1);
        }
    }

    /// Replaces the summary for `key`, adding the chunk if needed.
    pub fn set_summary(&mut self, key: ChunkKey, summary: ChunkSummary) {
        self.chunks
            .entry(key)
            .and_modify(|entry| entry.summary = summary)
            .or_insert_with(|| DirectoryEntry::new(summary));
    }

    /// Removes a key after the matching empty generation is acknowledged.
    pub fn remove(&mut self, key: &ChunkKey) -> bool {
        self.chunks.remove(key).is_some()
    }

    /// Returns the number of allocated chunks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    /// Returns whether no chunks are allocated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// Iterates allocated chunks and their summaries in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&ChunkKey, &ChunkSummary)> {
        self.chunks.iter().map(|(key, entry)| (key, &entry.summary))
    }

    /// Walks the chunks that share block `cross` on the other axis, from block
    /// `from` to block `to` (either way), and returns the first stored one.
    #[must_use]
    pub fn nearest(&self, axis: DimensionAxis, cross: u64, from: u64, to: u64) -> Option<u64> {
        let forward = from <= to;
        if axis == DimensionAxis::Column {
            let (first, last) = (from.min(to), from.max(to));
            let mut line = self
                .chunks
                .range(ChunkKey::new(cross, first)..=ChunkKey::new(cross, last));
            let chunk = if forward {
                line.next()
            } else {
                line.next_back()
            };
            return chunk.map(|(key, _)| key.column_block);
        }
        // Keys are in row order, so chunks of other columns lie in between:
        // skip them one row block at a time.
        let mut block = from;
        while if forward { block <= to } else { block >= to } {
            let (first, last) = (block.min(to), block.max(to));
            let mut between = self
                .chunks
                .range(ChunkKey::new(first, cross)..=ChunkKey::new(last, cross));
            let (key, _) = if forward {
                between.next()?
            } else {
                between.next_back()?
            };
            block = match key.column_block.cmp(&cross) {
                Ordering::Equal => return Some(key.row_block),
                Ordering::Less if forward => key.row_block,
                Ordering::Greater if forward => key.row_block + 1,
                Ordering::Greater => key.row_block,
                Ordering::Less => key.row_block.checked_sub(1)?,
            };
        }
        None
    }

    /// Iterates allocated chunks whose row block is in `first..=last`.
    pub fn row_band(
        &self,
        first: u64,
        last: u64,
    ) -> impl Iterator<Item = (&ChunkKey, &ChunkSummary)> {
        self.chunks
            .range(ChunkKey::new(first, 0)..=ChunkKey::new(last, u64::MAX))
            .map(|(key, entry)| (key, &entry.summary))
    }
}

#[cfg(test)]
mod tests {
    use spreadsheet_core::{ChunkKey, ChunkShape, ChunkSummary, LocalCellPosition};

    use super::ChunkDirectory;

    #[test]
    fn directory_is_sparse() {
        let keys = [ChunkKey::new(0, 0), ChunkKey::new(1_220, 0)];
        let directory = ChunkDirectory::from_keys(keys, ChunkShape::default());
        assert_eq!(directory.len(), 2);
        assert!(!directory.contains(&ChunkKey::new(500, 0)));
    }

    #[test]
    fn directory_widens_summaries_and_starts_unknown_chunks_conservatively() {
        let shape = ChunkShape::default();
        let key = ChunkKey::new(3, 1);
        let mut directory = ChunkDirectory::from_keys([key], shape);
        assert_eq!(directory.summary(&key), Some(ChunkSummary::whole(shape)));

        let fresh = ChunkKey::new(9, 9);
        directory.include(fresh, LocalCellPosition::new(10, 4));
        directory.include(fresh, LocalCellPosition::new(2, 6));
        assert_eq!(
            directory.summary(&fresh),
            Some(ChunkSummary {
                cells: 2,
                first_row: 2,
                last_row: 10,
                first_column: 4,
                last_column: 6,
            })
        );
        directory.set_summary(fresh, ChunkSummary::single(LocalCellPosition::new(1, 1)));
        assert_eq!(
            directory.summary(&fresh).map(|summary| summary.cells),
            Some(1)
        );
        let ordered = directory.iter().map(|(key, _)| *key).collect::<Vec<_>>();
        assert_eq!(ordered, [key, fresh], "keys iterate in order");
    }
}
