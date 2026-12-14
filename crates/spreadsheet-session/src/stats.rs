//! Selection totals for the status bar.

use spreadsheet_core::{RangeTotals, format_general_number};

/// How much of the selection [`SelectionStats::totals`] covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    /// Every cell is counted.
    Complete,
    /// Chunks the selection needs are loading; the totals will update.
    Loading,
    /// Some needed chunks could not be read; their cells are left out.
    Partial,
}

/// Count, sum and average of the selected range, as the Excel status bar
/// shows them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SelectionStats {
    /// Count, sum, minimum and maximum of what is known so far.
    pub totals: RangeTotals,
    /// Whether `totals` covers the whole selection yet.
    pub coverage: Coverage,
}

impl SelectionStats {
    /// The status bar text: `Average`, `Count` and `Sum` in Excel's order.
    ///
    /// Like Excel, nothing is shown until the selection holds at least two
    /// values, and `Average` and `Sum` only appear when some are numbers.
    #[must_use]
    pub fn status_text(&self) -> Option<String> {
        let note = match self.coverage {
            Coverage::Complete => None,
            Coverage::Loading => Some("calculating..."),
            Coverage::Partial => Some("unreadable cells left out"),
        };
        if self.totals.cells < 2 {
            return note.map(|note| format!("({note})"));
        }
        let mut parts = Vec::with_capacity(3);
        if let Some(average) = self.totals.average() {
            parts.push(format!("Average: {}", format_general_number(average)));
        }
        parts.push(format!("Count: {}", self.totals.cells));
        if self.totals.numbers > 0 {
            parts.push(format!("Sum: {}", format_general_number(self.totals.sum)));
        }
        let mut text = parts.join("    ");
        if let Some(note) = note {
            text.push_str(&format!("    ({note})"));
        }
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use spreadsheet_core::RangeTotals;

    use super::{Coverage, SelectionStats};

    fn stats(cells: u64, numbers: u64, sum: f64, coverage: Coverage) -> SelectionStats {
        SelectionStats {
            totals: RangeTotals {
                cells,
                numbers,
                sum,
                min: None,
                max: None,
            },
            coverage,
        }
    }

    #[test]
    fn status_text_follows_excel() {
        assert_eq!(
            stats(4, 2, 3.0, Coverage::Complete)
                .status_text()
                .as_deref(),
            Some("Average: 1.5    Count: 4    Sum: 3")
        );
        assert_eq!(
            stats(3, 0, 0.0, Coverage::Complete)
                .status_text()
                .as_deref(),
            Some("Count: 3"),
            "text only"
        );
        assert_eq!(
            stats(1, 1, 7.0, Coverage::Complete).status_text(),
            None,
            "one value"
        );
        assert_eq!(
            stats(0, 0, 0.0, Coverage::Complete).status_text(),
            None,
            "empty"
        );
    }

    #[test]
    fn incomplete_totals_say_they_are_still_calculating() {
        assert_eq!(
            stats(2, 2, 3.0, Coverage::Loading).status_text().as_deref(),
            Some("Average: 1.5    Count: 2    Sum: 3    (calculating...)")
        );
        assert_eq!(
            stats(0, 0, 0.0, Coverage::Loading).status_text().as_deref(),
            Some("(calculating...)")
        );
        assert_eq!(
            stats(1, 0, 0.0, Coverage::Partial).status_text().as_deref(),
            Some("(unreadable cells left out)")
        );
    }
}
