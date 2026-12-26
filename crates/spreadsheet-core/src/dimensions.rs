//! Row heights and column widths: a default and the few that differ from it,
//! by row or column ID.

use std::{collections::BTreeMap, fmt};

use crate::SheetError;

/// Initial height of a row in logical pixels.
pub const DEFAULT_ROW_HEIGHT: f32 = 24.0;

/// Initial width of a column in logical pixels.
pub const DEFAULT_COLUMN_WIDTH: f32 = 100.0;

/// Identifies one of the two configurable sheet dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

/// Sparse sizes for one unbounded logical axis.
#[derive(Debug, Clone, PartialEq)]
pub struct AxisDimensions {
    default_size: f32,
    overrides: BTreeMap<u64, f32>,
}

impl AxisDimensions {
    /// Creates an axis with no sparse overrides.
    pub fn new(axis: DimensionAxis, default_size: f32) -> Result<Self, SheetError> {
        validate_dimension_size(axis, default_size)?;
        Ok(Self {
            default_size,
            overrides: BTreeMap::new(),
        })
    }

    /// Reconstructs an axis from validated persistent metadata.
    pub fn from_parts(
        axis: DimensionAxis,
        default_size: f32,
        overrides: impl IntoIterator<Item = (u64, f32)>,
    ) -> Result<Self, SheetError> {
        let mut dimensions = Self::new(axis, default_size)?;
        for (index, size) in overrides {
            validate_dimension_size(axis, size)?;
            if size != default_size {
                let _ = dimensions.overrides.insert(index, size);
            }
        }
        Ok(dimensions)
    }

    /// Returns the size inherited by indices without an override.
    #[must_use]
    pub const fn default_size(&self) -> f32 {
        self.default_size
    }

    /// Returns the effective size at `index`.
    #[must_use]
    pub fn size(&self, index: u64) -> f32 {
        self.overrides
            .get(&index)
            .copied()
            .unwrap_or(self.default_size)
    }

    /// Returns the explicitly stored size at `index`.
    #[must_use]
    pub fn custom_size(&self, index: u64) -> Option<f32> {
        self.overrides.get(&index).copied()
    }

    /// Returns the sorted sparse overrides.
    #[must_use]
    pub const fn overrides(&self) -> &BTreeMap<u64, f32> {
        &self.overrides
    }

    /// Changes the default and removes now-redundant overrides.
    pub fn set_default(&mut self, axis: DimensionAxis, size: f32) -> Result<bool, SheetError> {
        validate_dimension_size(axis, size)?;
        let old_default = self.default_size;
        let old_len = self.overrides.len();
        self.default_size = size;
        self.overrides.retain(|_, custom| *custom != size);
        Ok(old_default != size || old_len != self.overrides.len())
    }

    /// Sets or removes one sparse override.
    pub fn set(&mut self, axis: DimensionAxis, index: u64, size: f32) -> Result<bool, SheetError> {
        validate_dimension_size(axis, size)?;
        if size == self.default_size {
            Ok(self.overrides.remove(&index).is_some())
        } else if self.overrides.get(&index).copied() == Some(size) {
            Ok(false)
        } else {
            let _ = self.overrides.insert(index, size);
            Ok(true)
        }
    }

    /// Removes one sparse override.
    pub fn reset(&mut self, index: u64) -> bool {
        self.overrides.remove(&index).is_some()
    }
}

/// Row and column dimensions kept resident as workbook metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct SheetDimensions {
    rows: AxisDimensions,
    columns: AxisDimensions,
}

impl SheetDimensions {
    /// Creates dimensions with custom defaults and no overrides.
    pub fn new(default_row_height: f32, default_column_width: f32) -> Result<Self, SheetError> {
        Ok(Self {
            rows: AxisDimensions::new(DimensionAxis::Row, default_row_height)?,
            columns: AxisDimensions::new(DimensionAxis::Column, default_column_width)?,
        })
    }

    /// Reconstructs dimensions from sorted or unsorted sparse metadata.
    pub fn from_parts(
        default_row_height: f32,
        default_column_width: f32,
        row_height_overrides: impl IntoIterator<Item = (u64, f32)>,
        column_width_overrides: impl IntoIterator<Item = (u64, f32)>,
    ) -> Result<Self, SheetError> {
        Ok(Self {
            rows: AxisDimensions::from_parts(
                DimensionAxis::Row,
                default_row_height,
                row_height_overrides,
            )?,
            columns: AxisDimensions::from_parts(
                DimensionAxis::Column,
                default_column_width,
                column_width_overrides,
            )?,
        })
    }

    /// Returns all row dimensions.
    #[must_use]
    pub const fn rows(&self) -> &AxisDimensions {
        &self.rows
    }

    /// Returns all column dimensions.
    #[must_use]
    pub const fn columns(&self) -> &AxisDimensions {
        &self.columns
    }

    /// Returns a row's effective height.
    #[must_use]
    pub fn row_height(&self, row: u64) -> f32 {
        self.rows.size(row)
    }

    /// Returns a column's effective width.
    #[must_use]
    pub fn column_width(&self, column: u64) -> f32 {
        self.columns.size(column)
    }

    /// Row heights, for changing them.
    pub fn rows_mut(&mut self) -> &mut AxisDimensions {
        &mut self.rows
    }

    /// Column widths, for changing them.
    pub fn columns_mut(&mut self) -> &mut AxisDimensions {
        &mut self.columns
    }
}

impl Default for SheetDimensions {
    fn default() -> Self {
        Self {
            rows: AxisDimensions {
                default_size: DEFAULT_ROW_HEIGHT,
                overrides: BTreeMap::new(),
            },
            columns: AxisDimensions {
                default_size: DEFAULT_COLUMN_WIDTH,
                overrides: BTreeMap::new(),
            },
        }
    }
}

/// Refuses sizes that are zero, negative, infinite or NaN.
pub(crate) fn validate_dimension_size(axis: DimensionAxis, value: f32) -> Result<(), SheetError> {
    if value.is_finite() && value > 0.0 {
        Ok(())
    } else {
        Err(SheetError::InvalidDimensionSize { axis, value })
    }
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_COLUMN_WIDTH, DEFAULT_ROW_HEIGHT, SheetDimensions};
    use crate::SheetError;

    #[test]
    fn u64_overrides_are_sparse_and_sorted() {
        let mut dimensions = SheetDimensions::default();
        assert!(
            dimensions
                .rows_mut()
                .set(super::DimensionAxis::Row, u64::MAX - 1, 31.0)
                .unwrap_or(false)
        );
        assert!(
            dimensions
                .rows_mut()
                .set(super::DimensionAxis::Row, 5_000_000, 30.0)
                .unwrap_or(false)
        );

        assert_eq!(dimensions.row_height(0), DEFAULT_ROW_HEIGHT);
        assert_eq!(dimensions.row_height(5_000_000), 30.0);
        assert_eq!(
            dimensions
                .rows()
                .overrides()
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![5_000_000, u64::MAX - 1]
        );
        assert_eq!(dimensions.column_width(u64::MAX - 1), DEFAULT_COLUMN_WIDTH);
    }

    #[test]
    fn all_sizes_are_validated_during_reconstruction() {
        let result = SheetDimensions::from_parts(24.0, 100.0, [(3, f32::NAN)], []);
        assert!(matches!(
            result,
            Err(SheetError::InvalidDimensionSize { .. })
        ));
    }
}
