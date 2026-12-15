//! Rendering-independent spreadsheet data structures.
//!
//! The crate deliberately contains no windowing or graphics dependencies. A
//! renderer can consume a sheet through [`SheetView`] without depending on its
//! concrete storage.

#![forbid(unsafe_code)]

mod aggregate;
mod axis;
mod cell;
mod chunk;
mod dimensions;
mod error;
mod protocol;
mod selection;
mod sheet;
mod stats;
mod view;
mod virtual_sheet;

pub use aggregate::{ChunkTotals, ColumnTotals, NeumaierSum, RangeAggregate, RangeTotals};
pub use axis::{AxisLayout, AxisMap, AxisRun, IdRange, Segment};
pub use cell::{
    Cell, CellId, CellPosition, CellValue, ColumnIndex, ErrorKind, RowIndex, SHEET_COLUMNS,
    SHEET_ROWS, format_general_number,
};
pub use chunk::{
    CellRegion, ChunkDirectory, ChunkKey, ChunkShape, ChunkSummary, DEFAULT_CHUNK_COLUMNS,
    DEFAULT_CHUNK_ROWS, DecodedChunk, LocalCellPosition,
};
pub use dimensions::{
    AxisDimensions, DEFAULT_COLUMN_WIDTH, DEFAULT_ROW_HEIGHT, DimensionAxis, SheetDimensions,
};
pub use error::SheetError;
pub use protocol::{
    CloseState, CommandSeq, EngineCommand, EngineEvent, EngineState, Geometry, ViewChunk,
};
pub use selection::Selection;
pub use sheet::{Sheet, SheetView};
pub use stats::{Coverage, SelectionStats};
pub use view::{ViewAvailability, ViewCache};
pub use virtual_sheet::{
    CacheConfig, CellAvailability, CellChange, ChunkCacheStats, ChunkWriteSnapshot, FlushId,
    LoadPlan, LoadedChunk, MutationOutcome, PrepareRegionStats, ReclaimStep, RequestId,
    StructureEdit, VirtualSheet, WorkbookMetadataSnapshot, WritebackPlan,
};
