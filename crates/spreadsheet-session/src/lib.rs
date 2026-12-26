//! The screen's side of an open workbook.
//!
//! [`WorkbookSession`] owns the selection, the editor and a
//! [`spreadsheet_core::ViewCache`] of what the grid shows. It sends
//! [`spreadsheet_core::EngineCommand`]s to the engine, which owns the
//! workbook, and applies the engine's [`spreadsheet_core::EngineEvent`]s. It
//! depends on neither storage nor the engine, so the screen cannot block on
//! either.

#![forbid(unsafe_code)]

mod session;

pub use session::{EditSession, EditTarget, GridInput, WorkbookSession};
pub use spreadsheet_core::{CloseState, Coverage, EngineState, SelectionStats};

#[cfg(test)]
mod tests;
