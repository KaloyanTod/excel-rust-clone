//! End-to-end tests: the screen-side session and the engine run in lockstep
//! against a recording storage port, as the app runs them on two threads.

use std::{
    cell::{Cell as Flag, RefCell},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use spreadsheet_core::{
    Arrow, Cell, CellPosition, CellRegion, CellValue, ChunkKey, DecodedChunk, ErrorKind,
    LoadedChunk, LocalCellPosition, SHEET_ROWS, SheetView, ViewAvailability,
};
use spreadsheet_engine::{Engine, EngineConfig};
use spreadsheet_paging::{CacheConfig, CellAvailability, VirtualSheet};
use spreadsheet_storage::{
    LoadResult, LoadedBatch, OpenResult, OpenedWorkbook, StorageCommand, StorageError,
    StorageEvent, StoragePort, StorageSubmitError, UnreadableChunk, WriteResult,
};

use crate::{
    CloseState, Coverage, EditSession, EditTarget, GridInput, SelectionStats, WorkbookSession,
};

#[derive(Clone, Default)]
struct Recorder {
    commands: Rc<RefCell<Vec<StorageCommand>>>,
    disconnected: Rc<Flag<bool>>,
}

impl StoragePort for Recorder {
    fn submit(&self, command: StorageCommand) -> Result<(), StorageSubmitError> {
        if self.disconnected.get() {
            return Err(StorageSubmitError::WorkerDisconnected);
        }
        self.commands.borrow_mut().push(command);
        Ok(())
    }
}

impl Recorder {
    fn take(&self) -> Vec<StorageCommand> {
        std::mem::take(&mut *self.commands.borrow_mut())
    }
}

/// The screen and the engine, with every message delivered at once.
struct Harness {
    session: WorkbookSession,
    engine: Engine,
}

impl Harness {
    fn new(recorder: Recorder, config: EngineConfig) -> Self {
        Self {
            session: WorkbookSession::new(),
            engine: Engine::new(Box::new(recorder), config),
        }
    }

    /// Delivers commands and events until both sides are quiet, then checks
    /// that the screen shows what the engine holds.
    fn pump(&mut self) {
        loop {
            let commands = self.session.take_commands();
            for command in &commands {
                self.engine.handle_command(command.clone());
            }
            let events = self.engine.take_events();
            if commands.is_empty() && events.is_empty() {
                break;
            }
            self.session.apply_events(events);
        }
        self.check_view();
    }

    fn check_view(&self) {
        if self.session.sheet().pending_edits() > 0 {
            return;
        }
        for row in 0..12 {
            for column in 0..8 {
                let position = CellPosition::new(row, column);
                if let ViewAvailability::Ready(shown) = self.session.sheet().availability(position)
                    && let CellAvailability::Ready(held) =
                        self.engine.sheet().availability(position)
                {
                    assert_eq!(shown, held, "the screen disagrees at {position:?}");
                }
            }
        }
    }

    fn handle_storage_event(&mut self, event: StorageEvent, now: Instant) {
        self.engine.handle_storage_event(event, now);
        self.pump();
    }

    fn poll(&mut self, now: Instant) -> Option<Duration> {
        self.pump();
        let wakeup = self.engine.poll(now);
        self.pump();
        wakeup
    }

    fn sheet(&self) -> &VirtualSheet {
        self.engine.sheet()
    }

    fn status(&self) -> &str {
        self.session.status()
    }

    fn select(&mut self, position: CellPosition) {
        self.session.select(position);
        self.pump();
    }

    fn extend_selection_to(&mut self, position: CellPosition) {
        self.session.extend_selection_to(position);
        self.pump();
    }

    fn move_selection(&mut self, rows: i64, columns: i64, extend: bool) {
        self.session.move_selection(rows, columns, extend);
        self.pump();
    }

    fn input(&mut self, input: GridInput) {
        self.session.input(input);
        self.pump();
    }

    fn go_to(&mut self, name: &str) -> bool {
        let found = self.session.go_to(name);
        self.pump();
        found
    }

    fn plan_visible_region(&mut self, region: CellRegion) {
        self.session.plan_visible_region(region);
        self.pump();
    }

    fn begin_edit(&mut self, target: EditTarget, replacement: Option<String>) {
        self.session.begin_edit(target, replacement);
        self.pump();
    }

    fn commit_edit(&mut self, move_down: bool) -> bool {
        let committed = self.session.commit_edit(move_down);
        self.pump();
        committed
    }

    fn clear_selection(&mut self) {
        self.session.clear_selection();
        self.pump();
    }

    fn undo(&mut self) {
        self.session.undo();
        self.pump();
    }

    fn redo(&mut self) {
        self.session.redo();
        self.pump();
    }

    fn insert_rows(&mut self) {
        self.session.insert_rows();
        self.pump();
    }

    fn delete_rows(&mut self) {
        self.session.delete_rows();
        self.pump();
    }

    fn delete_columns(&mut self) {
        self.session.delete_columns();
        self.pump();
    }

    fn set_row_height(&mut self, row: u64, height: f32) -> bool {
        let changed = self.session.set_row_height(row, height);
        self.pump();
        changed
    }

    fn request_close(&mut self) {
        self.session.request_close();
        self.pump();
    }

    fn editing(&self) -> Option<EditSession> {
        self.session.editing()
    }

    fn edit_buffer(&self) -> &str {
        self.session.edit_buffer()
    }

    fn is_waiting_for_data(&self) -> bool {
        self.session.is_waiting_for_data()
    }

    fn can_undo(&self) -> bool {
        self.session.can_undo()
    }

    fn can_redo(&self) -> bool {
        self.session.can_redo()
    }

    fn close_state(&self) -> CloseState {
        self.session.close_state()
    }

    fn ready_to_exit(&self) -> bool {
        self.session.ready_to_exit()
    }

    fn active_cell(&self) -> CellPosition {
        self.session.active_cell()
    }

    fn take_reveal(&mut self) -> Option<CellPosition> {
        self.session.take_reveal()
    }

    fn take_geometry_changed(&mut self) -> bool {
        self.session.take_geometry_changed()
    }

    fn selection_stats(&self) -> Option<SelectionStats> {
        self.session.selection_stats()
    }
}

const A1: CellPosition = CellPosition::new(0, 0);
const B2: CellPosition = CellPosition::new(1, 1);
const C3: CellPosition = CellPosition::new(2, 2);

fn config() -> EngineConfig {
    EngineConfig {
        cache: CacheConfig {
            max_estimated_decoded_bytes: 64 * 1024 * 1024,
            prefetch_chunk_margin: 0,
        },
        ..EngineConfig::default()
    }
}

fn opened(allocated: &[ChunkKey]) -> StorageEvent {
    StorageEvent::Opened(Box::new(OpenResult {
        result: Ok(OpenedWorkbook {
            metadata: None,
            allocated_chunks: allocated.iter().copied().collect(),
            chunk_summaries: Default::default(),
            chunk_totals: Default::default(),
        }),
    }))
}

fn open_with(config: EngineConfig, allocated: &[ChunkKey]) -> (Harness, Recorder, Instant) {
    let recorder = Recorder::default();
    let mut session = Harness::new(recorder.clone(), config);
    let now = Instant::now();
    session.handle_storage_event(opened(allocated), now);
    (session, recorder, now)
}

fn open(allocated: &[ChunkKey]) -> (Harness, Recorder, Instant) {
    open_with(config(), allocated)
}

fn text(value: &str) -> Cell {
    Cell::new(CellValue::Text(value.to_owned()))
}

fn type_into(session: &mut Harness, position: CellPosition, input: &str) {
    session.select(position);
    session.begin_edit(EditTarget::Cell, Some(input.to_owned()));
    assert!(session.commit_edit(false), "edit at {position:?} commits");
}

fn write_ids(commands: &[StorageCommand]) -> Vec<u64> {
    commands
        .iter()
        .filter_map(|command| match command {
            StorageCommand::WriteChunks { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .collect()
}

fn load_requests(commands: &[StorageCommand]) -> Vec<(u64, u64, Vec<ChunkKey>)> {
    commands
        .iter()
        .filter_map(|command| match command {
            StorageCommand::LoadChunks {
                request_id,
                view_epoch,
                keys,
            } => Some((*request_id, *view_epoch, keys.clone())),
            _ => None,
        })
        .collect()
}

fn written(request_id: u64, result: Result<(), StorageError>) -> StorageEvent {
    StorageEvent::ChunksWritten(WriteResult {
        request_id,
        chunks: Vec::new(),
        metadata_generation: None,
        result,
    })
}

fn loaded(
    request_id: u64,
    view_epoch: u64,
    batch: Result<LoadedBatch, StorageError>,
) -> StorageEvent {
    StorageEvent::ChunksLoaded(LoadResult {
        request_id,
        view_epoch,
        result: batch,
    })
}

fn chunk_with(cells: &[(LocalCellPosition, &str)]) -> Arc<DecodedChunk> {
    let mut chunk = DecodedChunk::default();
    for (local, value) in cells {
        let _ = chunk.set_cell(*local, text(value));
    }
    Arc::new(chunk)
}

fn visible(position: CellPosition) -> CellRegion {
    CellRegion::single(position).expect("valid region")
}

#[test]
fn navigation_and_selection_never_write() {
    let (mut session, recorder, now) = open(&[]);
    for _ in 0..50 {
        session.move_selection(1, 0, false);
    }
    session.move_selection(0, 3, true);
    session.extend_selection_to(CellPosition::new(90, 90));

    assert_eq!(session.poll(now + Duration::from_secs(10)), None);
    assert!(recorder.take().is_empty());
}

#[test]
fn edits_are_debounced_into_one_write() {
    let (mut session, recorder, now) = open(&[]);
    type_into(&mut session, A1, "a");
    type_into(&mut session, B2, "b");
    type_into(&mut session, C3, "c");

    let debounce = config().write_debounce;
    assert_eq!(session.poll(now), Some(debounce));
    assert!(write_ids(&recorder.take()).is_empty());
    session.poll(now + debounce);
    assert_eq!(write_ids(&recorder.take()).len(), 1);
}

#[test]
fn continuous_editing_is_written_within_the_maximum_delay() {
    let (mut session, recorder, start) = open(&[]);
    let step = Duration::from_millis(300);
    let mut first_write = None;
    for index in 0..10_u32 {
        let now = start + step * index;
        type_into(&mut session, CellPosition::new(u64::from(index), 0), "x");
        session.poll(now);
        if !write_ids(&recorder.take()).is_empty() {
            first_write = Some(index);
            break;
        }
    }
    assert_eq!(
        first_write,
        Some(7),
        "2.1s is the first poll past the 2s cap"
    );
}

#[test]
fn write_failures_back_off_instead_of_retrying_immediately() {
    let (mut session, recorder, now) = open(&[]);
    let retry = config().retry_initial;
    type_into(&mut session, A1, "x");
    session.poll(now);
    let failed_at = now + config().write_debounce;
    session.poll(failed_at);
    let first = write_ids(&recorder.take());
    assert_eq!(first.len(), 1);

    session.handle_storage_event(
        written(
            first[0],
            Err(StorageError::Transaction("disk full".to_owned())),
        ),
        failed_at,
    );
    assert_eq!(session.poll(failed_at), Some(retry));
    assert!(recorder.take().is_empty(), "no hot retry loop");
    assert!(session.status().contains("disk full"));

    session.poll(failed_at + retry);
    let second = write_ids(&recorder.take());
    assert_eq!(second.len(), 1);
    let failed_again = failed_at + retry;
    session.handle_storage_event(
        written(
            second[0],
            Err(StorageError::Transaction("disk full".to_owned())),
        ),
        failed_again,
    );
    session.poll(failed_again + retry);
    assert!(recorder.take().is_empty(), "the delay doubles");
    session.poll(failed_again + retry * 2);
    let third = write_ids(&recorder.take());
    assert_eq!(third.len(), 1);

    session.handle_storage_event(written(third[0], Ok(())), failed_again + retry * 2);
    assert!(!session.sheet().has_pending_writeback());
}

#[test]
fn failed_loads_retry_after_a_backoff() {
    let key = ChunkKey::new(0, 0);
    let (mut session, recorder, now) = open(&[key]);
    session.plan_visible_region(visible(A1));
    let requests = load_requests(&recorder.take());
    assert_eq!(requests.len(), 1);
    let (request_id, epoch, _) = requests[0].clone();

    session.handle_storage_event(
        loaded(
            request_id,
            epoch,
            Err(StorageError::Transaction("busy".to_owned())),
        ),
        now,
    );
    session.plan_visible_region(visible(A1));
    assert!(load_requests(&recorder.take()).is_empty());

    let retry = config().retry_initial;
    assert_eq!(session.poll(now), Some(retry));
    session.poll(now + retry);
    session.plan_visible_region(visible(A1));
    assert_eq!(load_requests(&recorder.take())[0].2, vec![key]);
}

#[test]
fn pending_edit_resumes_once_its_chunk_loads() {
    let key = ChunkKey::new(0, 0);
    let (mut session, recorder, now) = open(&[key]);
    session.select(A1);
    session.begin_edit(EditTarget::Cell, None);
    assert!(session.editing().is_none());
    assert!(session.is_waiting_for_data());

    session.plan_visible_region(visible(A1));
    let (request_id, epoch, _) = load_requests(&recorder.take())[0].clone();
    session.handle_storage_event(
        loaded(
            request_id,
            epoch,
            Ok(LoadedBatch {
                chunks: vec![LoadedChunk {
                    key,
                    data: Some(chunk_with(&[(LocalCellPosition::new(0, 0), "persisted")])),
                }],
                unreadable: Vec::new(),
            }),
        ),
        now,
    );
    assert!(!session.is_waiting_for_data());
    assert_eq!(session.editing().map(|edit| edit.position), Some(A1));
    assert_eq!(session.edit_buffer(), "persisted");
}

#[test]
fn unreadable_chunk_cancels_the_waiting_edit_and_close_proceeds() {
    let key = ChunkKey::new(0, 0);
    let (mut session, recorder, now) = open(&[key]);
    session.select(A1);
    session.begin_edit(EditTarget::Cell, Some("x".to_owned()));
    assert!(session.is_waiting_for_data());

    session.plan_visible_region(visible(A1));
    let (request_id, epoch, _) = load_requests(&recorder.take())[0].clone();
    session.handle_storage_event(
        loaded(
            request_id,
            epoch,
            Ok(LoadedBatch {
                chunks: Vec::new(),
                unreadable: vec![UnreadableChunk {
                    key,
                    error: StorageError::CorruptChunk {
                        key,
                        reason: "bad bytes".to_owned(),
                    },
                }],
            }),
        ),
        now,
    );
    assert!(!session.is_waiting_for_data());
    assert!(session.editing().is_none());
    assert!(session.status().contains("could not be read"));

    session.request_close();
    session.poll(now);
    assert!(
        recorder
            .take()
            .iter()
            .any(|command| matches!(command, StorageCommand::Flush { .. }))
    );
    assert_eq!(session.close_state(), CloseState::Flushing);
}

#[test]
fn undo_and_redo_walk_cell_history() {
    let (mut session, _recorder, _) = open(&[]);
    type_into(&mut session, A1, "a");
    type_into(&mut session, A1, "b");

    session.undo();
    assert_eq!(session.sheet().cell(A1), Some(&text("a")));
    session.undo();
    assert_eq!(session.sheet().cell(A1), None);
    assert!(!session.can_undo());
    session.redo();
    assert_eq!(session.sheet().cell(A1), Some(&text("a")));
    session.redo();
    assert_eq!(session.sheet().cell(A1), Some(&text("b")));
    assert!(!session.can_redo());
}

#[test]
fn a_new_edit_discards_the_redo_branch() {
    let (mut session, _recorder, _) = open(&[]);
    type_into(&mut session, A1, "a");
    session.undo();
    type_into(&mut session, B2, "b");
    assert!(!session.can_redo());
}

#[test]
fn clearing_a_range_is_one_undoable_step() {
    let (mut session, _recorder, _) = open(&[]);
    type_into(&mut session, A1, "a");
    type_into(&mut session, B2, "b");
    type_into(&mut session, C3, "c");
    session.select(A1);
    session.extend_selection_to(B2);
    session.clear_selection();

    assert_eq!(session.sheet().cell(A1), None);
    assert_eq!(session.sheet().cell(B2), None);
    assert_eq!(session.sheet().cell(C3), Some(&text("c")));
    session.undo();
    assert_eq!(session.sheet().cell(A1), Some(&text("a")));
    assert_eq!(session.sheet().cell(B2), Some(&text("b")));
}

#[test]
fn clearing_a_range_waits_for_unloaded_chunks() {
    let key = ChunkKey::new(0, 0);
    let (mut session, recorder, now) = open(&[key]);
    session.select(A1);
    session.extend_selection_to(B2);
    session.clear_selection();
    assert!(session.is_waiting_for_data());

    session.plan_visible_region(visible(CellPosition::new(9_000_000, 0)));
    let (request_id, epoch, keys) = load_requests(&recorder.take())[0].clone();
    assert!(
        keys.contains(&key),
        "the pending range keeps its chunk requested"
    );
    session.handle_storage_event(
        loaded(
            request_id,
            epoch,
            Ok(LoadedBatch {
                chunks: vec![LoadedChunk {
                    key,
                    data: Some(chunk_with(&[
                        (LocalCellPosition::new(0, 0), "inside"),
                        (LocalCellPosition::new(5, 5), "outside"),
                    ])),
                }],
                unreadable: Vec::new(),
            }),
        ),
        now,
    );
    assert!(!session.is_waiting_for_data());
    assert_eq!(session.sheet().cell(A1), None);
    assert_eq!(
        session.sheet().cell(CellPosition::new(5, 5)),
        Some(&text("outside"))
    );
}

#[test]
fn close_writes_flushes_and_stops_the_worker() {
    let (mut session, recorder, now) = open(&[]);
    type_into(&mut session, A1, "x");
    session.request_close();
    session.poll(now);
    let writes = write_ids(&recorder.take());
    assert_eq!(writes.len(), 1, "close skips the debounce");
    assert_eq!(session.close_state(), CloseState::Saving);
    session.begin_edit(EditTarget::Cell, Some("late".to_owned()));
    assert!(session.editing().is_none(), "no edits while closing");

    session.handle_storage_event(written(writes[0], Ok(())), now);
    session.poll(now);
    let flush_id = recorder
        .take()
        .iter()
        .find_map(|command| match command {
            StorageCommand::Flush { flush_id } => Some(*flush_id),
            _ => None,
        })
        .expect("flush follows the acknowledged write");
    session.handle_storage_event(
        StorageEvent::Flushed {
            flush_id,
            result: Ok(()),
        },
        now,
    );
    assert!(
        recorder
            .take()
            .iter()
            .any(|command| matches!(command, StorageCommand::Shutdown))
    );
    assert_eq!(session.close_state(), CloseState::Stopping);
    assert!(!session.ready_to_exit());
    session.handle_storage_event(StorageEvent::WorkerStopped, now);
    assert!(session.ready_to_exit());
}

#[test]
fn close_persists_the_selection_restore_point() {
    let (mut session, recorder, now) = open(&[]);
    session.move_selection(5, 2, false);
    session.request_close();
    session.poll(now);
    let metadata = recorder
        .take()
        .into_iter()
        .find_map(|command| match command {
            StorageCommand::WriteChunks { metadata, .. } => metadata,
            _ => None,
        });
    assert_eq!(
        metadata.map(|metadata| metadata.active_cell),
        Some(CellPosition::new(5, 2))
    );
}

#[test]
fn reopening_restores_the_saved_selection() {
    let recorder = Recorder::default();
    let mut session = Harness::new(recorder, config());
    let mut metadata = VirtualSheet::new(CacheConfig::default()).metadata_snapshot();
    metadata.active_cell = CellPosition::new(40, 3);
    session.handle_storage_event(
        StorageEvent::Opened(Box::new(OpenResult {
            result: Ok(OpenedWorkbook {
                metadata: Some(metadata),
                allocated_chunks: Default::default(),
                chunk_summaries: Default::default(),
                chunk_totals: Default::default(),
            }),
        })),
        Instant::now(),
    );
    assert_eq!(session.active_cell(), CellPosition::new(40, 3));
    assert_eq!(session.take_reveal(), Some(CellPosition::new(40, 3)));
}

#[test]
fn a_failed_close_write_cancels_close_and_keeps_data() {
    let (mut session, recorder, now) = open(&[]);
    type_into(&mut session, A1, "x");
    session.request_close();
    session.poll(now);
    let writes = write_ids(&recorder.take());
    session.handle_storage_event(
        written(
            writes[0],
            Err(StorageError::Transaction("disk full".to_owned())),
        ),
        now,
    );
    assert_eq!(session.close_state(), CloseState::Open);
    assert!(session.sheet().has_pending_writeback());
    assert!(session.status().contains("Close canceled"));
}

#[test]
fn a_canceled_close_is_forgotten() {
    let (mut session, recorder, now) = open(&[]);
    type_into(&mut session, A1, "x");
    session.request_close();
    session.poll(now);
    let writes = write_ids(&recorder.take());
    session.handle_storage_event(
        written(
            writes[0],
            Err(StorageError::Transaction("disk full".to_owned())),
        ),
        now,
    );
    assert!(session.status().contains("Close canceled"));

    // Much later the changes are saved, and then the worker goes away.
    let later = now + config().retry_max;
    session.poll(later);
    let retry = *write_ids(&recorder.take())
        .last()
        .expect("the write is retried");
    session.handle_storage_event(written(retry, Ok(())), later);
    session.handle_storage_event(StorageEvent::WorkerStopped, later);
    assert_eq!(session.close_state(), CloseState::Stopped);
    assert!(!session.ready_to_exit(), "the window must not close itself");
}

#[test]
fn disconnected_storage_allows_exit() {
    let (mut session, recorder, now) = open(&[]);
    recorder.disconnected.set(true);
    type_into(&mut session, A1, "x");
    session.poll(now);
    session.poll(now + config().write_debounce);
    assert!(session.status().contains("disconnected"));
    session.request_close();
    assert!(session.ready_to_exit());
}

#[test]
fn a_failed_open_keeps_the_window_until_close_is_requested() {
    let recorder = Recorder::default();
    let mut session = Harness::new(recorder.clone(), config());
    let now = Instant::now();
    session.handle_storage_event(
        StorageEvent::Opened(Box::new(OpenResult {
            result: Err(StorageError::Open("permission denied".to_owned())),
        })),
        now,
    );
    assert!(session.status().contains("permission denied"));
    assert!(
        recorder
            .take()
            .iter()
            .any(|command| matches!(command, StorageCommand::Shutdown))
    );
    session.handle_storage_event(StorageEvent::WorkerStopped, now);
    assert!(!session.ready_to_exit());
    session.request_close();
    assert!(session.ready_to_exit());
}

#[test]
fn committing_with_move_down_selects_and_reveals_the_next_row() {
    let (mut session, _recorder, _) = open(&[]);
    session.select(CellPosition::new(3, 3));
    let _ = session.take_reveal();
    session.begin_edit(EditTarget::Cell, Some("x".to_owned()));
    assert!(session.commit_edit(true));
    assert_eq!(
        session.sheet().cell(CellPosition::new(3, 3)),
        Some(&text("x"))
    );
    assert_eq!(session.active_cell(), CellPosition::new(4, 3));
    assert_eq!(session.take_reveal(), Some(CellPosition::new(4, 3)));
}

#[test]
fn extending_reveals_the_focus_corner() {
    let (mut session, _recorder, _) = open(&[]);
    session.move_selection(0, 0, false);
    let _ = session.take_reveal();
    session.move_selection(3, 0, true);
    assert_eq!(session.active_cell(), A1);
    assert_eq!(session.take_reveal(), Some(CellPosition::new(3, 0)));
}

#[test]
fn the_edit_buffer_shows_general_formatted_numbers() {
    let (mut session, _recorder, _) = open(&[]);
    type_into(&mut session, A1, "0.30000000000000004");
    session.select(A1);
    assert_eq!(session.edit_buffer(), "0.3");
}

#[test]
fn new_workbooks_are_seeded_without_undo_history() {
    let seeded = EngineConfig {
        seed_new_workbook: vec![(A1, "hello".to_owned())],
        ..config()
    };
    let (session, _recorder, _) = open_with(seeded, &[]);
    assert_eq!(session.sheet().cell(A1), Some(&text("hello")));
    assert!(!session.can_undo());
}

#[test]
fn resizing_flags_geometry_and_is_debounced() {
    let (mut session, recorder, now) = open(&[]);
    let _ = session.take_geometry_changed();
    for height in 25..40 {
        assert!(session.set_row_height(2, height as f32));
    }
    assert!(session.take_geometry_changed());
    session.poll(now);
    assert!(write_ids(&recorder.take()).is_empty());
    session.poll(now + config().write_debounce);
    assert_eq!(write_ids(&recorder.take()).len(), 1);
}

#[test]
fn an_edit_during_an_in_flight_write_is_written_after_the_acknowledgement() {
    let (mut session, recorder, start) = open(&[]);
    let debounce = config().write_debounce;
    type_into(&mut session, A1, "one");
    session.poll(start);
    let first_write_at = start + debounce;
    session.poll(first_write_at);
    let first = write_ids(&recorder.take());
    assert_eq!(first.len(), 1);

    type_into(&mut session, A1, "two");
    assert_eq!(
        session.poll(first_write_at),
        None,
        "blocked behind the in-flight write: wait for its event, do not spin"
    );
    let acknowledged_at = first_write_at + Duration::from_millis(10);
    session.handle_storage_event(written(first[0], Ok(())), acknowledged_at);
    assert!(session.poll(acknowledged_at).is_some());
    assert!(
        recorder.take().is_empty(),
        "the newer edit is still debounced"
    );
    session.poll(first_write_at + debounce);
    let second = recorder.take();
    assert_eq!(write_ids(&second).len(), 1);
    let StorageCommand::WriteChunks { chunks, .. } = &second[0] else {
        panic!("expected a chunk write");
    };
    assert_eq!(
        chunks[0].data.cell(LocalCellPosition::new(0, 0)),
        Some(&text("two"))
    );
}

fn cell(session: &Harness, row: u64, column: u64) -> Option<&Cell> {
    session.sheet().cell(CellPosition::new(row, column))
}

#[test]
fn inserting_rows_moves_data_down_and_is_undoable() {
    let (mut session, _recorder, _) = open(&[]);
    type_into(&mut session, A1, "a");
    type_into(&mut session, CellPosition::new(2, 0), "c");
    session.select(CellPosition::new(1, 0));
    let _ = session.take_geometry_changed();

    session.insert_rows();
    assert_eq!(cell(&session, 0, 0), Some(&text("a")));
    assert_eq!(cell(&session, 2, 0), None);
    assert_eq!(cell(&session, 3, 0), Some(&text("c")));
    assert!(session.take_geometry_changed());
    assert!(session.status().contains("Inserted 1 row"));

    session.undo();
    assert_eq!(cell(&session, 2, 0), Some(&text("c")));
    session.redo();
    assert_eq!(cell(&session, 3, 0), Some(&text("c")));
}

#[test]
fn the_selection_height_sets_how_many_rows_are_inserted() {
    let (mut session, _recorder, _) = open(&[]);
    type_into(&mut session, CellPosition::new(2, 0), "c");
    session.select(CellPosition::new(1, 0));
    session.extend_selection_to(CellPosition::new(3, 4));
    session.insert_rows();
    assert_eq!(cell(&session, 5, 0), Some(&text("c")));
    assert!(session.status().contains("Inserted 3 rows"));
}

#[test]
fn deleting_columns_moves_data_left_and_is_undoable() {
    let (mut session, _recorder, _) = open(&[]);
    type_into(&mut session, CellPosition::new(0, 1), "b");
    type_into(&mut session, CellPosition::new(0, 3), "d");
    session.select(CellPosition::new(0, 2));
    session.delete_columns();
    assert_eq!(cell(&session, 0, 1), Some(&text("b")));
    assert_eq!(cell(&session, 0, 2), Some(&text("d")));
    session.undo();
    assert_eq!(cell(&session, 0, 3), Some(&text("d")));
}

#[test]
fn structural_and_cell_edits_undo_in_order() {
    let (mut session, _recorder, _) = open(&[]);
    type_into(&mut session, CellPosition::new(4, 0), "x");
    session.select(A1);
    session.insert_rows();
    assert_eq!(cell(&session, 5, 0), Some(&text("x")));
    type_into(&mut session, A1, "new");

    session.undo();
    assert_eq!(cell(&session, 0, 0), None);
    session.undo();
    assert_eq!(cell(&session, 4, 0), Some(&text("x")));
    session.undo();
    assert_eq!(cell(&session, 4, 0), None);
    assert!(!session.can_undo());
}

#[test]
fn an_insert_that_would_push_data_off_the_sheet_is_refused() {
    let (mut session, _recorder, _) = open(&[]);
    type_into(&mut session, CellPosition::new(SHEET_ROWS - 1, 0), "edge");
    session.select(A1);
    session.insert_rows();
    assert!(session.status().contains("past the last row"));
    assert_eq!(cell(&session, SHEET_ROWS - 1, 0), Some(&text("edge")));
    assert!(session.can_undo(), "only the edit is in history");
}

#[test]
fn deletes_that_leave_undo_history_are_reclaimed_in_the_background() {
    let shallow = EngineConfig {
        undo_depth: 1,
        ..config()
    };
    let (mut session, _recorder, now) = open_with(shallow, &[]);
    type_into(&mut session, CellPosition::new(1, 0), "doomed");
    type_into(&mut session, CellPosition::new(5, 0), "kept");
    session.select(CellPosition::new(1, 0));
    session.delete_rows();
    assert_eq!(
        session.sheet().populated_cell_count(),
        2,
        "undo can still restore it"
    );
    session.poll(now);
    assert_eq!(session.sheet().populated_cell_count(), 2);

    type_into(
        &mut session,
        CellPosition::new(0, 3),
        "evicts the delete from history",
    );
    session.poll(now);
    assert_eq!(
        session.sheet().populated_cell_count(),
        2,
        "doomed is gone, the new cell counts"
    );
    assert_eq!(cell(&session, 4, 0), Some(&text("kept")));
    assert!(!session.sheet().has_reclaim_work());
}

#[test]
fn the_editor_keeps_the_apostrophe_on_text_that_looks_like_another_type() {
    let (mut session, _recorder, _) = open(&[]);
    type_into(&mut session, A1, "'123");
    assert_eq!(session.sheet().cell(A1), Some(&text("123")));
    session.select(A1);
    assert_eq!(session.edit_buffer(), "'123");
    session.begin_edit(EditTarget::Cell, None);
    assert_eq!(session.edit_buffer(), "'123");
    assert!(session.commit_edit(false));
    assert_eq!(
        session.sheet().cell(A1),
        Some(&text("123")),
        "committing the shown text keeps it text"
    );
}

#[test]
fn typed_booleans_and_errors_are_stored_as_values() {
    let (mut session, _recorder, _) = open(&[]);
    type_into(&mut session, A1, "true");
    type_into(&mut session, B2, "#n/a");
    assert_eq!(
        session.sheet().cell(A1),
        Some(&Cell::new(CellValue::Bool(true)))
    );
    assert_eq!(
        session.sheet().cell(B2),
        Some(&Cell::new(CellValue::Error(ErrorKind::NotAvailable)))
    );
    session.select(A1);
    assert_eq!(session.edit_buffer(), "TRUE");
}

#[test]
fn selection_stats_count_sum_and_average_like_the_excel_status_bar() {
    let (mut session, _recorder, now) = open(&[]);
    type_into(&mut session, CellPosition::new(0, 0), "1");
    type_into(&mut session, CellPosition::new(1, 0), "2");
    type_into(&mut session, CellPosition::new(2, 0), "label");
    type_into(&mut session, CellPosition::new(3, 0), "TRUE");
    session.select(A1);
    session.poll(now);
    assert_eq!(session.selection_stats(), None, "one cell shows nothing");

    session.extend_selection_to(CellPosition::new(4, 0));
    session.poll(now);
    let stats = session.selection_stats().expect("a range has stats");
    assert_eq!(stats.coverage, Coverage::Complete);
    assert_eq!(
        stats.status_text().as_deref(),
        Some("Average: 1.5    Count: 4    Sum: 3")
    );

    // Edits invalidate the cached totals.
    session.begin_edit(EditTarget::Cell, Some("10".to_owned()));
    assert!(session.commit_edit(false));
    session.select(A1);
    session.extend_selection_to(CellPosition::new(4, 0));
    session.poll(now);
    let stats = session.selection_stats().expect("stats");
    assert_eq!(stats.totals.sum, 12.0);
}

#[test]
fn selection_stats_load_the_stored_chunks_they_need() {
    let key = ChunkKey::new(0, 0);
    let (mut session, recorder, now) = open(&[key]);
    let far = CellPosition::new(1_000_000, 0);
    session.plan_visible_region(visible(far));

    session.select(A1);
    session.extend_selection_to(CellPosition::new(9, 0));
    session.poll(now);
    let stats = session.selection_stats().expect("stats");
    assert_eq!(
        stats.coverage,
        Coverage::Loading,
        "the chunk is not loaded yet"
    );
    let requests = load_requests(&recorder.take());
    let (request_id, view_epoch, _) = requests
        .into_iter()
        .find(|(_, _, keys)| keys.contains(&key))
        .expect("the chunk is requested");

    let mut data = DecodedChunk::default();
    for row in 0..3 {
        let _ = data.set_cell(
            LocalCellPosition::new(row, 0),
            Cell::new(CellValue::Number(f64::from(row) + 1.0)),
        );
    }
    session.handle_storage_event(
        loaded(
            request_id,
            view_epoch,
            Ok(LoadedBatch {
                chunks: vec![LoadedChunk {
                    key,
                    data: Some(Arc::new(data)),
                }],
                unreadable: Vec::new(),
            }),
        ),
        now,
    );
    session.poll(now);
    let stats = session.selection_stats().expect("stats");
    assert_eq!(stats.coverage, Coverage::Complete);
    assert_eq!((stats.totals.cells, stats.totals.sum), (3, 6.0));
}

const RIGHT: GridInput = GridInput::Jump(Arrow::Right, false);
const DOWN: GridInput = GridInput::Jump(Arrow::Down, false);
const ENTER: GridInput = GridInput::Move(1, 0, false);

fn typed(text: &str) -> GridInput {
    GridInput::Replace(text.to_owned())
}

#[test]
fn ctrl_arrow_goes_to_the_last_column_with_data_and_shows_it() {
    let (mut session, _, _) = open(&[]);
    for column in 0..3 {
        type_into(&mut session, CellPosition::new(0, column), "x");
    }
    let cn = CellPosition::new(0, 91);
    type_into(&mut session, CellPosition::new(8, 91), "last");
    session.select(A1);
    let _ = session.take_reveal();

    session.input(RIGHT);
    assert_eq!(session.active_cell(), CellPosition::new(0, 2));
    assert_eq!(session.take_reveal(), Some(CellPosition::new(0, 2)));
    session.input(RIGHT);
    assert_eq!(session.active_cell(), cn, "column CN, where the data ends");
    session.input(RIGHT);
    assert_eq!(session.active_cell(), cn, "and no further");
    session.input(GridInput::Jump(Arrow::Left, false));
    session.input(GridInput::Jump(Arrow::Left, false));
    assert_eq!(session.active_cell(), A1);
}

#[test]
fn ctrl_shift_arrow_extends_the_selection() {
    let (mut session, _, _) = open(&[]);
    for row in 0..4 {
        type_into(&mut session, CellPosition::new(row, 1), "5");
    }
    session.select(CellPosition::new(0, 1));
    session.input(GridInput::Jump(Arrow::Down, true));
    assert_eq!(session.active_cell(), CellPosition::new(0, 1), "stays");
    let stats = session.selection_stats().expect("a range");
    assert_eq!((stats.totals.cells, stats.totals.sum), (4, 20.0));
    assert_eq!(session.take_reveal(), Some(CellPosition::new(3, 1)));

    // It goes on from the corner that moved.
    type_into(&mut session, CellPosition::new(9, 1), "5");
    session.select(CellPosition::new(0, 1));
    session.input(GridInput::Jump(Arrow::Down, true));
    session.input(GridInput::Jump(Arrow::Down, true));
    let stats = session.selection_stats().expect("a range");
    assert_eq!(stats.totals.cells, 5);
}

#[test]
fn two_jumps_pressed_before_the_first_answer_both_count() {
    let (mut session, _, _) = open(&[]);
    for column in [0, 1, 5] {
        type_into(&mut session, CellPosition::new(0, column), "x");
    }
    session.select(A1);
    session.session.input(RIGHT);
    session.session.input(RIGHT);
    session.pump();
    assert_eq!(session.active_cell(), CellPosition::new(0, 5));
}

/// A session whose only chunk, with A1:A3 filled, has not loaded yet, and the
/// event that loads it.
fn open_unloaded() -> (Harness, StorageEvent, Instant) {
    let key = ChunkKey::new(0, 0);
    let (mut session, recorder, now) = open(&[key]);
    session.plan_visible_region(visible(A1));
    let requests = load_requests(&recorder.take());
    let (request_id, view_epoch, _) = requests[0].clone();
    let data = chunk_with(&[0, 1, 2].map(|row| (LocalCellPosition::new(row, 0), "old")));
    let batch = LoadedBatch {
        chunks: vec![LoadedChunk {
            key,
            data: Some(data),
        }],
        unreadable: Vec::new(),
    };
    (session, loaded(request_id, view_epoch, Ok(batch)), now)
}

#[test]
fn keys_pressed_during_a_jump_act_where_it_ends() {
    let (mut session, load, now) = open_unloaded();
    // Ctrl+Down, Down, "12", Enter: append below the data, faster than disk.
    for input in [DOWN, ENTER, typed("1"), typed("2"), ENTER] {
        session.input(input);
    }
    assert_eq!(session.active_cell(), A1);
    assert!(session.editing().is_none());

    session.handle_storage_event(load, now);
    assert_eq!(session.active_cell(), CellPosition::new(4, 0));
    assert_eq!(
        session.sheet().cell(CellPosition::new(3, 0)),
        Some(&Cell::new(CellValue::Number(12.0)))
    );
    assert_eq!(session.sheet().cell(A1), Some(&text("old")), "untouched");
}

#[test]
fn a_key_that_clears_waits_for_the_jump_too() {
    let (mut session, load, now) = open_unloaded();
    session.input(DOWN);
    session.input(GridInput::Clear);
    session.handle_storage_event(load, now);
    assert_eq!(session.active_cell(), A3);
    assert_eq!(session.sheet().cell(A3), None);
    assert_eq!(session.sheet().cell(A1), Some(&text("old")));
}

const A3: CellPosition = CellPosition::new(2, 0);

#[test]
fn text_typed_into_a_loading_cell_survives_enter() {
    let (mut session, load, now) = open_unloaded();
    session.input(typed("7"));
    session.input(ENTER);
    session.handle_storage_event(load, now);
    assert_eq!(
        session.sheet().cell(A1),
        Some(&Cell::new(CellValue::Number(7.0)))
    );
    assert_eq!(session.active_cell(), CellPosition::new(1, 0));
}

#[test]
fn a_click_or_escape_drops_the_jump_and_the_keys_after_it() {
    for escape in [false, true] {
        let (mut session, load, now) = open_unloaded();
        session.input(DOWN);
        session.input(typed("lost"));
        let expected = if escape {
            session.input(GridInput::Cancel);
            A1
        } else {
            session.select(B2);
            B2
        };
        session.handle_storage_event(load, now);
        assert_eq!(session.active_cell(), expected, "escape: {escape}");
        assert!(session.editing().is_none());

        // And the keyboard works on.
        session.input(ENTER);
        assert_eq!(session.active_cell().row, expected.row + 1);
    }
}

#[test]
fn a_jump_into_unreadable_cells_leaves_the_keyboard_working() {
    let key = ChunkKey::new(0, 0);
    let (mut session, recorder, now) = open(&[key]);
    session.plan_visible_region(visible(A1));
    let (request_id, view_epoch, _) = load_requests(&recorder.take())[0].clone();
    session.input(DOWN);
    let batch = LoadedBatch {
        chunks: Vec::new(),
        unreadable: vec![UnreadableChunk {
            key,
            error: StorageError::Codec("bad bytes".to_owned()),
        }],
    };
    session.handle_storage_event(loaded(request_id, view_epoch, Ok(batch)), now);
    assert_eq!(session.active_cell(), A1);
    assert!(session.status().contains("could not be read"));
    session.input(ENTER);
    assert_eq!(session.active_cell(), CellPosition::new(1, 0));
}

#[test]
fn go_to_selects_and_shows_the_named_cell() {
    let (mut session, _, _) = open(&[]);
    assert!(session.go_to("cn100"));
    let cn100 = CellPosition::new(99, 91);
    assert_eq!(session.active_cell(), cn100);
    assert_eq!(session.take_reveal(), Some(cn100));

    type_into(&mut session, C3, "4");
    assert!(session.go_to("B2:D9"));
    assert_eq!(session.active_cell(), B2);
    assert_eq!(session.selection_stats().expect("a range").totals.cells, 1);
}

#[test]
fn go_to_ignores_names_of_no_cell() {
    let (mut session, _, _) = open(&[]);
    session.select(B2);
    let _ = session.take_reveal();
    for name in ["", "hello", "A0", "ZZZZZZZZZZZZZZZZ1"] {
        assert!(!session.go_to(name), "{name:?}");
    }
    assert_eq!(session.active_cell(), B2);
    assert_eq!(session.take_reveal(), None);
}

#[test]
fn go_to_commits_the_open_editor_and_drops_a_waiting_jump() {
    let (mut session, _, _) = open(&[]);
    session.begin_edit(EditTarget::Cell, Some("kept".to_owned()));
    assert!(session.go_to("C3"));
    assert_eq!(session.sheet().cell(A1), Some(&text("kept")));
    assert_eq!(session.active_cell(), C3);

    let (mut session, load, now) = open_unloaded();
    session.input(DOWN);
    assert!(session.go_to("C3"));
    session.handle_storage_event(load, now);
    assert_eq!(session.active_cell(), C3);
}
