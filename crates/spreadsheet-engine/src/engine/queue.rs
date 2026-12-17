//! Document commands, run in order; a command waiting for chunks holds the rest.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Restructure {
    Insert,
    Delete,
}

/// A document command waiting its turn.
#[derive(Debug, Clone)]
pub(super) enum Op {
    Edit {
        cell: CellId,
        value: Option<Cell>,
    },
    Clear {
        region: CellRegion,
        geometry: u64,
    },
    Restructure {
        axis: DimensionAxis,
        kind: Restructure,
        at: u64,
        count: u64,
        geometry: u64,
    },
    History(Direction),
}

#[derive(Debug, Clone)]
pub(super) struct Queued {
    seq: CommandSeq,
    op: Op,
    /// Chunks pinned while this command waits for them to load.
    pins: Vec<ChunkKey>,
}

/// What the command at the front of the queue needs.
pub(super) enum Step {
    Run,
    Wait(Vec<ChunkKey>),
    Refuse(Option<String>),
}

/// Status shown when a command was issued against row and column maps that
/// changed before the engine received it.
const STALE_GEOMETRY: &str =
    "The rows or columns changed before this command arrived; nothing was done";

const UNREADABLE: &str =
    "These cells could not be read from disk and are read-only until the workbook is reopened";

impl Engine {
    pub(super) fn enqueue(&mut self, seq: CommandSeq, op: Op) {
        if !self.accepts_edits() {
            self.events.push(EngineEvent::Done(seq));
            return;
        }
        self.queue.push_back(Queued {
            seq,
            op,
            pins: Vec::new(),
        });
        self.process_queue();
    }

    /// Runs queued commands in order until one must wait for chunks.
    pub(super) fn process_queue(&mut self) {
        while self.sheet.is_open() {
            let Some(front) = self.queue.front() else {
                break;
            };
            match self.step(&front.op) {
                Step::Wait(keys) => {
                    let front = self.queue.front_mut().expect("front exists");
                    if front.pins.is_empty() {
                        for key in &keys {
                            self.sheet.pin_chunk(*key);
                        }
                        front.pins = keys;
                        self.plan_view();
                    }
                    self.status = "Loading cells...".to_owned();
                    break;
                }
                Step::Refuse(message) => {
                    let queued = self.queue.pop_front().expect("front exists");
                    if let Some(message) = message {
                        self.status = message;
                    }
                    self.finish_queued(queued);
                }
                Step::Run => {
                    let queued = self.queue.pop_front().expect("front exists");
                    self.run(queued.op.clone());
                    self.finish_queued(queued);
                }
            }
        }
    }

    pub(super) fn finish_queued(&mut self, queued: Queued) {
        for key in queued.pins {
            self.sheet.unpin_chunk(key);
        }
        self.sync_view();
        self.events.push(EngineEvent::Done(queued.seq));
    }

    pub(super) fn step(&self, op: &Op) -> Step {
        match op {
            Op::Edit { cell, .. } => {
                let Some(position) = self.sheet.position_of(*cell) else {
                    return Step::Refuse(Some(
                        "The edited cell's row or column was deleted; the edit was not applied"
                            .to_owned(),
                    ));
                };
                self.readiness(self.sheet.chunk_key_of(position).into_iter().collect())
            }
            Op::Clear { region, geometry } => {
                if *geometry != self.geometry_version {
                    return Step::Refuse(Some(STALE_GEOMETRY.to_owned()));
                }
                let keys = self.sheet.allocated_chunks_in(*region);
                if keys.len() > self.config.max_range_chunks {
                    return Step::Refuse(Some(format!(
                        "The selection spans {} stored chunks; clear at most {} at a time",
                        keys.len(),
                        self.config.max_range_chunks
                    )));
                }
                self.readiness(keys)
            }
            Op::Restructure { geometry, .. } => {
                if *geometry == self.geometry_version {
                    Step::Run
                } else {
                    Step::Refuse(Some(STALE_GEOMETRY.to_owned()))
                }
            }
            Op::History(direction) => {
                let Some(transaction) = self.history.peek(*direction) else {
                    return Step::Refuse(None);
                };
                let changes = match &transaction.change {
                    Change::Cells { forward, inverse } => match direction {
                        Direction::Undo => inverse,
                        Direction::Redo => forward,
                    },
                    // A map swap needs no cell data, so it never waits.
                    Change::Structure(_) => return Step::Run,
                };
                let mut keys = changes
                    .iter()
                    .filter_map(|change| self.sheet.chunk_key_of(change.position))
                    .collect::<Vec<_>>();
                keys.sort_unstable();
                keys.dedup();
                self.readiness(keys)
            }
        }
    }

    pub(super) fn readiness(&self, keys: Vec<ChunkKey>) -> Step {
        if self.sheet.first_unreadable(keys.iter().copied()).is_some() {
            Step::Refuse(Some(UNREADABLE.to_owned()))
        } else if self
            .sheet
            .keys_requiring_load(keys.iter().copied())
            .is_empty()
        {
            Step::Run
        } else {
            Step::Wait(keys)
        }
    }

    pub(super) fn run(&mut self, op: Op) {
        if self.status == "Loading cells..." {
            self.status = "Ready".to_owned();
        }
        match op {
            Op::Edit { cell, value } => {
                let Some(position) = self.sheet.position_of(cell) else {
                    return;
                };
                let change = CellChange {
                    position,
                    cell: value,
                };
                match self.apply_recorded(vec![change], "edit") {
                    Ok(()) => {}
                    Err(SheetError::ChunkUnreadable(_)) => self.status = UNREADABLE.to_owned(),
                    Err(error) => {
                        tracing::error!(%error, ?position, "cell edit failed");
                        self.status = format!("Edit failed: {error}");
                    }
                }
            }
            Op::Clear { region, .. } => self.clear_range(region),
            Op::Restructure {
                axis,
                kind,
                at,
                count,
                ..
            } => self.restructure(axis, kind, at, count),
            Op::History(direction) => self.apply_history(direction),
        }
    }

    pub(super) fn clear_range(&mut self, region: CellRegion) {
        let changes = match self.sheet.populated_cells_in(region) {
            Ok(positions) => positions
                .into_iter()
                .map(CellChange::clear)
                .collect::<Vec<_>>(),
            Err(error) => {
                self.status = format!("Could not clear: {error}");
                return;
            }
        };
        if let Err(error) = self.apply_recorded(changes, "clear") {
            self.status = format!("Could not clear: {error}");
        }
    }

    pub(super) fn restructure(
        &mut self,
        axis: DimensionAxis,
        kind: Restructure,
        at: u64,
        count: u64,
    ) {
        let result = match kind {
            Restructure::Insert => self.sheet.insert(axis, at, count),
            Restructure::Delete => self.sheet.delete(axis, at, count),
        };
        let noun = match (axis, count) {
            (DimensionAxis::Row, 1) => "row",
            (DimensionAxis::Row, _) => "rows",
            (DimensionAxis::Column, 1) => "column",
            (DimensionAxis::Column, _) => "columns",
        };
        let (verb, label) = match (kind, axis) {
            (Restructure::Insert, DimensionAxis::Row) => ("Inserted", "insert rows"),
            (Restructure::Insert, DimensionAxis::Column) => ("Inserted", "insert columns"),
            (Restructure::Delete, DimensionAxis::Row) => ("Deleted", "delete rows"),
            (Restructure::Delete, DimensionAxis::Column) => ("Deleted", "delete columns"),
        };
        match result {
            Ok(edit) => {
                // `None` means nothing at or after the edit had content, so
                // the sheet looks the same and there is nothing to undo.
                if let Some(edit) = edit {
                    self.record_structure(label, edit);
                }
                self.status = format!("{verb} {count} {noun}");
            }
            Err(SheetError::ContentWouldLeaveSheet { axis }) => {
                self.status = format!(
                    "Can't insert here: data would be pushed past the last {axis} of the sheet"
                );
            }
            Err(error) => self.status = format!("Could not {label}: {error}"),
        }
    }

    pub(super) fn record_structure(&mut self, label: &'static str, edit: StructureEdit) {
        self.geometry_changed();
        self.record(Transaction {
            label,
            change: Change::Structure(edit),
            selection: self.selection,
        });
    }
}
