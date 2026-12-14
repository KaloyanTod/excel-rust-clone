//! Backend-neutral persistence for sparse spreadsheet chunks.
//!
//! A missing cell record is a default empty cell, and a missing chunk record
//! means the entire logical chunk is empty. Consequently, empty padding is
//! never serialized. Native database and codec work is performed by the
//! dedicated worker; render and application threads only submit commands and
//! receive completion events.

#![forbid(unsafe_code)]

mod codec;
mod command;
mod memory;

#[cfg(not(target_arch = "wasm32"))]
mod native_worker;
#[cfg(not(target_arch = "wasm32"))]
mod redb_backend;

pub use codec::{
    ChunkIndexEntry, CodecConfig, DEFAULT_MAX_DECOMPRESSED_CHUNK_BYTES, decode_chunk,
    decode_chunk_index_entry, decode_chunk_with_config, decode_metadata, encode_chunk,
    encode_chunk_index_entry, encode_metadata,
};
pub use command::{
    ChunkWriteAcknowledgement, FlushId, LoadResult, LoadedBatch, LoadedChunk, OpenResult,
    OpenedWorkbook, RequestId, StorageCommand, StorageEvent, UnreadableChunk,
    WorkbookMetadataSnapshot, WriteResult,
};
pub use memory::{MemoryStorage, MemoryStorageOptions};
#[cfg(not(target_arch = "wasm32"))]
pub use native_worker::{
    NativeStorage, NativeWorkerHandle, spawn_native_worker, spawn_native_worker_for_path,
};
#[cfg(not(target_arch = "wasm32"))]
pub use redb_backend::{decode_chunk_key, encode_chunk_key};

use spreadsheet_core::ChunkKey;
use thiserror::Error;

/// A persistence or worker failure represented entirely by owned data so it
/// can cross the native worker boundary.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StorageError {
    /// Opening or creating a workbook failed.
    #[error("failed to open workbook: {0}")]
    Open(String),
    /// A database transaction failed.
    #[error("storage transaction failed: {0}")]
    Transaction(String),
    /// Serialization of trusted in-memory state failed.
    #[error("codec failed: {0}")]
    Codec(String),
    /// Compression of trusted in-memory state failed.
    #[error("compression failed: {0}")]
    Compression(String),
    /// Persisted workbook metadata is invalid.
    #[error("corrupt workbook metadata: {0}")]
    CorruptMetadata(String),
    /// A persisted chunk is invalid.
    #[error("corrupt chunk {key:?}: {reason}")]
    CorruptChunk {
        /// The key whose value could not be decoded.
        key: ChunkKey,
        /// An owned diagnostic suitable for cross-thread transport.
        reason: String,
    },
    /// A command or event channel is no longer connected.
    #[error("storage worker disconnected")]
    WorkerDisconnected,
    /// A persistence DTO uses a schema newer than this implementation.
    #[error("unsupported schema version {found}; supported version is {supported}")]
    UnsupportedSchema {
        /// Version found on disk.
        found: u32,
        /// Latest version understood by this implementation.
        supported: u32,
    },
}

/// A failure to enqueue a non-blocking storage command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum StorageSubmitError {
    /// The storage implementation can no longer accept commands.
    #[error("storage worker disconnected")]
    WorkerDisconnected,
}

/// Non-blocking, backend-neutral application boundary for persistence.
pub trait StoragePort {
    /// Enqueues a command without performing database or codec work inline.
    fn submit(&self, command: StorageCommand) -> Result<(), StorageSubmitError>;
}
