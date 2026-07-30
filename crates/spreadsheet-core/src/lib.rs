//! Rendering-independent spreadsheet data structures.
//!
//! The crate deliberately contains no windowing or graphics dependencies. A
//! renderer can consume a sheet through [`SheetView`] without depending on its
//! concrete storage.

#![forbid(unsafe_code)]

mod cell;
mod dimensions;
mod sheet;

pub use cell::{Cell, CellPosition, CellValue};
pub use dimensions::{
    DEFAULT_COLUMN_WIDTH, DEFAULT_ROW_HEIGHT, DimensionAxis, MAX_COLUMNS, MAX_ROWS, SheetError,
};
pub use sheet::{Sheet, SheetView};
