//! UI-agnostic workbook session.
//!
//! [`WorkbookSession`] sits between a GUI shell and the storage worker. It
//! owns the paged sheet, selection, editing, undo history, debounced
//! writeback with retry backoff, and the close protocol, so all of that is
//! testable without a window.

#![forbid(unsafe_code)]

mod backoff;
mod history;
mod session;
mod stats;

pub use session::{CloseState, EditSession, EditTarget, SessionConfig, WorkbookSession};
pub use stats::{Coverage, SelectionStats};

#[cfg(test)]
mod tests;
