use std::{cell::RefCell, rc::Rc, sync::Arc, time::Instant};

use spreadsheet_core::{
    Cell, CellId, CellPosition, CellRegion, CellValue, ChunkKey, Coverage, DecodedChunk,
    DimensionAxis, EngineCommand, EngineEvent, LoadedChunk, LocalCellPosition, Selection,
    SheetView, ViewChunk,
};
use spreadsheet_storage::{
    LoadResult, LoadedBatch, OpenResult, OpenedWorkbook, StorageCommand, StorageEvent, StoragePort,
    StorageSubmitError,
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
}

fn open(allocated: &[ChunkKey]) -> (Engine, Recorder) {
    let recorder = Recorder::default();
    let mut engine = Engine::new(Box::new(recorder.clone()), EngineConfig::default());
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
