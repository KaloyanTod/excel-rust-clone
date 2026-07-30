use std::fmt;

use thiserror::Error;

/// Maximum number of rows in a sheet.
pub const MAX_ROWS: u32 = 1_048_576;

/// Maximum number of columns in a sheet.
pub const MAX_COLUMNS: u32 = 16_384;

/// Initial height of a row in logical pixels.
pub const DEFAULT_ROW_HEIGHT: f32 = 24.0;

/// Initial width of a column in logical pixels.
pub const DEFAULT_COLUMN_WIDTH: f32 = 100.0;

/// Identifies one of the two configurable sheet dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DimensionAxis {
    /// A row height.
    Row,
    /// A column width.
    Column,
}

impl fmt::Display for DimensionAxis {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Row => formatter.write_str("row"),
            Self::Column => formatter.write_str("column"),
        }
    }
}

/// An error produced while changing sheet dimensions.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum SheetError {
    /// A row or column index was outside the finite sheet.
    #[error("{axis} index {index} is outside the supported range 0..{limit}")]
    DimensionIndexOutOfBounds {
        /// The kind of dimension being changed.
        axis: DimensionAxis,
        /// The invalid zero-based index.
        index: u32,
        /// The exclusive upper bound for the dimension.
        limit: u32,
    },

    /// A size was zero, negative, infinite, or NaN.
    #[error("{axis} size must be finite and greater than zero, got {value}")]
    InvalidDimensionSize {
        /// The kind of dimension being changed.
        axis: DimensionAxis,
        /// The rejected logical-pixel size.
        value: f32,
    },
}

pub(crate) fn validate_dimension_index(
    axis: DimensionAxis,
    index: u32,
    limit: u32,
) -> Result<(), SheetError> {
    if index < limit {
        Ok(())
    } else {
        Err(SheetError::DimensionIndexOutOfBounds { axis, index, limit })
    }
}

pub(crate) fn validate_dimension_size(axis: DimensionAxis, value: f32) -> Result<(), SheetError> {
    if value.is_finite() && value > 0.0 {
        Ok(())
    } else {
        Err(SheetError::InvalidDimensionSize { axis, value })
    }
}
