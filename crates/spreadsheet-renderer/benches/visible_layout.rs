use std::{hint::black_box, time::Instant};

use spreadsheet_core::{Cell, CellPosition, SheetView};
use spreadsheet_renderer::geometry::{
    GridLayout, Viewport, ViewportOrigin, VisibleLayout, visible_layout_with_grid_layout,
};

const LAYOUT_ITERATIONS: u32 = 10_000;
const FRAME_ITERATIONS: u32 = 2_000;
const WARMUP_ITERATIONS: u32 = 16;

struct VariableDimensionSheet;

impl SheetView for VariableDimensionSheet {
    fn cell(&self, _position: CellPosition) -> Option<&Cell> {
        None
    }

    fn active_cell(&self) -> CellPosition {
        CellPosition::new(0, 0)
    }

    fn row_height(&self, row: u64) -> f32 {
        if row.is_multiple_of(17) { 28.0 } else { 20.0 }
    }

    fn column_width(&self, column: u64) -> f32 {
        if column.is_multiple_of(11) {
            144.0
        } else {
            96.0
        }
    }
}

fn main() {
    let sheet = VariableDimensionSheet;
    let viewport = Viewport {
        origin: ViewportOrigin {
            row: 5_000_000,
            column: 1_000_000,
            x_inside_column: 37.5,
            y_inside_row: 8.25,
        },
        width: 3_840.0,
        height: 2_160.0,
        scale_factor: 2.0,
    };
    let grid_layout = GridLayout {
        row_header_width: 56.0,
        column_header_height: 24.0,
        overscan_rows: 2,
        overscan_columns: 2,
    };
    let sample = visible_layout_with_grid_layout(&sheet, &viewport, grid_layout);

    println!(
        "renderer frame geometry: {} rows x {} columns ({} cells)",
        sample.rows.len(),
        sample.columns.len(),
        sample.rows.len() * sample.columns.len()
    );
    measure("build VisibleLayout", LAYOUT_ITERATIONS, || {
        visible_layout_with_grid_layout(
            black_box(&sheet),
            black_box(&viewport),
            black_box(grid_layout),
        )
    });
    measure("prepare cell geometry", FRAME_ITERATIONS, || {
        let layout = visible_layout_with_grid_layout(
            black_box(&sheet),
            black_box(&viewport),
            black_box(grid_layout),
        );
        consume_frame_geometry(&layout)
    });
}

fn consume_frame_geometry(layout: &VisibleLayout) -> f64 {
    let mut checksum = 0.0;
    for row in &layout.rows {
        for column in &layout.columns {
            checksum += f64::from(row.screen_start)
                + f64::from(column.screen_start)
                + f64::from(row.size)
                + f64::from(column.size);
        }
    }
    black_box(checksum)
}

fn measure<T>(label: &str, iterations: u32, mut operation: impl FnMut() -> T) {
    for _ in 0..WARMUP_ITERATIONS {
        let _ = black_box(operation());
    }

    let started = Instant::now();
    for _ in 0..iterations {
        let _ = black_box(operation());
    }
    let elapsed = started.elapsed();

    println!(
        "  {label:<22} {:>9?}/iter ({iterations} iterations, {:>9?} total)",
        elapsed / iterations,
        elapsed
    );
}
