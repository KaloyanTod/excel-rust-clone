//! Commands and completion events shared by native and future browser stores.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use spreadsheet_core::{ChunkKey, ChunkSummary, ChunkTotals, ChunkWriteSnapshot};

use crate::StorageError;

pub use spreadsheet_core::{LoadedChunk, WorkbookMetadataSnapshot};

/// Correlates a load or write completion with its submitted operation.
pub type RequestId = u64;

/// Correlates an asynchronous durability barrier with its completion.
pub type FlushId = u64;

/// A command accepted by a [`crate::StoragePort`].
#[derive(Debug, Clone)]
pub enum StorageCommand {
    /// Opens or creates the workbook at `path` and reconstructs its directory.
    Open {
        /// The file to open or create.
        path: PathBuf,
    },
    /// Loads a deduplicated batch of allocated chunks.
    LoadChunks {
        /// Number the answer will carry.
        request_id: RequestId,
        /// The view the request was made for; returned with the answer.
        view_epoch: u64,
        /// Chunks to read.
        keys: Vec<ChunkKey>,
    },
    /// Atomically writes/deletes chunk snapshots and optional matching metadata.
    WriteChunks {
        /// Number the answer will carry.
        request_id: RequestId,
        /// Chunks to write; empty ones are deleted.
        chunks: Vec<ChunkWriteSnapshot>,
        /// Metadata to write in the same transaction.
        metadata: Option<WorkbookMetadataSnapshot>,
    },
    /// Completes only after all earlier commands have finished durably.
    Flush {
        /// Number the answer will carry.
        flush_id: FlushId,
    },
    /// Stops the worker after all commands ahead of this one have completed.
    Shutdown,
}

/// A completion emitted by a storage implementation.
#[derive(Debug, Clone)]
pub enum StorageEvent {
    /// Completion of [`StorageCommand::Open`]. Boxed: it carries the whole
    /// directory and is far larger than the other events.
    Opened(Box<OpenResult>),
    /// Completion of [`StorageCommand::LoadChunks`].
    ChunksLoaded(LoadResult),
    /// Completion of [`StorageCommand::WriteChunks`].
    ChunksWritten(WriteResult),
    /// Completion of [`StorageCommand::Flush`].
    Flushed {
        /// The number of the flush.
        flush_id: FlushId,
        /// Whether everything is safely on disk.
        result: Result<(), StorageError>,
    },
    /// Final event emitted before a worker thread exits.
    WorkerStopped,
}

/// Workbook state reconstructed without decoding every allocated chunk.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenedWorkbook {
    /// Metadata is absent for a newly created workbook.
    pub metadata: Option<WorkbookMetadataSnapshot>,
    /// Keys scanned from the sparse chunks table.
    pub allocated_chunks: HashSet<ChunkKey>,
    /// Stored bounds of allocated chunks. Chunks written before summaries
    /// existed are absent and start with conservative bounds.
    pub chunk_summaries: HashMap<ChunkKey, ChunkSummary>,
    /// Stored per-column totals of allocated chunks. Chunks written before
    /// totals existed are absent, so aggregates load them instead.
    pub chunk_totals: HashMap<ChunkKey, ChunkTotals>,
}

/// Result of an open command.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenResult {
    /// Reconstructed workbook state or an owned error.
    pub result: Result<OpenedWorkbook, StorageError>,
}

/// One requested chunk whose persisted bytes could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableChunk {
    /// Which chunk.
    pub key: ChunkKey,
    /// What is wrong with it.
    pub error: StorageError,
}

/// Per-key outcome of a load batch. A corrupt chunk is reported on its own
/// and never prevents the rest of the batch from loading.
#[derive(Debug, Clone, Default)]
pub struct LoadedBatch {
    /// Keys that loaded; `data: None` confirms the key is no longer stored.
    pub chunks: Vec<LoadedChunk>,
    /// Keys whose stored bytes are invalid.
    pub unreadable: Vec<UnreadableChunk>,
}

/// Result of a batched load, retaining view epoch for stale-completion policy.
///
/// `Err` means the whole batch failed (for example, the read transaction could
/// not start) and is worth retrying later.
#[derive(Debug, Clone)]
pub struct LoadResult {
    /// The number of the request.
    pub request_id: RequestId,
    /// The view the request was made for.
    pub view_epoch: u64,
    /// What was read.
    pub result: Result<LoadedBatch, StorageError>,
}

/// Generation attempted by one atomic write command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkWriteAcknowledgement {
    /// Which chunk.
    pub key: ChunkKey,
    /// The generation that was written.
    pub generation: u64,
    /// Whether the submitted snapshot was empty and therefore deleted.
    pub deleted: bool,
}

/// Result of a batched atomic write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteResult {
    /// The number of the request.
    pub request_id: RequestId,
    /// Attempted generations; they are acknowledgements only when `result` is `Ok`.
    pub chunks: Vec<ChunkWriteAcknowledgement>,
    /// Attempted metadata generation, acknowledged only when `result` is `Ok`.
    pub metadata_generation: Option<u64>,
    /// Whether the whole batch was written; nothing is written in part.
    pub result: Result<(), StorageError>,
}
