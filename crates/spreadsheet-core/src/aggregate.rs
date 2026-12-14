//! Per-column chunk totals and rectangle aggregates (count, sum, min, max).
//!
//! Every chunk stores, per used column, how many cells it holds, how many of
//! them are numbers, and their sum, minimum and maximum. A rectangle that
//! fully covers a chunk's populated rows reads those totals instead of the
//! chunk's cells, so summing a huge range touches only the chunks at its
//! edges.

use std::collections::BTreeMap;

use crate::{CellValue, ChunkSummary, DecodedChunk};

/// Compensated (Neumaier) summation: accurate when large values cancel.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct NeumaierSum {
    sum: f64,
    compensation: f64,
}

impl NeumaierSum {
    /// Adds one value.
    pub fn add(&mut self, value: f64) {
        let total = self.sum + value;
        if self.sum.abs() >= value.abs() {
            self.compensation += (self.sum - total) + value;
        } else {
            self.compensation += (value - total) + self.sum;
        }
        self.sum = total;
    }

    /// Returns the compensated total.
    #[must_use]
    pub fn value(self) -> f64 {
        self.sum + self.compensation
    }
}

/// Totals of one column inside one chunk.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColumnTotals {
    /// Populated cells of any type (`COUNTA`).
    pub cells: u32,
    /// Number cells (`COUNT`).
    pub numbers: u32,
    /// Compensated sum of the number cells.
    pub sum: f64,
    /// Smallest number; meaningless when `numbers` is zero.
    pub min: f64,
    /// Largest number; meaningless when `numbers` is zero.
    pub max: f64,
}

/// Per-column totals of one chunk, ordered by local column.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChunkTotals {
    columns: Vec<(u32, ColumnTotals)>,
}

impl ChunkTotals {
    /// Computes the totals of a chunk's cells.
    #[must_use]
    pub fn of(chunk: &DecodedChunk) -> Self {
        let mut columns = BTreeMap::<u32, (ColumnTotals, NeumaierSum)>::new();
        for (local, cell) in chunk.iter() {
            let (totals, sum) = columns.entry(local.column).or_insert((
                ColumnTotals {
                    cells: 0,
                    numbers: 0,
                    sum: 0.0,
                    min: f64::INFINITY,
                    max: f64::NEG_INFINITY,
                },
                NeumaierSum::default(),
            ));
            totals.cells += 1;
            if let CellValue::Number(number) = cell.value {
                totals.numbers += 1;
                sum.add(number);
                totals.min = totals.min.min(number);
                totals.max = totals.max.max(number);
            }
        }
        Self {
            columns: columns
                .into_iter()
                .map(|(column, (mut totals, sum))| {
                    totals.sum = sum.value();
                    (column, totals)
                })
                .collect(),
        }
    }

    /// Builds totals from stored columns, or `None` unless the columns are
    /// strictly increasing.
    #[must_use]
    pub fn from_columns(columns: Vec<(u32, ColumnTotals)>) -> Option<Self> {
        columns
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0)
            .then_some(Self { columns })
    }

    /// Returns whether these totals could describe a non-empty chunk with
    /// `summary`: every column lies inside its bounds and holds cells, the
    /// cell counts add up to the summary's, and no number is NaN. Stored
    /// totals that fail this are dropped, so the chunk is loaded instead.
    #[must_use]
    pub fn is_consistent_with(&self, summary: &ChunkSummary) -> bool {
        let mut cells = 0_u64;
        for (column, totals) in &self.columns {
            let numbers_ok =
                totals.numbers == 0 || (!totals.sum.is_nan() && totals.min <= totals.max);
            if !(summary.first_column..=summary.last_column).contains(column)
                || totals.cells == 0
                || totals.numbers > totals.cells
                || !numbers_ok
            {
                return false;
            }
            cells += u64::from(totals.cells);
        }
        cells > 0 && cells == u64::from(summary.cells)
    }

    /// Returns the used columns and their totals in column order.
    #[must_use]
    pub fn columns(&self) -> &[(u32, ColumnTotals)] {
        &self.columns
    }

    /// Returns the totals of one local column.
    #[must_use]
    pub fn column(&self, local_column: u32) -> Option<&ColumnTotals> {
        self.columns
            .binary_search_by_key(&local_column, |(column, _)| *column)
            .ok()
            .map(|index| &self.columns[index].1)
    }
}

/// Count, sum, minimum and maximum over a rectangle.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RangeTotals {
    /// Populated cells of any type (`COUNTA`).
    pub cells: u64,
    /// Number cells (`COUNT`).
    pub numbers: u64,
    /// Sum of the number cells.
    pub sum: f64,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

impl RangeTotals {
    /// Average of the number cells, if there are any.
    #[must_use]
    pub fn average(&self) -> Option<f64> {
        (self.numbers > 0).then(|| self.sum / self.numbers as f64)
    }
}

/// Result of [`crate::VirtualSheet::aggregate`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RangeAggregate {
    /// Totals of everything that could be counted without loading.
    pub totals: RangeTotals,
    /// Chunks that must be resident before the totals are complete. Empty
    /// when `totals` covers the whole rectangle.
    pub missing: Vec<crate::ChunkKey>,
    /// Resident chunks whose cells were scanned. A caller waiting for
    /// `missing` to load should pin these too, or loading may evict them.
    pub scanned: Vec<crate::ChunkKey>,
}

impl RangeAggregate {
    /// Returns whether `totals` covers the whole rectangle.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.missing.is_empty()
    }

    /// Chunks that must stay resident for the next attempt to complete.
    pub fn needed(&self) -> impl Iterator<Item = crate::ChunkKey> + '_ {
        self.missing.iter().chain(&self.scanned).copied()
    }
}

/// Accumulates totals from stored chunk columns and from scanned cells.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RangeAccumulator {
    cells: u64,
    numbers: u64,
    sum: NeumaierSum,
    min: Option<f64>,
    max: Option<f64>,
}

impl RangeAccumulator {
    pub(crate) fn add_column(&mut self, column: &ColumnTotals) {
        self.cells += u64::from(column.cells);
        if column.numbers > 0 {
            self.numbers += u64::from(column.numbers);
            self.sum.add(column.sum);
            self.merge_extremes(column.min, column.max);
        }
    }

    pub(crate) fn add_value(&mut self, value: &CellValue) {
        self.cells += 1;
        if let CellValue::Number(number) = value {
            self.numbers += 1;
            self.sum.add(*number);
            self.merge_extremes(*number, *number);
        }
    }

    fn merge_extremes(&mut self, min: f64, max: f64) {
        self.min = Some(self.min.map_or(min, |known| known.min(min)));
        self.max = Some(self.max.map_or(max, |known| known.max(max)));
    }

    pub(crate) fn finish(self) -> RangeTotals {
        RangeTotals {
            cells: self.cells,
            numbers: self.numbers,
            sum: self.sum.value(),
            min: self.min,
            max: self.max,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ChunkTotals, ColumnTotals, NeumaierSum, RangeTotals};
    use crate::{Cell, CellValue, ChunkSummary, DecodedChunk, ErrorKind, LocalCellPosition};

    fn chunk(cells: &[(u32, u32, CellValue)]) -> DecodedChunk {
        let mut chunk = DecodedChunk::default();
        for (row, column, value) in cells {
            let _ = chunk.set_cell(
                LocalCellPosition::new(*row, *column),
                Cell::new(value.clone()),
            );
        }
        chunk
    }

    #[test]
    fn column_totals_count_every_type_and_sum_only_numbers() {
        let totals = ChunkTotals::of(&chunk(&[
            (0, 0, CellValue::Number(2.5)),
            (1, 0, CellValue::Text("label".to_owned())),
            (2, 0, CellValue::Number(-4.0)),
            (3, 0, CellValue::Bool(true)),
            (0, 5, CellValue::Error(ErrorKind::Ref)),
        ]));
        assert_eq!(
            totals.column(0),
            Some(&ColumnTotals {
                cells: 4,
                numbers: 2,
                sum: -1.5,
                min: -4.0,
                max: 2.5,
            })
        );
        let errors_only = totals.column(5).expect("column 5 has a cell");
        assert_eq!((errors_only.cells, errors_only.numbers), (1, 0));
        assert_eq!(totals.column(1), None);
        assert_eq!(
            totals
                .columns()
                .iter()
                .map(|(column, _)| *column)
                .collect::<Vec<_>>(),
            [0, 5]
        );
    }

    #[test]
    fn compensated_sums_survive_cancellation() {
        let mut sum = NeumaierSum::default();
        for value in [1e16, 1.0, -1e16] {
            sum.add(value);
        }
        assert_eq!(sum.value(), 1.0, "naive summation gives 0");
        let totals = ChunkTotals::of(&chunk(&[
            (0, 0, CellValue::Number(1e16)),
            (1, 0, CellValue::Number(1.0)),
            (2, 0, CellValue::Number(-1e16)),
        ]));
        assert_eq!(totals.column(0).map(|column| column.sum), Some(1.0));
    }

    #[test]
    fn range_totals_report_average_only_with_numbers() {
        let empty = RangeTotals::default();
        assert_eq!(empty.average(), None);
        let totals = RangeTotals {
            cells: 3,
            numbers: 2,
            sum: 5.0,
            min: Some(1.0),
            max: Some(4.0),
        };
        assert_eq!(totals.average(), Some(2.5));
    }

    #[test]
    fn validated_column_lists_must_be_sorted_and_unique() {
        let column = ColumnTotals {
            cells: 1,
            numbers: 1,
            sum: 1.0,
            min: 1.0,
            max: 1.0,
        };
        assert!(ChunkTotals::from_columns(vec![(1, column), (4, column)]).is_some());
        assert!(ChunkTotals::from_columns(vec![(4, column), (1, column)]).is_none());
        assert!(ChunkTotals::from_columns(vec![(2, column), (2, column)]).is_none());
    }

    #[test]
    fn totals_must_agree_with_the_chunk_summary() {
        let data = chunk(&[
            (3, 1, CellValue::Number(2.0)),
            (9, 1, CellValue::Text("x".to_owned())),
            (5, 4, CellValue::Number(-1.0)),
        ]);
        let summary = data.summary().expect("chunk has cells");
        let totals = ChunkTotals::of(&data);
        assert!(totals.is_consistent_with(&summary));

        let column = |cells, numbers, min: f64, max: f64| ColumnTotals {
            cells,
            numbers,
            sum: 0.0,
            min,
            max,
        };
        let inconsistent = [
            (
                "too few cells",
                vec![(1, column(1, 1, 2.0, 2.0)), (4, column(1, 1, -1.0, -1.0))],
            ),
            (
                "column outside the bounds",
                vec![(0, column(2, 1, 2.0, 2.0)), (4, column(1, 1, -1.0, -1.0))],
            ),
            (
                "more numbers than cells",
                vec![(1, column(2, 3, 2.0, 2.0)), (4, column(1, 1, -1.0, -1.0))],
            ),
            (
                "an empty column",
                vec![(1, column(0, 0, 0.0, 0.0)), (4, column(3, 1, -1.0, -1.0))],
            ),
            (
                "inverted extremes",
                vec![(1, column(2, 1, 3.0, 2.0)), (4, column(1, 1, -1.0, -1.0))],
            ),
            (
                "not a number",
                vec![
                    (1, column(2, 1, f64::NAN, 2.0)),
                    (4, column(1, 1, -1.0, -1.0)),
                ],
            ),
        ];
        for (case, columns) in inconsistent {
            let totals = ChunkTotals::from_columns(columns).expect("sorted columns");
            assert!(!totals.is_consistent_with(&summary), "{case}");
        }
        let nan_sum = ChunkTotals::from_columns(vec![
            (
                1,
                ColumnTotals {
                    sum: f64::NAN,
                    ..column(2, 1, 2.0, 2.0)
                },
            ),
            (4, column(1, 1, -1.0, -1.0)),
        ])
        .expect("sorted columns");
        assert!(!nan_sum.is_consistent_with(&summary), "NaN sum");
        assert!(
            !ChunkTotals::default().is_consistent_with(&ChunkSummary {
                cells: 0,
                ..summary
            }),
            "an empty chunk has no summary to agree with"
        );
    }
}
