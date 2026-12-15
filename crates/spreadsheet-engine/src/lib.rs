//! The workbook engine.
//!
//! [`Engine`] owns everything authoritative about an open workbook: the
//! paged sheet, undo history, the queue of document commands, writeback and
//! the close protocol. The screen talks to it only through
//! [`spreadsheet_core::EngineCommand`] and [`spreadsheet_core::EngineEvent`],
//! so the engine can run on its own thread and the screen never waits for it.

#![forbid(unsafe_code)]

mod backoff;
mod engine;
mod history;
mod thread;

pub use engine::{Engine, EngineConfig};
pub use thread::{EngineHandle, StorageEvents, StorageStart, spawn_engine};

#[cfg(test)]
mod tests;
