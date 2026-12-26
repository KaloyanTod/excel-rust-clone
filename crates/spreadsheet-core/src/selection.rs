//! Rectangular cell selection. Selection is view state: it is never part of
//! the document's dirty generation and never triggers persistence by itself.

use crate::{CellPosition, CellRegion, DimensionAxis};

/// A direction on the sheet, named after its arrow key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrow {
    /// Towards row 1.
    Up,
    /// Towards higher rows.
    Down,
    /// Towards column A.
    Left,
    /// Towards higher columns.
    Right,
}

impl Arrow {
    /// The axis whose index changes.
    #[must_use]
    pub const fn axis(self) -> DimensionAxis {
        match self {
            Self::Up | Self::Down => DimensionAxis::Row,
            Self::Left | Self::Right => DimensionAxis::Column,
        }
    }

    /// Whether the index grows.
    #[must_use]
    pub const fn is_forward(self) -> bool {
        matches!(self, Self::Down | Self::Right)
    }
}

/// Largest index a selection can hold; `u64::MAX` is an exclusive end.
const LAST_CELL_INDEX: u64 = u64::MAX - 1;

/// A rectangle spanned by the active cell and a moving focus corner.
///
/// As in Excel, the active cell receives typed input and stays fixed while a
/// range is extended; only the focus corner moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Selection {
    active: CellPosition,
    focus: CellPosition,
}

impl Selection {
    /// Selects one cell. Positions on the exclusive `u64::MAX` boundary are
    /// clamped to the last valid index.
    #[must_use]
    pub const fn single(position: CellPosition) -> Self {
        let position = clamp_position(position);
        Self {
            active: position,
            focus: position,
        }
    }

    /// Reads a cell name (`B12`) or a range (`A1:C9`, whose first cell becomes
    /// the active one).
    #[must_use]
    pub fn from_a1(name: &str) -> Option<Self> {
        match name.split_once(':') {
            Some((active, focus)) => Some(
                Self::single(CellPosition::from_a1(active)?)
                    .extended_to(CellPosition::from_a1(focus)?),
            ),
            None => CellPosition::from_a1(name).map(Self::single),
        }
    }

    /// Returns the cell that receives edits.
    #[must_use]
    pub const fn active(self) -> CellPosition {
        self.active
    }

    /// Returns the corner moved by range extension.
    #[must_use]
    pub const fn focus(self) -> CellPosition {
        self.focus
    }

    /// Returns whether exactly one cell is selected.
    #[must_use]
    pub const fn is_single(self) -> bool {
        self.active.row == self.focus.row && self.active.column == self.focus.column
    }

    /// Returns the selected cells as a half-open region.
    #[must_use]
    pub const fn range(self) -> CellRegion {
        let (start_row, last_row) = ordered(self.active.row, self.focus.row);
        let (start_column, last_column) = ordered(self.active.column, self.focus.column);
        // Both last indices are at most u64::MAX - 1, so the exclusive end
        // boundary never overflows.
        CellRegion {
            start_row,
            end_row: last_row + 1,
            start_column,
            end_column: last_column + 1,
        }
    }

    /// Returns whether `position` is inside the selected rectangle.
    #[must_use]
    pub const fn contains(self, position: CellPosition) -> bool {
        self.range().contains(position)
    }

    /// Moves the active cell and collapses the selection onto it.
    #[must_use]
    pub const fn moved_by(self, rows: i64, columns: i64) -> Self {
        Self::single(offset(self.active, rows, columns))
    }

    /// Moves the focus corner while keeping the active cell.
    #[must_use]
    pub const fn extended_by(self, rows: i64, columns: i64) -> Self {
        Self {
            active: self.active,
            focus: offset(self.focus, rows, columns),
        }
    }

    /// Moves the focus corner to `position` while keeping the active cell.
    #[must_use]
    pub const fn extended_to(self, position: CellPosition) -> Self {
        Self {
            active: self.active,
            focus: clamp_position(position),
        }
    }
}

impl Default for Selection {
    fn default() -> Self {
        Self::single(CellPosition::default())
    }
}

/// The two indices, smaller one first.
const fn ordered(left: u64, right: u64) -> (u64, u64) {
    if left <= right {
        (left, right)
    } else {
        (right, left)
    }
}

/// Pulls both coordinates to valid indices.
const fn clamp_position(position: CellPosition) -> CellPosition {
    CellPosition {
        row: clamp_index(position.row),
        column: clamp_index(position.column),
    }
}

/// Pulls one index to the last valid one.
const fn clamp_index(index: u64) -> u64 {
    if index > LAST_CELL_INDEX {
        LAST_CELL_INDEX
    } else {
        index
    }
}

/// Moves a position, stopping at the edges.
const fn offset(position: CellPosition, rows: i64, columns: i64) -> CellPosition {
    CellPosition {
        row: offset_axis(position.row, rows),
        column: offset_axis(position.column, columns),
    }
}

/// Moves one index, stopping at 0 and at the last valid index.
const fn offset_axis(index: u64, delta: i64) -> u64 {
    if delta >= 0 {
        clamp_index(index.saturating_add(delta.unsigned_abs()))
    } else {
        index.saturating_sub(delta.unsigned_abs())
    }
}

#[cfg(test)]
mod tests {
    use super::Selection;
    use crate::{CellPosition, CellRegion};

    const LAST: u64 = u64::MAX - 1;

    #[test]
    fn a_single_cell_selection_covers_one_cell() {
        let selection = Selection::single(CellPosition::new(4, 2));
        assert!(selection.is_single());
        assert_eq!(selection.active(), CellPosition::new(4, 2));
        assert_eq!(selection.focus(), CellPosition::new(4, 2));
        assert_eq!(
            selection.range(),
            CellRegion::new(4, 5, 2, 3).expect("valid region")
        );
    }

    #[test]
    fn extending_moves_the_focus_and_keeps_the_active_cell() {
        let selection =
            Selection::single(CellPosition::new(5, 5)).extended_to(CellPosition::new(2, 8));
        assert_eq!(selection.active(), CellPosition::new(5, 5));
        assert_eq!(selection.focus(), CellPosition::new(2, 8));
        assert_eq!(
            selection.range(),
            CellRegion::new(2, 6, 5, 9).expect("valid region")
        );
        assert!(selection.contains(CellPosition::new(3, 7)));
        assert!(!selection.contains(CellPosition::new(6, 7)));
        let extended = selection.extended_by(1, -4);
        assert_eq!(extended.active(), CellPosition::new(5, 5));
        assert_eq!(extended.focus(), CellPosition::new(3, 4));
    }

    #[test]
    fn moving_collapses_from_the_active_cell_and_saturates() {
        let selection = Selection::single(CellPosition::new(0, 0))
            .extended_to(CellPosition::new(3, 3))
            .moved_by(-10, 1);
        assert!(selection.is_single());
        assert_eq!(selection.active(), CellPosition::new(0, 1));

        let edge = Selection::single(CellPosition::new(LAST, LAST)).moved_by(i64::MAX, 1);
        assert_eq!(edge.active(), CellPosition::new(LAST, LAST));
        let range = edge.range();
        assert_eq!((range.end_row, range.end_column), (u64::MAX, u64::MAX));
    }

    #[test]
    fn invalid_boundary_positions_are_clamped() {
        let selection = Selection::single(CellPosition::new(u64::MAX, u64::MAX));
        assert_eq!(selection.active(), CellPosition::new(LAST, LAST));
    }

    #[test]
    fn names_select_cells_and_ranges() {
        let at = CellPosition::new;
        assert_eq!(
            Selection::from_a1("cn7"),
            Some(Selection::single(at(6, 91)))
        );
        let range = Selection::from_a1(" B2 : D9 ").expect("a range");
        assert_eq!((range.active(), range.focus()), (at(1, 1), at(8, 3)));
        for name in ["", ":", "A1:", ":A1", "A1:B2:C3", "A1;B2"] {
            assert_eq!(Selection::from_a1(name), None, "{name:?}");
        }
    }
}
