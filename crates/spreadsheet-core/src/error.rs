//! Errors of the sheet itself. Storage has its own (`StorageError`).

use thiserror::Error;

use crate::{ChunkKey, ChunkShape, DimensionAxis, LocalCellPosition};

/// An error produced by spreadsheet model operations.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum SheetError {
    /// A size was zero, negative, infinite, or NaN.
    #[error("{axis} size must be finite and greater than zero, got {value}")]
    InvalidDimensionSize {
        /// The kind of dimension being changed.
        axis: DimensionAxis,
        /// The rejected logical-pixel size.
        value: f32,
    },

    /// At least one chunk dimension was zero.
    #[error("chunk dimensions must be non-zero, got {rows} x {columns}")]
    InvalidChunkShape {
        /// Logical rows per chunk.
        rows: u32,
        /// Logical columns per chunk.
        columns: u32,
    },

    /// A local coordinate was outside its chunk shape.
    #[error("local position {local:?} is outside chunk shape {shape:?}")]
    LocalPositionOutOfBounds {
        /// The invalid local coordinate.
        local: LocalCellPosition,
        /// The expected shape.
        shape: ChunkShape,
    },

    /// A region's start boundary was after its end boundary.
    #[error("cell region start boundaries must not exceed end boundaries")]
    InvalidCellRegion,

    /// Checked coordinate arithmetic could not be represented.
    #[error("coordinate arithmetic overflow")]
    CoordinateOverflow,

    /// Existing data must be loaded before mutation.
    #[error("chunk {0:?} must be loaded before mutation")]
    ChunkNotReady(ChunkKey),

    /// Persisted data exists but could not be decoded; it is read-only.
    #[error("chunk {0:?} could not be read and is read-only until the workbook is reopened")]
    ChunkUnreadable(ChunkKey),

    /// An insert or delete range does not fit on the axis.
    #[error("{count} rows or columns at index {at} do not fit on the sheet")]
    AxisRangeOutOfBounds {
        /// First visible index of the operation.
        at: u64,
        /// Number of indices inserted or deleted.
        count: u64,
    },

    /// An insert would push content past the last row or column.
    #[error("inserting here would push data past the last {axis} of the sheet")]
    ContentWouldLeaveSheet {
        /// The axis being inserted into.
        axis: DimensionAxis,
    },

    /// Persisted row or column map is inconsistent.
    #[error("invalid row or column map: {0}")]
    InvalidAxisLayout(String),

    /// The workbook directory and metadata are not ready.
    #[error("workbook is not open")]
    WorkbookNotOpen,

    /// The workbook is closing and no longer accepts edits.
    #[error("workbook is closing")]
    WorkbookClosing,
}
