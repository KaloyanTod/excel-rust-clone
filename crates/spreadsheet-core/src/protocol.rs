//! Messages between the screen and the engine thread.
//!
//! The engine owns the workbook. The screen sends [`EngineCommand`]s and
//! keeps a [`crate::ViewCache`] up to date from [`EngineEvent`]s. Cell edits
//! name cells by [`CellId`], so an edit lands on the cell the user saw even if
//! rows or columns were inserted or deleted before the engine received it.
//! Commands that name visible positions carry the geometry version they were
//! issued against; the engine refuses them when that version is stale.

use std::sync::Arc;

use crate::{
    Arrow, AxisMap, Cell, CellId, CellPosition, CellRegion, ChunkKey, ChunkShape, DecodedChunk,
    DimensionAxis, Selection, SelectionStats, SheetDimensions,
};

/// Status text for cells whose chunk could not be read from disk; shown by
/// the engine when it refuses a command and by the screen when it refuses an
/// edit.
pub const UNREADABLE_STATUS: &str =
    "These cells could not be read from disk and are read-only until the workbook is reopened";

/// Orders document commands. [`EngineEvent::Done`] acknowledges every
/// command up to a sequence number, whether it was applied or refused.
pub type CommandSeq = u64;

/// A request from the screen to the engine.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineCommand {
    /// What the screen shows. The engine loads the region's chunks and sends
    /// them, keeps the active cell's chunk loaded and sent, saves the active
    /// cell as the restore point, records the selection with undo steps, and
    /// keeps [`EngineEvent::SelectionStats`] current for it. `region` is
    /// `None` until the screen has laid out its grid.
    View {
        /// Visible cells, or `None` before the first layout.
        region: Option<CellRegion>,
        /// What is selected.
        selection: Selection,
    },
    /// Sets (`Some`) or clears (`None`) one cell.
    Edit {
        /// Number that [`EngineEvent::Done`] will name.
        seq: CommandSeq,
        /// The cell, by its permanent ID.
        cell: CellId,
        /// The new content, or `None` to clear the cell.
        value: Option<Cell>,
    },
    /// Clears every populated cell of a visible region as one undo step.
    Clear {
        /// Number that [`EngineEvent::Done`] will name.
        seq: CommandSeq,
        /// The visible cells to clear.
        region: CellRegion,
        /// Version of the row and column maps the command was made for.
        geometry: u64,
    },
    /// Inserts `count` rows or columns before visible index `at`.
    Insert {
        /// Number that [`EngineEvent::Done`] will name.
        seq: CommandSeq,
        /// Rows or columns.
        axis: DimensionAxis,
        /// Visible index of the first new row or column.
        at: u64,
        /// How many.
        count: u64,
        /// Version of the row and column maps the command was made for.
        geometry: u64,
    },
    /// Deletes `count` rows or columns starting at visible index `at`.
    Delete {
        /// Number that [`EngineEvent::Done`] will name.
        seq: CommandSeq,
        /// Rows or columns.
        axis: DimensionAxis,
        /// Visible index of the first one to delete.
        at: u64,
        /// How many.
        count: u64,
        /// Version of the row and column maps the command was made for.
        geometry: u64,
    },
    /// Finds the cell Ctrl+Arrow goes to from `from`. It waits its turn among
    /// the document commands, so it sees the edits sent before it. Answered by
    /// [`EngineEvent::Jumped`], unless it is refused.
    Jump {
        /// Number that [`EngineEvent::Done`] will name.
        seq: CommandSeq,
        /// The cell to start from.
        from: CellPosition,
        /// The direction.
        arrow: Arrow,
        /// Version of the row and column maps the command was made for.
        geometry: u64,
    },
    /// Sets the size of one row or column, named by ID.
    Resize {
        /// Rows or columns.
        axis: DimensionAxis,
        /// ID of the row or column.
        id: u64,
        /// New height or width, in unzoomed points.
        size: f32,
    },
    /// Undoes the last step.
    Undo {
        /// Number that [`EngineEvent::Done`] will name.
        seq: CommandSeq,
    },
    /// Redoes the step undone last.
    Redo {
        /// Number that [`EngineEvent::Done`] will name.
        seq: CommandSeq,
    },
    /// Writes pending changes without waiting for the debounce.
    Save,
    /// Finishes queued commands, saves everything durably and stops.
    Close,
}

/// What the screen holds for one chunk.
#[derive(Debug, Clone, PartialEq)]
pub enum ViewChunk {
    /// The chunk's cells. Shared with the engine until either side edits it.
    Data(Arc<DecodedChunk>),
    /// Nothing is stored for this chunk.
    Empty,
    /// The stored chunk could not be read; its cells are unknown.
    Unreadable,
}

/// Row and column maps and sizes, as the engine has them.
#[derive(Debug, Clone, PartialEq)]
pub struct Geometry {
    /// Changes whenever a row or column map changes (insert, delete, and
    /// their undo and redo), not when a size changes.
    pub version: u64,
    /// Rows and columns per chunk.
    pub shape: ChunkShape,
    /// Which row is shown where.
    pub rows: AxisMap,
    /// Which column is shown where.
    pub columns: AxisMap,
    /// Row heights and column widths.
    pub dimensions: SheetDimensions,
}

/// Progress of the engine's close protocol.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CloseState {
    /// Normal operation (a requested close may be waiting for queued
    /// commands).
    #[default]
    Open,
    /// Edits are frozen and every dirty generation is being written.
    Saving,
    /// All writes are acknowledged; waiting for the durability barrier.
    Flushing,
    /// The storage worker was asked to stop.
    Stopping,
    /// The storage worker is gone; nothing more can be saved.
    Stopped,
}

/// Engine state the screen shows or decides on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineState {
    /// Whether there is a step to undo.
    pub can_undo: bool,
    /// Whether there is a step to redo.
    pub can_redo: bool,
    /// Whether new edits are accepted (false while closing or after the
    /// storage worker is gone).
    pub accepts_edits: bool,
    /// How far closing has come.
    pub close: CloseState,
    /// Whether a close was requested and is still in progress.
    pub close_requested: bool,
    /// Commands are waiting for chunks to load.
    pub waiting: bool,
    /// Changes not yet acknowledged by storage.
    pub unsaved: bool,
    /// Chunks in memory.
    pub resident_chunks: usize,
    /// Estimated memory of those chunks.
    pub resident_bytes: usize,
    /// Chunks whose stored data could not be read.
    pub unreadable_chunks: usize,
}

/// A report from the engine to the screen.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    /// The workbook is open; select `active` and show it.
    Opened {
        /// The cell that was selected when the workbook was last saved.
        active: CellPosition,
    },
    /// New row and column maps or sizes. Sent on open and after every map
    /// change.
    Geometry(Box<Geometry>),
    /// One row or column size, after a resize.
    Resized {
        /// Rows or columns.
        axis: DimensionAxis,
        /// ID of the row or column.
        id: u64,
        /// Its height or width now.
        size: f32,
    },
    /// Chunks entering the screen's view, and chunks it should drop.
    View {
        /// Chunks that came into view or became known.
        chunks: Vec<(ChunkKey, ViewChunk)>,
        /// Chunks the screen need not keep.
        dropped: Vec<ChunkKey>,
    },
    /// Cells that changed inside chunks the screen holds.
    Cells(Vec<(CellId, Option<Cell>)>),
    /// Every command up to this sequence number is finished.
    Done(CommandSeq),
    /// Where the [`EngineCommand::Jump`] with this sequence number goes.
    Jumped {
        /// The jump's number.
        seq: CommandSeq,
        /// The cell to select.
        position: CellPosition,
    },
    /// Select this (after undo or redo) and show its active cell.
    Select(Selection),
    /// Text for the status bar.
    Status(String),
    /// What the engine can do now; sent when it changes.
    State(EngineState),
    /// Totals of the current selection; `None` for a single cell.
    SelectionStats(Option<SelectionStats>),
}
