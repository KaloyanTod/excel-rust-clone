use std::{cell::RefCell, rc::Rc, sync::Arc, time::Instant};

use spreadsheet_core::{
    Arrow, Cell, CellId, CellPosition, CellRegion, CellValue, ChunkKey, ChunkShape, Coverage,
    DecodedChunk, DimensionAxis, EngineCommand, EngineEvent, LoadedChunk, LocalCellPosition,
    Selection, SheetView, ViewChunk,
};
use spreadsheet_paging::CacheConfig;
use spreadsheet_storage::{
    LoadResult, LoadedBatch, OpenResult, OpenedWorkbook, StorageCommand, StorageError,
    StorageEvent, StoragePort, StorageSubmitError, UnreadableChunk, WriteResult,
};

use crate::{Engine, EngineConfig};

#[derive(Clone, Default)]
struct Recorder {
    commands: Rc<RefCell<Vec<StorageCommand>>>,
}

impl StoragePort for Recorder {
    fn submit(&self, command: StorageCommand) -> Result<(), StorageSubmitError> {
        self.commands.borrow_mut().push(command);
        Ok(())
    }
}

impl Recorder {
    /// The last load request: its id, epoch and keys.
    fn last_load(&self) -> Option<(u64, u64, Vec<ChunkKey>)> {
        self.commands
            .borrow()
            .iter()
            .rev()
            .find_map(|command| match command {
                StorageCommand::LoadChunks {
                    request_id,
                    view_epoch,
                    keys,
                } => Some((*request_id, *view_epoch, keys.clone())),
                _ => None,
            })
    }

    /// Everything submitted since the last call, oldest first.
    fn take(&self) -> Vec<StorageCommand> {
        std::mem::take(&mut *self.commands.borrow_mut())
    }
}

fn open(allocated: &[ChunkKey]) -> (Engine, Recorder) {
    open_with(allocated, EngineConfig::default())
}

fn open_with(allocated: &[ChunkKey], config: EngineConfig) -> (Engine, Recorder) {
    let recorder = Recorder::default();
    let mut engine = Engine::new(Box::new(recorder.clone()), config);
    engine.handle_storage_event(
        StorageEvent::Opened(Box::new(OpenResult {
            result: Ok(OpenedWorkbook {
                metadata: None,
                allocated_chunks: allocated.iter().copied().collect(),
                chunk_summaries: Default::default(),
                chunk_totals: Default::default(),
            }),
        })),
        Instant::now(),
    );
    let _ = engine.take_events();
    (engine, recorder)
}

fn at(row: u64, column: u64) -> CellPosition {
    CellPosition::new(row, column)
}

fn number(value: f64) -> Cell {
    Cell::new(CellValue::Number(value))
}

fn view(engine: &mut Engine, position: CellPosition, selection: Selection) {
    engine.handle_command(EngineCommand::View {
        region: Some(CellRegion::single(position).expect("valid")),
        selection,
    });
}

fn load(engine: &mut Engine, recorder: &Recorder, chunks: Vec<(ChunkKey, DecodedChunk)>) {
    let (request_id, view_epoch, _) = recorder.last_load().expect("a load was requested");
    engine.handle_storage_event(
        StorageEvent::ChunksLoaded(LoadResult {
            request_id,
            view_epoch,
            result: Ok(LoadedBatch {
                chunks: chunks
                    .into_iter()
                    .map(|(key, data)| LoadedChunk {
                        key,
                        data: Some(Arc::new(data)),
                    })
                    .collect(),
                unreadable: Vec::new(),
            }),
        }),
        Instant::now(),
    );
}

fn chunk_with(cells: &[((u32, u32), f64)]) -> DecodedChunk {
    let mut chunk = DecodedChunk::default();
    for ((row, column), value) in cells {
        let _ = chunk.set_cell(LocalCellPosition::new(*row, *column), number(*value));
    }
    chunk
}

fn done(events: &[EngineEvent]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::Done(seq) => Some(*seq),
            _ => None,
        })
        .collect()
}

fn status(events: &[EngineEvent]) -> Option<&str> {
    events.iter().rev().find_map(|event| match event {
        EngineEvent::Status(status) => Some(status.as_str()),
        _ => None,
    })
}

#[test]
fn the_view_receives_each_known_chunk_once_and_drops_those_that_leave() {
    let key = ChunkKey::new(0, 0);
    let (mut engine, recorder) = open(&[key]);
    view(&mut engine, at(0, 0), Selection::single(at(0, 0)));
    let events = engine.take_events();
    assert!(
        !events.iter().any(|event| matches!(
            event,
            EngineEvent::View { chunks, .. } if chunks.iter().any(|(sent, _)| *sent == key)
        )),
        "an unloaded chunk is not sent: {events:?}"
    );

    load(
        &mut engine,
        &recorder,
        vec![(key, chunk_with(&[((0, 0), 4.0)]))],
    );
    let events = engine.take_events();
    let sent = events
        .iter()
        .find_map(|event| match event {
            EngineEvent::View { chunks, .. } => {
                chunks.iter().find(|(sent, _)| *sent == key).cloned()
            }
            _ => None,
        })
        .expect("sent once loaded");
    assert!(
        matches!(sent.1, ViewChunk::Data(data) if data.cell(LocalCellPosition::new(0, 0)) == Some(&number(4.0)))
    );

    view(&mut engine, at(0, 0), Selection::single(at(0, 0)));
    assert!(
        !engine
            .take_events()
            .iter()
            .any(|event| matches!(event, EngineEvent::View { .. })),
        "nothing new to send"
    );

    let far = at(1_000_000, 0);
    view(&mut engine, far, Selection::single(far));
    let events = engine.take_events();
    assert!(events.iter().any(|event| matches!(
        event,
        EngineEvent::View { dropped, .. } if dropped.contains(&key)
    )));
}

#[test]
fn edits_wait_for_their_chunk_and_keep_their_order() {
    let key = ChunkKey::new(0, 0);
    let (mut engine, recorder) = open(&[key]);
    let far = at(1_000_000, 0);
    view(&mut engine, far, Selection::single(far));
    let _ = engine.take_events();

    engine.handle_command(EngineCommand::Edit {
        seq: 1,
        cell: CellId::new(0, 0),
        value: Some(number(1.0)),
    });
    engine.handle_command(EngineCommand::Edit {
        seq: 2,
        cell: CellId::new(1_000_000, 0),
        value: Some(number(2.0)),
    });
    let events = engine.take_events();
    assert!(
        done(&events).is_empty(),
        "the second edit waits behind the first"
    );
    assert_eq!(status(&events), Some("Loading cells..."));
    let (_, _, keys) = recorder
        .last_load()
        .expect("the first edit's chunk is requested");
    assert!(keys.contains(&key));

    load(
        &mut engine,
        &recorder,
        vec![(key, chunk_with(&[((5, 0), 9.0)]))],
    );
    let events = engine.take_events();
    assert_eq!(done(&events), [1, 2]);
    assert_eq!(engine.sheet().cell(at(0, 0)), Some(&number(1.0)));
    assert_eq!(
        engine.sheet().cell(at(5, 0)),
        Some(&number(9.0)),
        "stored data kept"
    );
    assert_eq!(engine.sheet().cell(far), Some(&number(2.0)));
}

#[test]
fn changes_inside_held_chunks_are_sent_as_cells() {
    let (mut engine, _) = open(&[]);
    view(&mut engine, at(0, 0), Selection::single(at(0, 0)));
    let _ = engine.take_events();
    let id = engine.sheet().cell_id(at(2, 1)).expect("mapped");
    engine.handle_command(EngineCommand::Edit {
        seq: 1,
        cell: id,
        value: Some(number(3.0)),
    });
    let events = engine.take_events();
    let cells = events
        .iter()
        .position(|event| matches!(event, EngineEvent::Cells(changes) if changes == &[(id, Some(number(3.0)))]))
        .expect("the change is sent");
    let finished = events
        .iter()
        .position(|event| matches!(event, EngineEvent::Done(1)))
        .expect("acknowledged");
    assert!(cells < finished, "cells arrive before the acknowledgement");
}

#[test]
fn an_edit_whose_row_was_deleted_first_is_refused() {
    let (mut engine, _) = open(&[]);
    view(&mut engine, at(0, 0), Selection::single(at(0, 0)));
    engine.handle_command(EngineCommand::Edit {
        seq: 1,
        cell: CellId::new(9, 0),
        value: Some(number(1.0)),
    });
    let id = engine.sheet().cell_id(at(5, 0)).expect("mapped");
    engine.handle_command(EngineCommand::Delete {
        seq: 2,
        axis: DimensionAxis::Row,
        at: 5,
        count: 1,
        geometry: engine.geometry_version(),
    });
    let _ = engine.take_events();
    engine.handle_command(EngineCommand::Edit {
        seq: 3,
        cell: id,
        value: Some(number(7.0)),
    });
    let events = engine.take_events();
    assert_eq!(done(&events), [3]);
    assert!(status(&events).is_some_and(|status| status.contains("deleted")));
    assert_eq!(engine.sheet().populated_cell_count(), 1);
}

#[test]
fn commands_issued_against_old_rows_are_refused_and_change_nothing() {
    let (mut engine, _) = open(&[]);
    view(&mut engine, at(0, 0), Selection::single(at(0, 0)));
    engine.handle_command(EngineCommand::Edit {
        seq: 1,
        cell: CellId::new(3, 0),
        value: Some(number(1.0)),
    });
    let stale = engine.geometry_version();
    engine.handle_command(EngineCommand::Insert {
        seq: 2,
        axis: DimensionAxis::Row,
        at: 0,
        count: 2,
        geometry: stale,
    });
    let events = engine.take_events();
    assert!(events.iter().any(
        |event| matches!(event, EngineEvent::Geometry(geometry) if geometry.version == stale + 1)
    ));

    engine.handle_command(EngineCommand::Delete {
        seq: 3,
        axis: DimensionAxis::Row,
        at: 0,
        count: 5,
        geometry: stale,
    });
    engine.handle_command(EngineCommand::Clear {
        seq: 4,
        region: CellRegion::new(0, 10, 0, 1).expect("region"),
        geometry: stale,
    });
    let events = engine.take_events();
    assert_eq!(done(&events), [3, 4]);
    assert!(status(&events).is_some_and(|status| status.contains("changed before")));
    assert_eq!(
        engine.sheet().cell(at(5, 0)),
        Some(&number(1.0)),
        "untouched"
    );
}

#[test]
fn selection_totals_load_what_they_need_then_complete() {
    let key = ChunkKey::new(0, 0);
    let (mut engine, recorder) = open(&[key]);
    let far = at(1_000_000, 0);
    let selection = Selection::single(at(0, 0)).extended_to(at(9, 0));
    view(&mut engine, far, selection);
    let events = engine.take_events();
    let stats = events.iter().rev().find_map(|event| match event {
        EngineEvent::SelectionStats(stats) => Some(*stats),
        _ => None,
    });
    assert_eq!(
        stats.flatten().map(|stats| stats.coverage),
        Some(Coverage::Loading)
    );
    let (_, _, keys) = recorder.last_load().expect("requested");
    assert!(keys.contains(&key));

    load(
        &mut engine,
        &recorder,
        vec![(key, chunk_with(&[((0, 0), 1.0), ((1, 0), 2.0)]))],
    );
    let events = engine.take_events();
    let stats = events
        .iter()
        .rev()
        .find_map(|event| match event {
            EngineEvent::SelectionStats(stats) => *stats,
            _ => None,
        })
        .expect("updated");
    assert_eq!(stats.coverage, Coverage::Complete);
    assert_eq!(stats.totals.sum, 3.0);

    // Edits keep the totals current.
    engine.handle_command(EngineCommand::Edit {
        seq: 1,
        cell: CellId::new(2, 0),
        value: Some(number(10.0)),
    });
    let events = engine.take_events();
    let stats = events
        .iter()
        .rev()
        .find_map(|event| match event {
            EngineEvent::SelectionStats(stats) => *stats,
            _ => None,
        })
        .expect("updated");
    assert_eq!(stats.totals.sum, 13.0);
}

/// The first cell of the chunk in row block `block`.
fn top_of(block: u64) -> CellPosition {
    at(block * u64::from(ChunkShape::default().rows), 0)
}

fn sent(events: &[EngineEvent], key: ChunkKey) -> bool {
    events.iter().any(|event| {
        matches!(event, EngineEvent::View { chunks, .. } if chunks.iter().any(|(sent, _)| *sent == key))
    })
}

/// Plays storage for up to 50 rounds: loads return a chunk with one number,
/// writes, flushes and the shutdown succeed. Returns every chunk requested;
/// an engine that never goes idle requests some of them again and again.
fn run_storage(engine: &mut Engine, recorder: &Recorder) -> Vec<ChunkKey> {
    let mut requested = Vec::new();
    for _ in 0..50 {
        let now = Instant::now();
        let _ = engine.poll(now);
        let commands = recorder.take();
        if commands.is_empty() {
            break;
        }
        for command in commands {
            let event = match command {
                StorageCommand::LoadChunks {
                    request_id,
                    view_epoch,
                    keys,
                } => {
                    requested.extend(&keys);
                    let chunks = keys
                        .into_iter()
                        .map(|key| LoadedChunk {
                            key,
                            data: Some(Arc::new(chunk_with(&[((0, 0), 1.0)]))),
                        })
                        .collect();
                    StorageEvent::ChunksLoaded(LoadResult {
                        request_id,
                        view_epoch,
                        result: Ok(LoadedBatch {
                            chunks,
                            unreadable: Vec::new(),
                        }),
                    })
                }
                StorageCommand::WriteChunks { request_id, .. } => written(request_id, Ok(())),
                StorageCommand::Flush { flush_id } => StorageEvent::Flushed {
                    flush_id,
                    result: Ok(()),
                },
                StorageCommand::Shutdown => StorageEvent::WorkerStopped,
                StorageCommand::Open { .. } => continue,
            };
            engine.handle_storage_event(event, now);
        }
    }
    requested
}

fn written(request_id: u64, result: Result<(), StorageError>) -> StorageEvent {
    StorageEvent::ChunksWritten(WriteResult {
        request_id,
        chunks: Vec::new(),
        metadata_generation: None,
        result,
    })
}

/// A cache that can keep only the chunks it must.
fn tiny_cache(prefetch_chunk_margin: u32) -> EngineConfig {
    EngineConfig {
        cache: CacheConfig {
            max_estimated_decoded_bytes: 1,
            prefetch_chunk_margin,
        },
        ..EngineConfig::default()
    }
}

#[test]
fn the_view_left_after_quick_scrolling_loads_once_reads_free_up() {
    let blocks = [0, 10, 20, 30, 40, 50];
    let (mut engine, recorder) = open(&blocks.map(|block| ChunkKey::new(block, 0)));
    for block in blocks {
        view(&mut engine, top_of(block), Selection::single(top_of(block)));
    }
    let _ = engine.take_events();

    let parked = ChunkKey::new(50, 0);
    let requested = run_storage(&mut engine, &recorder);
    assert!(requested.contains(&parked), "requested only {requested:?}");
    assert!(sent(&engine.take_events(), parked));
}

#[test]
fn an_edit_made_while_reads_are_saturated_applies_and_lets_close_finish() {
    let blocks = [0, 10, 20, 30, 40];
    let (mut engine, recorder) = open(&blocks.map(|block| ChunkKey::new(block, 0)));
    for block in &blocks[..4] {
        view(
            &mut engine,
            top_of(*block),
            Selection::single(top_of(*block)),
        );
    }
    let edited = top_of(40);
    engine.handle_command(EngineCommand::Edit {
        seq: 1,
        cell: CellId::new(edited.row, edited.column),
        value: Some(number(7.0)),
    });
    engine.handle_command(EngineCommand::Close);
    assert!(
        done(&engine.take_events()).is_empty(),
        "its chunk is unread"
    );

    let _ = run_storage(&mut engine, &recorder);
    assert_eq!(done(&engine.take_events()), [1], "{}", engine.status());
    assert_eq!(engine.sheet().cell(edited), Some(&number(7.0)));
    assert!(!engine.sheet().has_pending_writeback(), "written");
    assert!(engine.is_finished(), "flushed and shut down");
}

#[test]
fn prefetched_chunks_that_do_not_fit_are_not_requested_forever() {
    // More neighbours than one batch holds, so the plan is cut short too.
    let neighbours = (0..21)
        .flat_map(|row| (0..21).map(move |column| ChunkKey::new(row, column)))
        .collect::<Vec<_>>();
    let (mut engine, recorder) = open_with(&neighbours, tiny_cache(10));
    let columns = u64::from(ChunkShape::default().columns);
    let parked = at(top_of(10).row, 10 * columns);
    view(&mut engine, parked, Selection::single(parked));

    let requested = run_storage(&mut engine, &recorder);
    assert!(requested.contains(&ChunkKey::new(10, 10)));
    assert!(
        requested.len() <= neighbours.len(),
        "{} requests for {} chunks",
        requested.len(),
        neighbours.len()
    );
}

#[test]
fn a_view_wider_than_one_batch_loads_each_chunk_once() {
    let wide = (0..600)
        .map(|column| ChunkKey::new(0, column))
        .collect::<Vec<_>>();
    let (mut engine, recorder) = open_with(&wide, tiny_cache(1));
    let columns = 600 * u64::from(ChunkShape::default().columns);
    engine.handle_command(EngineCommand::View {
        region: Some(CellRegion::new(0, 1, 0, columns).expect("valid")),
        selection: Selection::single(at(0, 0)),
    });

    let mut requested = run_storage(&mut engine, &recorder);
    requested.sort_unstable();
    assert_eq!(requested.len(), wide.len());
    assert!(requested == wide, "each chunk once");
}

#[test]
fn undo_loads_the_cell_it_selects() {
    let blocks = [0, 5, 9];
    let (mut engine, recorder) =
        open_with(&blocks.map(|block| ChunkKey::new(block, 0)), tiny_cache(0));
    view(&mut engine, at(0, 0), Selection::single(top_of(5)));
    engine.handle_command(EngineCommand::Edit {
        seq: 1,
        cell: CellId::new(0, 0),
        value: Some(number(2.0)),
    });
    let _ = run_storage(&mut engine, &recorder);
    view(&mut engine, top_of(9), Selection::single(top_of(9)));
    let _ = run_storage(&mut engine, &recorder);
    let _ = engine.take_events();

    engine.handle_command(EngineCommand::Undo { seq: 2 });
    let requested = run_storage(&mut engine, &recorder);
    assert!(requested.contains(&ChunkKey::new(5, 0)), "{requested:?}");
    assert!(sent(&engine.take_events(), ChunkKey::new(5, 0)));
}

#[test]
fn a_canceled_close_catches_up_on_the_view() {
    for flush_fails in [false, true] {
        let (mut engine, recorder) = open(&[ChunkKey::new(0, 0), ChunkKey::new(2, 0)]);
        view(&mut engine, at(0, 0), Selection::single(at(0, 0)));
        let far = top_of(100);
        engine.handle_command(EngineCommand::Edit {
            seq: 1,
            cell: CellId::new(far.row, far.column),
            value: Some(number(1.0)),
        });
        engine.handle_command(EngineCommand::Close);
        let now = Instant::now();
        let _ = engine.poll(now);

        // While saving, a read completes and the screen scrolls on.
        load(
            &mut engine,
            &recorder,
            vec![(ChunkKey::new(0, 0), chunk_with(&[((0, 0), 4.0)]))],
        );
        engine.handle_command(EngineCommand::View {
            region: Some(CellRegion::new(0, top_of(3).row, 0, 1).expect("valid")),
            selection: Selection::single(at(0, 0)),
        });
        let _ = engine.take_events();

        let error = || StorageError::Transaction("disk full".to_owned());
        let write = recorder
            .take()
            .into_iter()
            .find_map(|command| match command {
                StorageCommand::WriteChunks { request_id, .. } => Some(request_id),
                _ => None,
            })
            .expect("closing writes");
        if flush_fails {
            engine.handle_storage_event(written(write, Ok(())), now);
            let _ = engine.poll(now);
            let flush = recorder
                .take()
                .into_iter()
                .find_map(|command| match command {
                    StorageCommand::Flush { flush_id } => Some(flush_id),
                    _ => None,
                });
            engine.handle_storage_event(
                StorageEvent::Flushed {
                    flush_id: flush.expect("flushes once written"),
                    result: Err(error()),
                },
                now,
            );
        } else {
            engine.handle_storage_event(written(write, Err(error())), now);
        }

        assert!(engine.status().contains("Close canceled"));
        assert!(
            sent(&engine.take_events(), ChunkKey::new(0, 0)),
            "the chunk that loaded meanwhile (flush_fails: {flush_fails})"
        );
        let (_, _, keys) = recorder.last_load().expect("the scrolled view is planned");
        assert_eq!(keys, [ChunkKey::new(2, 0)]);
    }
}

fn jump(engine: &mut Engine, seq: u64, from: CellPosition, arrow: Arrow) {
    let geometry = engine.geometry_version();
    engine.handle_command(EngineCommand::Jump {
        seq,
        from,
        arrow,
        geometry,
    });
}

/// Where jumps went, and which commands finished.
fn jumped(events: &[EngineEvent]) -> Vec<(u64, CellPosition)> {
    events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::Jumped { seq, position } => Some((*seq, *position)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_jump_waits_for_the_chunk_it_needs() {
    let key = ChunkKey::new(0, 0);
    let (mut engine, recorder) = open(&[key]);
    view(&mut engine, at(0, 0), Selection::single(at(0, 0)));
    jump(&mut engine, 1, at(0, 0), Arrow::Down);
    let events = engine.take_events();
    assert!(jumped(&events).is_empty() && done(&events).is_empty());

    let cells = [((0, 0), 1.0), ((1, 0), 1.0), ((2, 0), 1.0), ((9, 0), 1.0)];
    load(&mut engine, &recorder, vec![(key, chunk_with(&cells))]);
    let events = engine.take_events();
    assert_eq!(jumped(&events), [(1, at(2, 0))]);
    assert_eq!(done(&events), [1]);
}

#[test]
fn a_jump_loads_the_chunks_it_needs_one_by_one() {
    // Bounds of these chunks are unknown, so any could hold the last column.
    let chunks = (0..20)
        .map(|block| ChunkKey::new(block, 0))
        .collect::<Vec<_>>();
    let (mut engine, recorder) = open_with(&chunks, tiny_cache(0));
    view(&mut engine, top_of(99), Selection::single(top_of(99)));
    jump(&mut engine, 1, at(1, 0), Arrow::Right);
    let mut requested = run_storage(&mut engine, &recorder);
    let events = engine.take_events();
    assert_eq!(jumped(&events), [(1, at(1, 0))], "all data is in column A");
    requested.sort_unstable();
    assert_eq!(requested, chunks, "each once, although none stays cached");
    assert!(
        engine.sheet().cache_stats().resident_chunks <= 1,
        "none stays pinned"
    );
}

#[test]
fn a_jump_sees_the_edits_sent_before_it() {
    let (mut engine, _) = open(&[]);
    engine.handle_command(EngineCommand::Edit {
        seq: 1,
        cell: CellId::new(4, 91),
        value: Some(number(1.0)),
    });
    jump(&mut engine, 2, at(0, 0), Arrow::Right);
    assert_eq!(jumped(&engine.take_events()), [(2, at(0, 91))]);
}

#[test]
fn a_refused_jump_finishes_without_a_target() {
    let key = ChunkKey::new(0, 0);
    let (mut engine, recorder) = open(&[key]);
    engine.handle_command(EngineCommand::Jump {
        seq: 1,
        from: at(0, 0),
        arrow: Arrow::Down,
        geometry: engine.geometry_version() + 1,
    });
    let events = engine.take_events();
    assert_eq!((jumped(&events), done(&events)), (vec![], vec![1]));

    view(&mut engine, at(0, 0), Selection::single(at(0, 0)));
    let (request_id, view_epoch, _) = recorder.last_load().expect("requested");
    jump(&mut engine, 2, at(0, 0), Arrow::Down);
    engine.handle_storage_event(
        StorageEvent::ChunksLoaded(LoadResult {
            request_id,
            view_epoch,
            result: Ok(LoadedBatch {
                chunks: Vec::new(),
                unreadable: vec![UnreadableChunk {
                    key,
                    error: StorageError::Codec("bad bytes".to_owned()),
                }],
            }),
        }),
        Instant::now(),
    );
    let events = engine.take_events();
    assert_eq!((jumped(&events), done(&events)), (vec![], vec![2]));
    assert!(engine.status().contains("could not be read"));
}
