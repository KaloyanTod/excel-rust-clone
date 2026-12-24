//! The session and the engine on their own threads, with a real workbook file.

use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

use spreadsheet_core::{
    Cell, CellPosition, CellRegion, CellValue, EngineEvent, SheetView, ViewAvailability,
};
use spreadsheet_engine::{EngineConfig, EngineHandle, StorageStart, spawn_engine};
use spreadsheet_session::{CloseState, EditTarget, WorkbookSession};
use spreadsheet_storage::{
    NativeStorage, StorageCommand, StorageEvent, StoragePort, StorageSubmitError,
    spawn_native_worker_for_path,
};
use tempfile::NamedTempFile;

const TIMEOUT: Duration = Duration::from_secs(10);

struct Hooked<F> {
    port: NativeStorage,
    on_submit: F,
}

impl<F: Fn(&StorageCommand)> StoragePort for Hooked<F> {
    fn submit(&self, command: StorageCommand) -> Result<(), StorageSubmitError> {
        (self.on_submit)(&command);
        self.port.submit(command)
    }
}

fn start(path: PathBuf) -> (EngineHandle, Receiver<Vec<EngineEvent>>) {
    start_with(path, |_| {}, |_| {})
}

/// Starts both threads. `on_submit` runs on the engine thread before each
/// storage command, `on_completion` on the storage worker before each
/// completion; a test makes them panic to kill that thread.
fn start_with(
    path: PathBuf,
    on_submit: impl Fn(&StorageCommand) + Send + 'static,
    on_completion: impl Fn(&StorageEvent) + Send + 'static,
) -> (EngineHandle, Receiver<Vec<EngineEvent>>) {
    let (sender, receiver) = mpsc::channel();
    let engine = spawn_engine(
        EngineConfig::default(),
        move |events| {
            let (port, worker) = spawn_native_worker_for_path(&path, move |event| {
                on_completion(&event);
                events.send(event);
            })?;
            Ok(StorageStart {
                port: Box::new(Hooked { port, on_submit }),
                join: Box::new(move || {
                    let _ = worker.join();
                }),
            })
        },
        move |batch| {
            let _ = sender.send(batch);
        },
    )
    .expect("engine thread starts");
    (engine, receiver)
}

/// Sends the session's commands and applies the engine's events until
/// `done` holds, as the app does each frame.
fn run_until(
    session: &mut WorkbookSession,
    engine: &EngineHandle,
    events: &Receiver<Vec<EngineEvent>>,
    what: &str,
    done: impl Fn(&WorkbookSession) -> bool,
) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        for command in session.take_commands() {
            assert!(engine.send(command), "engine stopped early");
        }
        if done(session) {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "timed out waiting for {what}");
        if let Ok(batch) = events.recv_timeout(left) {
            session.apply_events(batch);
        }
    }
}

fn number(value: f64) -> Cell {
    Cell::new(CellValue::Number(value))
}

#[test]
fn typed_values_show_at_once_are_saved_and_reopen() {
    let file = NamedTempFile::new().expect("temporary workbook");
    let path = file.path().to_path_buf();
    let b2 = CellPosition::new(1, 1);
    let region = CellRegion::new(0, 20, 0, 10).expect("region");

    let (engine, events) = start(path.clone());
    let mut session = WorkbookSession::new();
    session.plan_visible_region(region);
    run_until(
        &mut session,
        &engine,
        &events,
        "the first chunk",
        |session| matches!(session.sheet().availability(b2), ViewAvailability::Ready(_)),
    );

    session.select(b2);
    session.begin_edit(EditTarget::Cell, Some("42".to_owned()));
    assert!(session.commit_edit(true));
    assert_eq!(
        session.sheet().cell(b2),
        Some(&number(42.0)),
        "shown before the engine has seen it"
    );
    run_until(
        &mut session,
        &engine,
        &events,
        "the acknowledgement",
        |session| session.sheet().pending_edits() == 0,
    );
    assert_eq!(session.sheet().cell(b2), Some(&number(42.0)));
    assert!(session.can_undo());

    session.request_close();
    run_until(&mut session, &engine, &events, "the close", |session| {
        session.ready_to_exit()
    });
    engine.join();

    let (engine, events) = start(path);
    let mut session = WorkbookSession::new();
    session.plan_visible_region(region);
    run_until(
        &mut session,
        &engine,
        &events,
        "the reopened cell",
        |session| session.sheet().cell(b2).is_some(),
    );
    assert_eq!(session.sheet().cell(b2), Some(&number(42.0)));
    assert_eq!(
        session.active_cell(),
        CellPosition::new(2, 1),
        "Enter moved down, and that was saved"
    );
    session.request_close();
    run_until(
        &mut session,
        &engine,
        &events,
        "the second close",
        |session| session.ready_to_exit(),
    );
    engine.join();
}

#[test]
fn a_dead_engine_shows_why_refuses_edits_and_closes_on_the_first_request() {
    let file = NamedTempFile::new().expect("temporary workbook");
    let b2 = CellPosition::new(1, 1);
    let b3 = CellPosition::new(2, 1);
    let (engine, events) = start_with(
        file.path().to_path_buf(),
        |command| {
            assert!(
                !matches!(command, StorageCommand::WriteChunks { .. }),
                "injected engine panic"
            );
        },
        |_| {},
    );
    let mut session = WorkbookSession::new();
    session.plan_visible_region(CellRegion::new(0, 20, 0, 10).expect("region"));
    run_until(
        &mut session,
        &engine,
        &events,
        "the first chunk",
        |session| matches!(session.sheet().availability(b2), ViewAvailability::Ready(_)),
    );
    session.select(b2);
    session.begin_edit(EditTarget::Cell, Some("42".to_owned()));
    assert!(session.commit_edit(true));
    session.save();
    session.begin_edit(EditTarget::Cell, Some("typed as it died".to_owned()));
    run_until(&mut session, &engine, &events, "the stop", |session| {
        session.close_state() == CloseState::Stopped
    });

    assert!(session.status().contains("stopped unexpectedly"));
    assert!(session.engine_state().unsaved);
    assert!(!session.ready_to_exit(), "the user has not asked to close");
    assert!(session.commit_edit(false), "the open editor closes");
    assert_eq!(
        session.sheet().cell(b3),
        None,
        "nothing is left to apply the edit, so it must not look applied"
    );
    session.begin_edit(EditTarget::Cell, Some("late".to_owned()));
    assert!(session.editing().is_none());

    session.request_close();
    assert!(session.ready_to_exit());
    engine.join();
}

#[test]
fn a_worker_that_dies_during_the_closing_save_is_shown_before_the_window_closes() {
    let file = NamedTempFile::new().expect("temporary workbook");
    let b2 = CellPosition::new(1, 1);
    let (engine, events) = start_with(
        file.path().to_path_buf(),
        |_| {},
        |event| {
            assert!(
                !matches!(event, StorageEvent::ChunksWritten(_)),
                "injected worker panic"
            );
        },
    );
    let mut session = WorkbookSession::new();
    session.plan_visible_region(CellRegion::new(0, 20, 0, 10).expect("region"));
    run_until(
        &mut session,
        &engine,
        &events,
        "the first chunk",
        |session| matches!(session.sheet().availability(b2), ViewAvailability::Ready(_)),
    );
    session.select(b2);
    session.begin_edit(EditTarget::Cell, Some("42".to_owned()));
    session.request_close();
    run_until(&mut session, &engine, &events, "the stop", |session| {
        session.close_state() == CloseState::Stopped
    });
    assert!(session.status().contains("disconnected"));
    assert!(session.engine_state().unsaved);
    assert!(
        !session.ready_to_exit(),
        "42 was lost; the user must see it"
    );

    session.request_close();
    assert!(session.ready_to_exit());
    engine.join();
}
