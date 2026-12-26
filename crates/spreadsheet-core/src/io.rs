//! Messages between the paged sheet and the storage worker.

use std::sync::Arc;

use crate::{AxisLayout, CellPosition, ChunkKey, ChunkShape, DecodedChunk, IdRange};

/// Correlates a model plan with one storage completion.
pub type RequestId = u64;

/// Correlates an explicit asynchronous durability barrier.
pub type FlushId = u64;

/// One immutable chunk generation handed to a storage worker.
#[derive(Debug, Clone)]
pub struct ChunkWriteSnapshot {
    /// Which chunk.
    pub key: ChunkKey,
    /// The sheet's count of changes to this chunk, repeated in the answer.
    pub generation: u64,
    /// Its cells; empty means the stored chunk is deleted.
    pub data: Arc<DecodedChunk>,
}

/// One loaded key; `None` confirms it disappeared from persistence.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedChunk {
    /// Which chunk.
    pub key: ChunkKey,
    /// Its cells, or `None` if nothing is stored any more.
    pub data: Option<Arc<DecodedChunk>>,
}

/// Immutable metadata handed to persistence rather than serializing live state.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkbookMetadataSnapshot {
    /// UI-side dirty generation; codecs intentionally do not serialize it.
    pub generation: u64,
    /// Rows and columns per chunk; fixed when the workbook is created.
    pub chunk_shape: ChunkShape,
    /// Selection restore point. It is view state: it is written only as part
    /// of document metadata writes and on close.
    pub active_cell: CellPosition,
    /// Number of filled cells.
    pub populated_cell_count: u64,
    /// Height of rows without a custom one.
    pub default_row_height: f32,
    /// Width of columns without a custom one.
    pub default_column_width: f32,
    /// Custom row heights keyed by row ID.
    pub row_height_overrides: Vec<(u64, f32)>,
    /// Custom column widths keyed by column ID.
    pub column_width_overrides: Vec<(u64, f32)>,
    /// Visible row ↔ row ID map.
    pub row_layout: AxisLayout,
    /// Visible column ↔ column ID map.
    pub column_layout: AxisLayout,
    /// Deleted row IDs whose stored cells await reclamation.
    pub detached_rows: Vec<IdRange>,
    /// Deleted column IDs whose stored cells await reclamation.
    pub detached_columns: Vec<IdRange>,
}
