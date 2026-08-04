use std::{hint::black_box, sync::Arc, time::Instant};

use spreadsheet_core::{Cell, CellValue, ChunkShape, DecodedChunk, LocalCellPosition};

const UNIQUE_ITERATIONS: u32 = 100_000;
const SHARED_ITERATIONS: u32 = 32;

fn main() {
    let shape = ChunkShape {
        rows: 256,
        columns: 64,
    };
    let dense = Arc::new(dense_chunk(shape));

    println!(
        "Arc COW mutation: dense {}x{} chunk ({} populated cells)",
        shape.rows,
        shape.columns,
        dense.len()
    );
    measure_unique_mutation(dense.as_ref());
    measure_shared_mutation(&dense);
}

fn dense_chunk(shape: ChunkShape) -> DecodedChunk {
    let mut chunk = DecodedChunk::default();
    for row in 0..shape.rows {
        for column in 0..shape.columns {
            let value = f64::from(row) * f64::from(shape.columns) + f64::from(column);
            let _ = chunk.set_cell(
                LocalCellPosition::new(row, column),
                Cell::new(CellValue::Number(value)),
            );
        }
    }
    chunk
}

fn measure_unique_mutation(template: &DecodedChunk) {
    let mut chunk = Arc::new(template.clone());
    let position = LocalCellPosition::new(0, 0);
    let started = Instant::now();

    for value in 0..UNIQUE_ITERATIONS {
        let previous = Arc::make_mut(&mut chunk)
            .set_cell(position, Cell::new(CellValue::Number(f64::from(value))));
        let _ = black_box(previous);
    }

    print_timing("unique Arc::make_mut", started, UNIQUE_ITERATIONS);
    let _ = black_box(chunk);
}

fn measure_shared_mutation(template: &Arc<DecodedChunk>) {
    let mut snapshots = (0..SHARED_ITERATIONS)
        .map(|_| Arc::clone(template))
        .collect::<Vec<_>>();
    let position = LocalCellPosition::new(0, 0);
    let started = Instant::now();

    for (value, snapshot) in (0_u32..).zip(&mut snapshots) {
        let previous = Arc::make_mut(snapshot)
            .set_cell(position, Cell::new(CellValue::Number(f64::from(value))));
        let _ = black_box(previous);
    }

    print_timing("shared Arc::make_mut", started, SHARED_ITERATIONS);
    let _ = black_box(snapshots);
}

fn print_timing(label: &str, started: Instant, iterations: u32) {
    let elapsed = started.elapsed();
    println!(
        "  {label:<22} {:>9?}/mutation ({iterations} mutations, {:>9?} total)",
        elapsed / iterations,
        elapsed
    );
}
