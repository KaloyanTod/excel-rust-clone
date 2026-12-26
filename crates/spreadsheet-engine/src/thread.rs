//! Runs an [`Engine`] on its own thread.

use std::{
    panic::{self, AssertUnwindSafe},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::Instant,
};

use spreadsheet_core::{CloseState, EngineCommand, EngineEvent, EngineState};
use spreadsheet_storage::{StorageError, StorageEvent, StoragePort};

use crate::{Engine, EngineConfig};

/// What wakes the engine thread. Commands and storage completions share one
/// channel, so they are handled in the order they arrive.
enum EngineInput {
    Command(EngineCommand),
    Storage(StorageEvent),
}

/// Posts storage completions to the engine thread. Hand it to the storage
/// worker's event callback.
#[derive(Clone)]
pub struct StorageEvents(Sender<EngineInput>);

impl StorageEvents {
    /// Queues one completion; dropped silently once the engine has stopped.
    pub fn send(&self, event: StorageEvent) {
        let _ = self.0.send(EngineInput::Storage(event));
    }
}

/// A storage port started on the engine thread, and how to wait for its
/// worker once the engine has shut it down.
pub struct StorageStart {
    /// Where the engine sends its storage commands.
    pub port: Box<dyn StoragePort>,
    /// Waits until the storage worker has stopped.
    pub join: Box<dyn FnOnce()>,
}

/// The screen's handle to a running engine thread.
pub struct EngineHandle {
    sender: Sender<EngineInput>,
    thread: Option<JoinHandle<()>>,
}

impl EngineHandle {
    /// Queues a command. Returns `false` once the engine thread has stopped.
    pub fn send(&self, command: EngineCommand) -> bool {
        self.sender.send(EngineInput::Command(command)).is_ok()
    }

    /// Waits for the engine thread. Call it after the engine reported
    /// [`CloseState::Stopped`]; earlier it blocks until the workbook closes.
    pub fn join(mut self) {
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("the engine thread panicked");
        }
    }
}

impl Drop for EngineHandle {
    /// A handle dropped without [`Self::join`] asks the engine to close and
    /// lets it finish on its own, so the screen never blocks here.
    fn drop(&mut self) {
        if self.thread.is_some() {
            let _ = self.sender.send(EngineInput::Command(EngineCommand::Close));
        }
    }
}

/// Starts the engine thread.
///
/// `start_storage` runs on the new thread and starts the storage worker,
/// giving it the [`StorageEvents`] sink for its completions. `on_events`
/// receives every batch of events in order, on the engine thread; the app
/// forwards them to the screen and wakes it.
///
/// If the engine panics, the screen is told so and still gets
/// [`CloseState::Stopped`] once the storage worker has finished what was
/// queued, so the window can always close.
///
/// # Errors
///
/// Returns an error if the thread cannot be spawned.
pub fn spawn_engine<S, E>(
    config: EngineConfig,
    start_storage: S,
    on_events: E,
) -> std::io::Result<EngineHandle>
where
    S: FnOnce(StorageEvents) -> Result<StorageStart, StorageError> + Send + 'static,
    E: FnMut(Vec<EngineEvent>) + Send + 'static,
{
    let (sender, receiver) = mpsc::channel();
    let sink = StorageEvents(sender.clone());
    let thread = thread::Builder::new()
        .name("spreadsheet-engine".to_owned())
        .spawn(move || run(config, start_storage, sink, receiver, on_events))?;
    Ok(EngineHandle {
        sender,
        thread: Some(thread),
    })
}

/// The engine thread. Runs the engine and, if it panics, still tells the screen
/// and waits for the storage worker, so that the window can close.
fn run<S, E>(
    config: EngineConfig,
    start_storage: S,
    sink: StorageEvents,
    receiver: Receiver<EngineInput>,
    mut on_events: E,
) where
    S: FnOnce(StorageEvents) -> Result<StorageStart, StorageError>,
    E: FnMut(Vec<EngineEvent>),
{
    let mut join = None;
    let panicked = panic::catch_unwind(AssertUnwindSafe(|| {
        drive(
            config,
            start_storage,
            sink,
            receiver,
            &mut on_events,
            &mut join,
        );
    }))
    .is_err();
    // The callback may be what panicked; a second panic must not skip the
    // steps after it.
    let mut report = |events| {
        let _ = panic::catch_unwind(AssertUnwindSafe(|| on_events(events)));
    };
    let state = |close| {
        EngineEvent::State(EngineState {
            close,
            // Nobody is left to tell, so assume the worst.
            unsaved: true,
            ..EngineState::default()
        })
    };
    if panicked {
        tracing::error!("the engine thread panicked");
        report(vec![
            EngineEvent::Status(
                "The workbook engine stopped unexpectedly; changes since the last save were not \
                 written"
                    .to_owned(),
            ),
            state(CloseState::Stopping),
        ]);
    }
    // The engine and its storage port are gone by now, so a worker that was
    // never told to shut down finishes its queue and stops. Waiting here and
    // not in `EngineHandle::join` keeps that off the screen's thread.
    if let Some(join) = join {
        join();
    }
    if panicked {
        report(vec![state(CloseState::Stopped)]);
    }
}

/// Runs the engine until it is finished. `join` receives the storage worker's
/// join as soon as the worker exists, so it outlives a panic.
fn drive<S, E>(
    config: EngineConfig,
    start_storage: S,
    sink: StorageEvents,
    receiver: Receiver<EngineInput>,
    on_events: &mut E,
    join: &mut Option<Box<dyn FnOnce()>>,
) where
    S: FnOnce(StorageEvents) -> Result<StorageStart, StorageError>,
    E: FnMut(Vec<EngineEvent>),
{
    let start = match start_storage(sink) {
        Ok(start) => start,
        Err(error) => {
            tracing::error!(%error, "could not start storage");
            on_events(vec![
                EngineEvent::Status(format!("Workbook open failed: {error}")),
                EngineEvent::State(EngineState {
                    close: CloseState::Stopped,
                    ..EngineState::default()
                }),
            ]);
            return;
        }
    };
    *join = Some(start.join);
    let mut engine = Engine::new(start.port, config);
    let mut wakeup = engine.poll(Instant::now());
    flush(&mut engine, on_events);
    loop {
        let first = match wakeup {
            Some(delay) => match receiver.recv_timeout(delay) {
                Ok(input) => Some(input),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match receiver.recv() {
                Ok(input) => Some(input),
                Err(_) => break,
            },
        };
        // Handle everything already queued before polling, so one frame's
        // commands become one batch of events.
        for input in first.into_iter().chain(receiver.try_iter()) {
            match input {
                EngineInput::Command(command) => engine.handle_command(command),
                EngineInput::Storage(event) => engine.handle_storage_event(event, Instant::now()),
            }
        }
        wakeup = engine.poll(Instant::now());
        flush(&mut engine, on_events);
        if engine.is_finished() {
            break;
        }
    }
}

/// Passes the events of the last batch to the callback, if there are any.
fn flush<E>(engine: &mut Engine, on_events: &mut E)
where
    E: FnMut(Vec<EngineEvent>),
{
    let events = engine.take_events();
    if !events.is_empty() {
        on_events(events);
    }
}
