//! Count, sum, minimum and maximum over a visible rectangle.

use super::*;

impl VirtualSheet {
    /// Counts, sums and finds the extremes of the visible `region`.
    ///
    /// Clean chunks whose populated rows lie entirely inside the region
    /// contribute their stored per-column totals without being loaded. Other
    /// chunks are scanned if resident and reported in
    /// [`RangeAggregate::missing`] otherwise, so the cost is bounded by the
    /// chunks at the region's edges, not by its size.
    #[must_use]
    pub fn aggregate(&self, region: CellRegion) -> RangeAggregate {
        let mut accumulator = RangeAccumulator::default();
        let mut missing = Vec::new();
        let mut scanned = Vec::new();
        if !region.is_valid() || region.is_empty() {
            return RangeAggregate::default();
        }
        let rows_per_chunk = u64::from(self.chunk_shape.rows);
        let columns_per_chunk = u64::from(self.chunk_shape.columns);
        let id_ranges = |map: &AxisMap, start: u64, end: u64| {
            let mut ranges = map
                .segments(start, end)
                .into_iter()
                .map(|segment| IdRange::new(segment.first_id, segment.len))
                .collect::<Vec<_>>();
            ranges.sort_unstable();
            ranges
        };
        let row_ids = id_ranges(&self.rows, region.start_row, region.end_row);
        let column_ids = id_ranges(&self.columns, region.start_column, region.end_column);
        for key in self.allocated_chunks_in(region) {
            let Some(summary) = self.directory.summary(&key) else {
                continue;
            };
            if summary.cells == 0 {
                continue;
            }
            let row_base = key.row_block.saturating_mul(rows_per_chunk);
            let rows_covered = covers(
                &row_ids,
                row_base.saturating_add(u64::from(summary.first_row)),
                row_base.saturating_add(u64::from(summary.last_row)),
            );
            let clean = !self.dirty_keys.contains(&key);
            if clean
                && rows_covered
                && let Some(totals) = self.directory.totals(&key)
            {
                let column_base = key.column_block.saturating_mul(columns_per_chunk);
                for (local_column, column) in totals.columns() {
                    if contains(
                        &column_ids,
                        column_base.saturating_add(u64::from(*local_column)),
                    ) {
                        accumulator.add_column(column);
                    }
                }
                continue;
            }
            let Some(entry) = self.cache.peek(&key) else {
                missing.push(key);
                continue;
            };
            scanned.push(key);
            for (local, cell) in entry.data.iter() {
                let Ok(id) = self.chunk_shape.global_id(key, local) else {
                    continue;
                };
                if let (Some(row), Some(column)) = (
                    self.rows.visible_of(id.row),
                    self.columns.visible_of(id.column),
                ) && region.contains(CellPosition::new(row, column))
                {
                    accumulator.add_value(&cell.value);
                }
            }
        }
        RangeAggregate {
            totals: accumulator.finish(),
            missing,
            scanned,
        }
    }
}

/// Accumulates totals from stored chunk columns and from scanned cells.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct RangeAccumulator {
    cells: u64,
    numbers: u64,
    sum: NeumaierSum,
    min: Option<f64>,
    max: Option<f64>,
}

impl RangeAccumulator {
    /// Adds the stored totals of one chunk's column.
    pub(super) fn add_column(&mut self, column: &ColumnTotals) {
        self.cells += u64::from(column.cells);
        if column.numbers > 0 {
            self.numbers += u64::from(column.numbers);
            self.sum.add(column.sum);
            self.merge_extremes(column.min, column.max);
        }
    }

    /// Adds one cell.
    pub(super) fn add_value(&mut self, value: &CellValue) {
        self.cells += 1;
        if let CellValue::Number(number) = value {
            self.numbers += 1;
            self.sum.add(*number);
            self.merge_extremes(*number, *number);
        }
    }

    /// Widens the smallest and largest number seen so far.
    fn merge_extremes(&mut self, min: f64, max: f64) {
        self.min = Some(self.min.map_or(min, |known| known.min(min)));
        self.max = Some(self.max.map_or(max, |known| known.max(max)));
    }

    /// The totals of everything added.
    pub(super) fn finish(self) -> RangeTotals {
        RangeTotals {
            cells: self.cells,
            numbers: self.numbers,
            sum: self.sum.value(),
            min: self.min,
            max: self.max,
        }
    }
}

/// Returns whether ID ranges sorted by first ID cover every ID in `first..=last`.
fn covers(ranges: &[IdRange], first: u64, last: u64) -> bool {
    let mut needed = first;
    for range in ranges {
        if range.first > needed {
            return false;
        }
        if range.last() >= needed {
            if range.last() >= last {
                return true;
            }
            needed = range.last() + 1;
        }
    }
    false
}

/// Returns whether ID ranges sorted by first ID contain `id`.
fn contains(ranges: &[IdRange], id: u64) -> bool {
    let slot = ranges.partition_point(|range| range.first <= id);
    slot.checked_sub(1)
        .is_some_and(|index| ranges[index].contains(id))
}
