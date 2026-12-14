//! Infinite-sheet viewport geometry and egui grid painting.
//!
//! The crate creates no window, surface or GPU resources. The controller
//! keeps the logical viewport and zoom, prepares the visible layout from the
//! cache-only [`spreadsheet_core::SheetView`], and paints it with egui shapes
//! into whatever painter the shell provides.

#![forbid(unsafe_code)]

mod controller;
pub mod geometry;
mod paint;

pub use controller::{FrameMetrics, RendererController};
pub use geometry::{
    AxisCellLayout, COLUMN_HEADER_HEIGHT, ColumnLabelError, ROW_HEADER_WIDTH, ResizeHandle,
    Viewport, ViewportOrigin, VisibleLayout, column_label,
};
pub use paint::{CELL_FONT_SIZE, CELL_TEXT_PADDING, GridOverlay, HEADER_FONT_SIZE, cell_font};
