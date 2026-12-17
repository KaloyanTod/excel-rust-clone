//! Totals of the screen's selection, kept current as data loads and changes.

use super::*;

/// The inputs cached selection totals were computed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StatsKey {
    region: CellRegion,
    revision: u64,
    loads: u64,
    geometry: u64,
}

impl Engine {
    /// Keeps the totals of the screen's selection current. Chunks they
    /// still need are pinned and requested, at most `max_range_chunks` at a
    /// time.
    pub(super) fn refresh_selection_stats(&mut self) {
        if !self.sheet.is_open() || self.selection.is_single() {
            self.set_stats_pins(Vec::new());
            self.stats_key = None;
            self.stats = None;
            return;
        }
        let key = StatsKey {
            region: self.selection.range(),
            revision: self.sheet.revision(),
            loads: self.loads_completed,
            geometry: self.geometry_version,
        };
        let fresh = self.stats_key.is_some_and(|cached| {
            cached.region == key.region
                && cached.revision == key.revision
                && cached.geometry == key.geometry
                // Loads do not change complete totals.
                && (cached.loads == key.loads
                    || self
                        .stats
                        .is_some_and(|stats| stats.coverage == Coverage::Complete))
        });
        if fresh {
            return;
        }
        let aggregate = self.sheet.aggregate(key.region);
        let coverage = if aggregate.is_complete() {
            Coverage::Complete
        } else if self
            .sheet
            .first_unreadable(aggregate.missing.iter().copied())
            .is_some()
        {
            Coverage::Partial
        } else {
            Coverage::Loading
        };
        let pins = if coverage == Coverage::Loading {
            aggregate
                .needed()
                .take(self.config.max_range_chunks)
                .collect()
        } else {
            Vec::new()
        };
        let request = !pins.is_empty();
        self.set_stats_pins(pins);
        if request {
            self.plan_view();
        }
        self.stats_key = Some(key);
        self.stats = Some(SelectionStats {
            totals: aggregate.totals,
            coverage,
        });
    }

    /// Pins `pins` before releasing the previous pins, so a chunk in both
    /// sets is never evictable in between.
    pub(super) fn set_stats_pins(&mut self, pins: Vec<ChunkKey>) {
        for key in &pins {
            self.sheet.pin_chunk(*key);
        }
        for key in std::mem::replace(&mut self.stats_pins, pins) {
            self.sheet.unpin_chunk(key);
        }
    }
}
