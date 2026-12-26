//! The engine's paged sheet: a decoded chunk cache and non-blocking I/O plans.
//!
//! Only the engine thread mutates this state. Missing directory entries
//! are confirmed-empty chunks and never cause reads. Missing resident entries
//! whose keys are allocated are loading—not empty—and cannot be mutated.
//!
//! # Invariants
//!
//! - Missing cells and chunks are completely default and consume no padding.
//! - Chunks appear on the first populated cell and persisted empty generations
//!   delete them after acknowledgement.
//! - `SheetView::cell` is cache-only; storage and codec work never occurs while
//!   rendering.
//! - The engine thread is the sole owner and mutator of cache and sheet state.
//! - Frame-visible and interaction-required chunks are protected from eviction.
//! - Dirty chunks remain resident until their exact generation is acknowledged;
//!   stale acknowledgements cannot clean newer data.
//! - Allocated non-resident chunks must load before mutation, so unknown data is
//!   never interpreted as empty. Chunks that fail to decode are quarantined as
//!   unreadable: they are never re-requested, never edited, and never written.
//! - A failed read batch is deferred until the owner explicitly retries it, so
//!   a persistent storage failure cannot become a hot request loop.
//! - Selection is view state. Only a lazily persisted restore point is kept
//!   here, and moving it never schedules a write by itself.
//! - Public methods take visible positions; chunks, cells and custom sizes are
//!   keyed by permanent row and column IDs. Inserting or deleting rows or
//!   columns rewrites only the [`spreadsheet_core::AxisMap`]s, never stored chunks.
//! - Coordinate math is checked or saturating and never wraps.

#![forbid(unsafe_code)]

mod directory;
mod sheet;
mod types;

pub use directory::ChunkDirectory;
pub use sheet::{Jump, JumpStep, VirtualSheet};
pub use types::{
    CacheConfig, CellAvailability, CellChange, ChunkCacheStats, LoadPlan, MutationOutcome,
    PrepareRegionStats, RangeAggregate, ReclaimStep, StructureEdit, WritebackPlan,
};
