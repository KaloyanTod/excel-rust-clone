//! Times encoding, decoding and storing chunks. Run it with
//! `cargo bench -p spreadsheet-storage`.

use std::{
    hint::black_box,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use spreadsheet_core::{
    Cell, CellValue, ChunkKey, ChunkShape, ChunkWriteSnapshot, DecodedChunk, LocalCellPosition,
};
use spreadsheet_storage::{
    StorageCommand, StorageEvent, StoragePort, decode_chunk, encode_chunk,
    spawn_native_worker_for_path,
};
use tempfile::NamedTempFile;

const SPARSE_CELLS: u32 = 64;
const SPARSE_ITERATIONS: u32 = 250;
const DENSE_ITERATIONS: u32 = 24;
const WARMUP_ITERATIONS: u32 = 3;
const LOAD_ITERATIONS: u32 = 100;
const EVENT_TIMEOUT: Duration = Duration::from_secs(5);

fn main() {
    let shape = ChunkShape {
        rows: 256,
        columns: 64,
    };
    let sparse = sparse_chunk(shape);
    let dense = dense_chunk(shape);
    let sparse_bytes = encode_chunk(shape, &sparse).expect("sparse benchmark chunk should encode");
    let dense_bytes = encode_chunk(shape, &dense).expect("dense benchmark chunk should encode");
    let key = ChunkKey::new(0, 0);

    println!(
        "chunk codec ({}x{}): sparse={} cells/{} bytes, dense={} cells/{} bytes",
        shape.rows,
        shape.columns,
        sparse.len(),
        sparse_bytes.len(),
        dense.len(),
        dense_bytes.len()
    );

    measure("encode sparse", SPARSE_ITERATIONS, || {
        encode_chunk(shape, black_box(&sparse)).expect("sparse benchmark chunk should encode")
    });
    measure("decode sparse", SPARSE_ITERATIONS, || {
        decode_chunk(key, shape, black_box(sparse_bytes.as_slice()))
            .expect("sparse benchmark chunk should decode")
    });
    measure("encode dense", DENSE_ITERATIONS, || {
        encode_chunk(shape, black_box(&dense)).expect("dense benchmark chunk should encode")
    });
    measure("decode dense", DENSE_ITERATIONS, || {
        decode_chunk(key, shape, black_box(dense_bytes.as_slice()))
            .expect("dense benchmark chunk should decode")
    });
    measure_native_load_latency();
}

fn measure_native_load_latency() {
    let file = NamedTempFile::new().expect("temporary benchmark workbook");
    let (event_tx, event_rx) = mpsc::channel();
    let (storage, worker) = spawn_native_worker_for_path(file.path(), move |event| {
        event_tx
            .send(event)
            .expect("benchmark event receiver remains live");
    })
    .expect("native benchmark worker starts");
    assert!(matches!(
        event_rx.recv_timeout(EVENT_TIMEOUT),
        Ok(StorageEvent::Opened(_))
    ));

    let key = ChunkKey::new(1_221, 0);
    storage
        .submit(StorageCommand::WriteChunks {
            request_id: 1,
            chunks: vec![ChunkWriteSnapshot {
                key,
                generation: 1,
                data: Arc::new(sparse_chunk(ChunkShape::default())),
            }],
            metadata: None,
        })
        .expect("benchmark write submits");
    assert!(matches!(
        event_rx.recv_timeout(EVENT_TIMEOUT),
        Ok(StorageEvent::ChunksWritten(result)) if result.result.is_ok()
    ));

    for request_id in 2..2 + u64::from(WARMUP_ITERATIONS) {
        let _ = black_box(load_once(&storage, &event_rx, key, request_id));
    }
    let started = Instant::now();
    for request_id in 100..100 + u64::from(LOAD_ITERATIONS) {
        let _ = black_box(load_once(&storage, &event_rx, key, request_id));
    }
    print_timing("native load latency", started, LOAD_ITERATIONS);

    storage
        .submit(StorageCommand::Shutdown)
        .expect("benchmark shutdown submits");
    assert!(matches!(
        event_rx.recv_timeout(EVENT_TIMEOUT),
        Ok(StorageEvent::WorkerStopped)
    ));
    worker.join().expect("benchmark worker joins");
}

fn load_once(
    storage: &impl StoragePort,
    events: &mpsc::Receiver<StorageEvent>,
    key: ChunkKey,
    request_id: u64,
) -> usize {
    storage
        .submit(StorageCommand::LoadChunks {
            request_id,
            view_epoch: 1,
            keys: vec![key],
        })
        .expect("benchmark load submits");
    match events.recv_timeout(EVENT_TIMEOUT) {
        Ok(StorageEvent::ChunksLoaded(result)) => result
            .result
            .expect("benchmark load succeeds")
            .chunks
            .into_iter()
            .map(|chunk| chunk.data.map_or(0, |data| data.len()))
            .sum(),
        other => panic!("unexpected benchmark load event: {other:?}"),
    }
}

fn sparse_chunk(shape: ChunkShape) -> DecodedChunk {
    let mut chunk = DecodedChunk::default();
    for index in 0..SPARSE_CELLS {
        let row = index.wrapping_mul(37) % shape.rows;
        let column = index.wrapping_mul(17) % shape.columns;
        insert_number(&mut chunk, shape, row, column);
    }
    chunk
}

fn dense_chunk(shape: ChunkShape) -> DecodedChunk {
    let mut chunk = DecodedChunk::default();
    for row in 0..shape.rows {
        for column in 0..shape.columns {
            insert_number(&mut chunk, shape, row, column);
        }
    }
    chunk
}

fn insert_number(chunk: &mut DecodedChunk, shape: ChunkShape, row: u32, column: u32) {
    let value = f64::from(row) * f64::from(shape.columns) + f64::from(column);
    let _ = chunk.set_cell(
        LocalCellPosition::new(row, column),
        Cell::new(CellValue::Number(value)),
    );
}

fn measure<T>(label: &str, iterations: u32, mut operation: impl FnMut() -> T) {
    for _ in 0..WARMUP_ITERATIONS {
        let _ = black_box(operation());
    }

    let started = Instant::now();
    for _ in 0..iterations {
        let _ = black_box(operation());
    }
    print_timing(label, started, iterations);
}

fn print_timing(label: &str, started: Instant, iterations: u32) {
    let elapsed = started.elapsed();
    println!(
        "  {label:<20} {:>9?}/iter ({iterations} iterations, {:>9?} total)",
        elapsed / iterations,
        elapsed
    );
}
