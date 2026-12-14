use std::fmt;

/// Number of visible rows on a sheet (about 4.6 × 10^18).
///
/// Row IDs from this value upward are handed out to inserted rows, so the
/// visible range never collides with them.
pub const SHEET_ROWS: u64 = 1 << 62;

/// Number of visible columns on a sheet.
pub const SHEET_COLUMNS: u64 = 1 << 62;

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

    /// Returns whether both coordinates are on the sheet.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.row < SHEET_ROWS && self.column < SHEET_COLUMNS
    }
}

/// Permanent storage address of a cell: its row ID and column ID.
///
/// IDs do not change when rows or columns are inserted or deleted; an
/// [`crate::AxisMap`] per axis translates them to visible positions.
/// `u64::MAX` is reserved as an exclusive boundary.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CellId {
    /// Row ID.
    pub row: u64,
    /// Column ID.
    pub column: u64,
}

impl CellId {
    #[must_use]
    pub const fn new(row: u64, column: u64) -> Self {
        Self { row, column }
    }

    /// Returns whether both IDs are below the reserved boundary.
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
    /// Spellings that Rust parses as non-finite floats (`"nan"`, `"inf"`,
    /// `"1e400"`) are kept as text so a cell never stores NaN or infinity.
    #[must_use]
    pub fn parse_editor_input(input: &str) -> Self {
        match input.parse::<f64>() {
            Ok(number) if number.is_finite() => Self::Number(number),
            Ok(_) | Err(_) => Self::Text(input.to_owned()),
        }
    }

    /// Returns the text shown in the grid and placed in an editor buffer.
    ///
    /// Numbers use [`format_general_number`]; text is returned unchanged.
    #[must_use]
    pub fn display_text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Number(number) => format_general_number(*number),
        }
    }

    /// Returns whether the value is numeric.
    #[must_use]
    pub const fn is_number(&self) -> bool {
        matches!(self, Self::Number(_))
    }
}

/// Formats a number like a spreadsheet "General" format.
///
/// Values are rounded to 15 significant digits, so binary artifacts such as
/// `0.1 + 0.2` display as `0.3`. Exponents from -9 to 14 use plain notation;
/// others use `1.5E+20` notation. Non-finite values display as `#NUM!`.
#[must_use]
pub fn format_general_number(value: f64) -> String {
    if !value.is_finite() {
        return "#NUM!".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    let scientific = format!("{value:.14e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let Ok(exponent) = exponent.parse::<i32>() else {
        return scientific;
    };
    if (-9..15).contains(&exponent) {
        scientific
            .parse::<f64>()
            .map_or(scientific, |rounded| format!("{rounded}"))
    } else {
        let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{mantissa}E{sign}{:02}", exponent.unsigned_abs())
    }
}

impl fmt::Display for CellValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => formatter.write_str(text),
            Self::Number(number) => formatter.write_str(&format_general_number(*number)),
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
    use super::{CellId, CellPosition, CellValue, SHEET_COLUMNS, SHEET_ROWS};

    #[test]
    fn visible_coordinates_end_at_the_sheet_limits() {
        assert_eq!(SHEET_ROWS, 1 << 62);
        assert_eq!(SHEET_COLUMNS, 1 << 62);
        assert!(CellPosition::new(SHEET_ROWS - 1, SHEET_COLUMNS - 1).is_valid());
        assert!(!CellPosition::new(SHEET_ROWS, 0).is_valid());
        assert!(!CellPosition::new(0, SHEET_COLUMNS).is_valid());
    }

    #[test]
    fn storage_ids_extend_past_the_visible_limits() {
        assert!(CellId::new(SHEET_ROWS + 7, u64::MAX - 1).is_valid());
        assert!(!CellId::new(u64::MAX, 0).is_valid());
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
    fn non_finite_spellings_remain_text() {
        for input in ["nan", "NaN", "inf", "-inf", "infinity", "1e400"] {
            assert_eq!(
                CellValue::parse_editor_input(input),
                CellValue::Text(input.to_owned()),
                "{input} must not become a non-finite number"
            );
        }
    }

    #[test]
    fn numbers_display_with_fifteen_significant_digits() {
        let cases = [
            (0.1 + 0.2, "0.3"),
            (123.45, "123.45"),
            (-0.0, "0"),
            (0.0, "0"),
            (1.0 / 3.0, "0.333333333333333"),
            (100.0, "100"),
            (123_456_789_012_345.0, "123456789012345"),
            (1e15, "1E+15"),
            (1.5e20, "1.5E+20"),
            (-2.5e-12, "-2.5E-12"),
            (0.000_000_001, "0.000000001"),
            (f64::NAN, "#NUM!"),
            (f64::INFINITY, "#NUM!"),
        ];
        for (value, expected) in cases {
            assert_eq!(
                CellValue::Number(value).display_text(),
                expected,
                "{value:e}"
            );
        }
        assert_eq!(
            CellValue::Text("as typed".to_owned()).display_text(),
            "as typed"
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
