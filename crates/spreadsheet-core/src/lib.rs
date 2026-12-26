//! The spreadsheet's shared vocabulary.
//!
//! Cells, chunks, row and column maps, sizes, selection and totals; the
//! messages between the screen and the engine ([`EngineCommand`],
//! [`EngineEvent`]) and between the paged sheet and storage ([`io`]); and the
//! screen's [`ViewCache`]. The crate has no windowing, graphics, storage or
//! threading code, so every other crate can depend on it.

#![forbid(unsafe_code)]

mod aggregate;
mod axis;
mod cell;
mod chunk;
mod dimensions;
mod error;
pub mod io;
mod protocol;
mod selection;
mod stats;
mod view;

pub use aggregate::{ChunkTotals, ColumnTotals, NeumaierSum, RangeTotals};
pub use axis::{AxisLayout, AxisMap, AxisRun, IdRange, Segment};
pub use cell::{
    Cell, CellId, CellPosition, CellValue, ErrorKind, SHEET_COLUMNS, SHEET_ROWS,
    format_general_number,
};
pub use chunk::{
    CellRegion, ChunkBuilder, ChunkKey, ChunkShape, ChunkSummary, DEFAULT_CHUNK_COLUMNS,
    DEFAULT_CHUNK_ROWS, DecodedChunk, LocalCellPosition,
};
pub use dimensions::{
    AxisDimensions, DEFAULT_COLUMN_WIDTH, DEFAULT_ROW_HEIGHT, DimensionAxis, SheetDimensions,
};
pub use error::SheetError;
pub use io::{ChunkWriteSnapshot, FlushId, LoadedChunk, RequestId, WorkbookMetadataSnapshot};
pub use protocol::{
    CloseState, CommandSeq, EngineCommand, EngineEvent, EngineState, Geometry, UNREADABLE_STATUS,
    ViewChunk,
};
pub use selection::{Arrow, Selection};
pub use stats::{Coverage, SelectionStats};
pub use view::{SheetView, ViewAvailability, ViewCache};
