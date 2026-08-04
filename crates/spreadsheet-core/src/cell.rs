use std::fmt;

/// A zero-based logical spreadsheet row.
pub type RowIndex = u64;

/// A zero-based logical spreadsheet column.
pub type ColumnIndex = u64;

/// A zero-based location in a spreadsheet.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CellPosition {
    /// The zero-based row index.
    pub row: RowIndex,
    /// The zero-based column index.
    pub column: ColumnIndex,
}

impl CellPosition {
    /// Creates a cell position from zero-based row and column indices.
    #[must_use]
    pub const fn new(row: RowIndex, column: ColumnIndex) -> Self {
        Self { row, column }
    }

    /// Returns whether both coordinates are valid logical cell indices.
    ///
    /// `u64::MAX` is reserved as an exclusive region boundary.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.row < u64::MAX && self.column < u64::MAX
    }
}

/// A value stored in a cell.
#[derive(Debug, Clone, PartialEq)]
pub enum CellValue {
    /// Uninterpreted text.
    Text(String),
    /// A numeric value.
    Number(f64),
}

impl CellValue {
    /// Parses a complete editor buffer as a number, falling back to text.
    ///
    /// This intentionally does not trim the input. For example, `" 12"` is
    /// retained as text rather than silently changing what the user entered.
    #[must_use]
    pub fn parse_editor_input(input: &str) -> Self {
        match input.parse::<f64>() {
            Ok(number) => Self::Number(number),
            Err(_) => Self::Text(input.to_owned()),
        }
    }
}

impl fmt::Display for CellValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => formatter.write_str(text),
            Self::Number(number) => write!(formatter, "{number}"),
        }
    }
}

/// A populated spreadsheet cell.
#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    /// The cell's stored value.
    pub value: CellValue,
}

impl Cell {
    /// Creates a populated cell.
    #[must_use]
    pub const fn new(value: CellValue) -> Self {
        Self { value }
    }
}

impl From<CellValue> for Cell {
    fn from(value: CellValue) -> Self {
        Self::new(value)
    }
}

#[cfg(test)]
mod tests {
    use super::{CellPosition, CellValue};

    #[test]
    fn coordinates_reach_the_representation_boundary_without_wrapping() {
        let last = CellPosition::new(u64::MAX - 1, u64::MAX - 1);
        assert!(last.is_valid());
        assert!(!CellPosition::new(u64::MAX, 0).is_valid());
        assert!(!CellPosition::new(0, u64::MAX).is_valid());
    }

    #[test]
    fn complete_numbers_are_parsed() {
        assert_eq!(
            CellValue::parse_editor_input("123"),
            CellValue::Number(123.0)
        );
        assert_eq!(
            CellValue::parse_editor_input("123.45"),
            CellValue::Number(123.45)
        );
    }

    #[test]
    fn non_numbers_remain_text() {
        assert_eq!(
            CellValue::parse_editor_input("123abc"),
            CellValue::Text("123abc".to_owned())
        );
        assert_eq!(
            CellValue::parse_editor_input(" 123"),
            CellValue::Text(" 123".to_owned())
        );
    }
}
