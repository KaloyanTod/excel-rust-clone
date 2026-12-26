//! Cell positions, cell values, and how typed text becomes a value.
//!
//! [`CellPosition`] is what the user sees and changes when rows move;
//! [`CellId`] is where a cell is stored and never changes.

use std::fmt;

/// Number of visible rows on a sheet (about 4.6 × 10^18).
///
/// Row IDs from this value upward are handed out to inserted rows, so the
/// visible range never collides with them.
pub const SHEET_ROWS: u64 = 1 << 62;

/// Number of visible columns on a sheet.
pub const SHEET_COLUMNS: u64 = 1 << 62;

/// A zero-based location in a spreadsheet.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CellPosition {
    /// The zero-based row index.
    pub row: u64,
    /// The zero-based column index.
    pub column: u64,
}

impl CellPosition {
    /// Creates a cell position from zero-based row and column indices.
    #[must_use]
    pub const fn new(row: u64, column: u64) -> Self {
        Self { row, column }
    }

    /// Reads a cell name such as `B12`, `cn7` or `$A$1`.
    #[must_use]
    pub fn from_a1(name: &str) -> Option<Self> {
        let name = name.trim();
        let name = name.strip_prefix('$').unwrap_or(name);
        let (letters, row) = name.split_at(name.find(|c: char| !c.is_ascii_alphabetic())?);
        let row = row.strip_prefix('$').unwrap_or(row);
        if letters.is_empty() || !row.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let column = letters.bytes().try_fold(0_u64, |column, letter| {
            let digit = u64::from(letter.to_ascii_uppercase() - b'A') + 1;
            column.checked_mul(26)?.checked_add(digit)
        })?;
        let row = row.parse::<u64>().ok()?;
        let position = Self::new(row.checked_sub(1)?, column - 1);
        position.is_valid().then_some(position)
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
    /// Creates an address from a row ID and a column ID.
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

/// A spreadsheet error value, as shown in a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ErrorKind {
    /// `#DIV/0!`
    DivZero,
    /// `#N/A`
    NotAvailable,
    /// `#NAME?`
    Name,
    /// `#NULL!`
    Null,
    /// `#NUM!`
    Num,
    /// `#REF!`
    Ref,
    /// `#VALUE!`
    Value,
    /// `#SPILL!`
    Spill,
    /// `#CALC!`
    Calc,
    /// `#CYCLE!`
    Cycle,
}

impl ErrorKind {
    /// Every error kind, in code order.
    pub const ALL: [Self; 10] = [
        Self::DivZero,
        Self::NotAvailable,
        Self::Name,
        Self::Null,
        Self::Num,
        Self::Ref,
        Self::Value,
        Self::Spill,
        Self::Calc,
        Self::Cycle,
    ];

    /// The text shown in a cell and accepted when typed.
    #[must_use]
    pub const fn literal(self) -> &'static str {
        match self {
            Self::DivZero => "#DIV/0!",
            Self::NotAvailable => "#N/A",
            Self::Name => "#NAME?",
            Self::Null => "#NULL!",
            Self::Num => "#NUM!",
            Self::Ref => "#REF!",
            Self::Value => "#VALUE!",
            Self::Spill => "#SPILL!",
            Self::Calc => "#CALC!",
            Self::Cycle => "#CYCLE!",
        }
    }

    /// Recognizes a typed error literal, ignoring letter case.
    #[must_use]
    pub fn from_literal(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.literal().eq_ignore_ascii_case(text))
    }

    /// Stable code used by the file format. Never renumber.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::DivZero => 1,
            Self::NotAvailable => 2,
            Self::Name => 3,
            Self::Null => 4,
            Self::Num => 5,
            Self::Ref => 6,
            Self::Value => 7,
            Self::Spill => 8,
            Self::Calc => 9,
            Self::Cycle => 10,
        }
    }

    /// Inverse of [`Self::code`].
    #[must_use]
    pub fn from_code(code: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.code() == code)
    }
}

/// A value stored in a cell.
#[derive(Debug, Clone, PartialEq)]
pub enum CellValue {
    /// Uninterpreted text.
    Text(String),
    /// A finite numeric value.
    Number(f64),
    /// `TRUE` or `FALSE`.
    Bool(bool),
    /// An error value such as `#N/A`.
    Error(ErrorKind),
}

impl CellValue {
    /// Interprets a complete editor buffer the way Excel does.
    ///
    /// - A leading apostrophe forces text; the apostrophe is not stored.
    /// - `TRUE` and `FALSE`, in any letter case, are booleans.
    /// - Error literals such as `#N/A`, in any letter case, are errors.
    /// - Finite numbers are numbers. Spellings that Rust parses as
    ///   non-finite floats (`"nan"`, `"inf"`, `"1e400"`) stay text.
    /// - Anything else is text. The input is not trimmed, so `" 12"` stays
    ///   text rather than silently changing what the user entered.
    #[must_use]
    pub fn parse_editor_input(input: &str) -> Self {
        if let Some(text) = input.strip_prefix('\'') {
            return Self::Text(text.to_owned());
        }
        if input.eq_ignore_ascii_case("TRUE") {
            return Self::Bool(true);
        }
        if input.eq_ignore_ascii_case("FALSE") {
            return Self::Bool(false);
        }
        if let Some(kind) = ErrorKind::from_literal(input) {
            return Self::Error(kind);
        }
        match input.parse::<f64>() {
            Ok(number) if number.is_finite() => Self::Number(number),
            Ok(_) | Err(_) => Self::Text(input.to_owned()),
        }
    }

    /// Returns the text shown in the grid.
    ///
    /// Numbers use [`format_general_number`], booleans read `TRUE`/`FALSE`,
    /// errors show their literal, and text is returned unchanged.
    #[must_use]
    pub fn display_text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Number(number) => format_general_number(*number),
            Self::Bool(true) => "TRUE".to_owned(),
            Self::Bool(false) => "FALSE".to_owned(),
            Self::Error(kind) => kind.literal().to_owned(),
        }
    }

    /// Returns the text placed in an editor, which
    /// [`Self::parse_editor_input`] turns back into this value.
    ///
    /// Text that would otherwise be read as another type (`"123"`, `"TRUE"`,
    /// `"#N/A"`), empty text, and text starting with an apostrophe get a
    /// leading apostrophe, as in Excel's formula bar.
    #[must_use]
    pub fn input_text(&self) -> String {
        match self {
            Self::Text(text) => {
                let ambiguous = text.is_empty()
                    || text.starts_with('\'')
                    || !matches!(Self::parse_editor_input(text), Self::Text(_));
                if ambiguous {
                    format!("'{text}")
                } else {
                    text.clone()
                }
            }
            _ => self.display_text(),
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
            other => formatter.write_str(&other.display_text()),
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

    /// Types editor input the way Excel does; empty input clears the cell.
    #[must_use]
    pub fn from_input(input: &str) -> Option<Self> {
        (!input.is_empty()).then(|| Self::new(CellValue::parse_editor_input(input)))
    }
}

impl From<CellValue> for Cell {
    fn from(value: CellValue) -> Self {
        Self::new(value)
    }
}

#[cfg(test)]
mod tests {
    use super::{CellId, CellPosition, CellValue, ErrorKind, SHEET_COLUMNS, SHEET_ROWS};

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
    fn booleans_parse_in_any_case() {
        for (input, expected) in [("TRUE", true), ("false", false), ("True", true)] {
            assert_eq!(
                CellValue::parse_editor_input(input),
                CellValue::Bool(expected)
            );
        }
        assert_eq!(
            CellValue::parse_editor_input("TRUEX"),
            CellValue::Text("TRUEX".to_owned())
        );
    }

    #[test]
    fn error_literals_parse_in_any_case() {
        assert_eq!(
            CellValue::parse_editor_input("#DIV/0!"),
            CellValue::Error(ErrorKind::DivZero)
        );
        assert_eq!(
            CellValue::parse_editor_input("#n/a"),
            CellValue::Error(ErrorKind::NotAvailable)
        );
        for kind in ErrorKind::ALL {
            assert_eq!(
                CellValue::parse_editor_input(kind.literal()),
                CellValue::Error(kind)
            );
        }
        assert_eq!(
            CellValue::parse_editor_input("#NOPE!"),
            CellValue::Text("#NOPE!".to_owned())
        );
    }

    #[test]
    fn a_leading_apostrophe_forces_text_and_is_not_stored() {
        for (input, stored) in [
            ("'123", "123"),
            ("'TRUE", "TRUE"),
            ("'#N/A", "#N/A"),
            ("'", ""),
            ("''quoted", "'quoted"),
        ] {
            assert_eq!(
                CellValue::parse_editor_input(input),
                CellValue::Text(stored.to_owned()),
                "{input}"
            );
        }
    }

    #[test]
    fn every_type_has_display_text() {
        assert_eq!(CellValue::Bool(true).display_text(), "TRUE");
        assert_eq!(CellValue::Bool(false).display_text(), "FALSE");
        assert_eq!(CellValue::Error(ErrorKind::Num).display_text(), "#NUM!");
        assert_eq!(CellValue::Text("123".to_owned()).display_text(), "123");
    }

    #[test]
    fn edit_text_round_trips_through_the_parser() {
        let values = [
            CellValue::Text("plain".to_owned()),
            CellValue::Text("123".to_owned()),
            CellValue::Text("TRUE".to_owned()),
            CellValue::Text("#N/A".to_owned()),
            CellValue::Text("'quoted".to_owned()),
            CellValue::Text(String::new()),
            CellValue::Number(0.5),
            CellValue::Number(-12.25),
            CellValue::Bool(false),
            CellValue::Error(ErrorKind::Ref),
        ];
        for value in values {
            let typed = value.input_text();
            assert_eq!(CellValue::parse_editor_input(&typed), value, "{typed:?}");
        }
        assert_eq!(CellValue::Text("123".to_owned()).input_text(), "'123");
        assert_eq!(CellValue::Text("plain".to_owned()).input_text(), "plain");
    }

    #[test]
    fn error_codes_are_stable_and_distinct() {
        let mut codes = ErrorKind::ALL.map(ErrorKind::code).to_vec();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), ErrorKind::ALL.len());
        for kind in ErrorKind::ALL {
            assert_eq!(ErrorKind::from_code(kind.code()), Some(kind));
        }
        assert_eq!(ErrorKind::from_code(0), None);
        assert_eq!(ErrorKind::DivZero.code(), 1);
        assert_eq!(ErrorKind::Cycle.code(), 10);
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

    #[test]
    fn cell_names_are_read_as_typed() {
        let at = |row, column| Some(CellPosition::new(row, column));
        for (name, expected) in [
            ("A1", at(0, 0)),
            ("b12", at(11, 1)),
            ("Z1", at(0, 25)),
            ("AA1", at(0, 26)),
            ("CN100", at(99, 91)),
            ("$C$3", at(2, 2)),
            ("C$3", at(2, 2)),
            ("  XFD1048576 ", at(1_048_575, 16_383)),
            ("A4611686018427387904", at(SHEET_ROWS - 1, 0)),
        ] {
            assert_eq!(CellPosition::from_a1(name), expected, "{name:?}");
        }
    }

    #[test]
    fn names_of_no_cell_are_refused() {
        for name in [
            "",
            " ",
            "A",
            "7",
            "A0",
            "A-1",
            "A+1",
            "1A",
            "A1B",
            "A 1",
            "$",
            "$$A1",
            "A$$1",
            "A1$",
            "A1.5",
            "\u{c4}1",
            "A\u{661}",
            // One past the last row, and far past the last column.
            "A4611686018427387905",
            "A99999999999999999999999",
            "ZZZZZZZZZZZZZZ1",
            "ZZZZZZZZZZZZZZZZZZZZZZZZ1",
        ] {
            assert_eq!(CellPosition::from_a1(name), None, "{name:?}");
        }
    }
}
