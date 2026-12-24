//! What the screen learns when the engine thread or the storage worker dies.

use std::{
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

use spreadsheet_core::{
    Cell, CellId, CellValue, ChunkKey, CloseState, EngineCommand, EngineEvent, EngineState,
};
use spreadsheet_engine::{Engine, EngineConfig, StorageStart, spawn_engine};
use spreadsheet_storage::{
    NativeStorage, OpenResult, OpenedWorkbook, StorageCommand, StorageError, StorageEvent,
    StoragePort, StorageSubmitError, spawn_native_worker_for_path,
};
use tempfile::NamedTempFile;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Queues a write on the real worker, then panics on the engine thread.
struct PanicsAfterWrite(NativeStorage);

impl StoragePort for PanicsAfterWrite {
    fn submit(&self, command: StorageCommand) -> Result<(), StorageSubmitError> {
        let write = matches!(command, StorageCommand::WriteChunks { .. });
        self.0.submit(command)?;
        assert!(!write, "injected engine panic");
        Ok(())
    }
}

struct Accepts;

impl StoragePort for Accepts {
    fn submit(&self, _: StorageCommand) -> Result<(), StorageSubmitError> {
        Ok(())
    }
}

fn opened(result: Result<OpenedWorkbook, StorageError>) -> StorageEvent {
    StorageEvent::Opened(Box::new(OpenResult { result }))
}

fn new_workbook() -> OpenedWorkbook {
    OpenedWorkbook {
        metadata: None,
        allocated_chunks: Default::default(),
        chunk_summaries: Default::default(),
        chunk_totals: Default::default(),
    }
}

/// Collects events until the engine reports [`CloseState::Stopped`].
fn until_stopped(events: &Receiver<Vec<EngineEvent>>) -> Vec<EngineEvent> {
    let deadline = Instant::now() + TIMEOUT;
    let mut seen = Vec::new();
    while last_state(&seen).is_none_or(|state| state.close != CloseState::Stopped) {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(batch) => seen.extend(batch),
            Err(error) => panic!("no Stopped state ({error}); saw {seen:?}"),
        }
    }
    seen
}

fn last_state(events: &[EngineEvent]) -> Option<EngineState> {
    events.iter().rev().find_map(|event| match event {
        EngineEvent::State(state) => Some(*state),
        _ => None,
    })
}

fn last_status(events: &[EngineEvent]) -> &str {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            EngineEvent::Status(status) => Some(status.as_str()),
            _ => None,
        })
        .expect("a status")
}

#[test]
fn a_panicking_engine_reports_it_and_its_queued_write_still_finishes() {
    let file = NamedTempFile::new().expect("temporary workbook");
    let path = file.path().to_path_buf();
    let (sender, events) = mpsc::channel();
    let engine = spawn_engine(
        EngineConfig {
            write_debounce: Duration::ZERO,
            ..EngineConfig::default()
        },
        {
            let path = path.clone();
            move |events| {
                let (port, worker) =
                    spawn_native_worker_for_path(path, move |event| events.send(event))?;
                Ok(StorageStart {
                    port: Box::new(PanicsAfterWrite(port)),
                    join: Box::new(move || worker.join().expect("the worker itself is fine")),
                })
            }
        },
        move |batch| {
            let _ = sender.send(batch);
        },
    )
    .expect("engine thread starts");
    assert!(engine.send(EngineCommand::Edit {
        seq: 1,
        cell: CellId::new(0, 0),
        value: Some(Cell::new(CellValue::Number(42.0))),
    }));

    let seen = until_stopped(&events);
    assert!(
        last_status(&seen).contains("stopped unexpectedly"),
        "{seen:?}"
    );
    assert!(!last_state(&seen).expect("a state").accepts_edits);
    engine.join();

    // Stopped means the worker has let go of the file, as in a normal close.
    let (sender, completions) = mpsc::channel();
    let (_storage, worker) = spawn_native_worker_for_path(&path, move |event| {
        let _ = sender.send(event);
    })
    .expect("reopen worker starts");
    match completions.recv_timeout(TIMEOUT) {
        Ok(StorageEvent::Opened(opened)) => {
            let opened = opened.result.expect("the workbook reopens");
            assert!(opened.allocated_chunks.contains(&ChunkKey::new(0, 0)));
        }
        other => panic!("unexpected open event: {other:?}"),
    }
    worker.shutdown().expect("reopen worker stops");
}

#[test]
fn a_panic_in_the_event_callback_still_reports_stopped() {
    let (sender, events) = mpsc::channel();
    let mut panicked = false;
    let engine = spawn_engine(
        EngineConfig::default(),
        |events| {
            events.send(opened(Ok(new_workbook())));
            Ok(StorageStart {
                port: Box::new(Accepts),
                join: Box::new(|| {}),
            })
        },
        move |batch| {
            assert!(
                std::mem::replace(&mut panicked, true),
                "injected callback panic"
            );
            let _ = sender.send(batch);
        },
    )
    .expect("engine thread starts");
    let seen = until_stopped(&events);
    assert!(last_status(&seen).contains("stopped unexpectedly"));
    engine.join();
}

#[test]
fn a_worker_that_stops_unasked_is_reported_as_disconnected() {
    let now = Instant::now();
    let mut engine = Engine::new(Box::new(Accepts), EngineConfig::default());
    engine.handle_storage_event(opened(Ok(new_workbook())), now);
    engine.handle_storage_event(StorageEvent::WorkerStopped, now);
    let events = engine.take_events();
    assert!(last_status(&events).contains("disconnected"), "{events:?}");
    let state = last_state(&events).expect("a state");
    assert_eq!(state.close, CloseState::Stopped);
    assert!(!state.accepts_edits);
    assert!(engine.is_finished());
}

#[test]
fn a_worker_stopped_after_a_failed_open_keeps_the_reason() {
    let now = Instant::now();
    let mut engine = Engine::new(Box::new(Accepts), EngineConfig::default());
    engine.handle_storage_event(
        opened(Err(StorageError::Open("permission denied".to_owned()))),
        now,
    );
    engine.handle_storage_event(StorageEvent::WorkerStopped, now);
    assert!(engine.status().contains("permission denied"));
    assert!(engine.is_finished());
}
