//! Document commands, run in order; a command waiting for chunks holds the rest.

use spreadsheet_core::UNREADABLE_STATUS;

use super::*;

/// Whether rows or columns are inserted or deleted.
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
    /// Changes nothing, but waits its turn to see the edits before it.
    Jump {
        jump: Jump,
        geometry: u64,
    },
}

/// A command, its number, and what it holds while it waits.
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
    /// The jump is over, and this is where it goes.
    Jumped(CellPosition),
    Wait(Vec<ChunkKey>),
    Refuse(Option<String>),
}

/// Status while the first command in the queue waits for chunks.
const LOADING: &str = "Loading cells...";

/// Status shown when a command was issued against row and column maps that
/// changed before the engine received it.
const STALE_GEOMETRY: &str =
    "The rows or columns changed before this command arrived; nothing was done";

impl Engine {
    /// Adds a command and runs what can run. A refused command is only acknowledged.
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
            let Some(mut queued) = self.queue.pop_front() else {
                break;
            };
            match self.step(&mut queued.op) {
                Step::Wait(keys) => {
                    let new = queued.pins != keys;
                    if new {
                        for key in &keys {
                            self.sheet.pin_chunk(*key);
                        }
                        // A jump is done with the chunk it waited for before.
                        for key in std::mem::replace(&mut queued.pins, keys) {
                            self.sheet.unpin_chunk(key);
                        }
                    }
                    self.queue.push_front(queued);
                    if new {
                        self.plan_view();
                    }
                    self.status = LOADING.to_owned();
                    break;
                }
                Step::Refuse(message) => {
                    if let Some(message) = message {
                        self.status = message;
                    }
                    self.finish_queued(queued);
                }
                Step::Jumped(position) => {
                    self.loading_ended();
                    self.events.push(EngineEvent::Jumped {
                        seq: queued.seq,
                        position,
                    });
                    self.finish_queued(queued);
                }
                Step::Run => {
                    self.loading_ended();
                    self.run(queued.op.clone());
                    self.finish_queued(queued);
                }
            }
        }
    }

    /// Releases the command's chunks, sends the screen what changed, and
    /// acknowledges the command. In that order: the screen drops its own copy of
    /// an edit when the acknowledgement arrives.
    pub(super) fn finish_queued(&mut self, queued: Queued) {
        for key in queued.pins {
            self.sheet.unpin_chunk(key);
        }
        self.sync_view();
        self.events.push(EngineEvent::Done(queued.seq));
    }

    /// Clears the loading status, but no other message.
    fn loading_ended(&mut self) {
        if self.status == LOADING {
            self.status = "Ready".to_owned();
        }
    }

    /// Decides what the command needs without changing the sheet: it can run, must
    /// wait for chunks, or is refused (its row was deleted, it was issued against
    /// an outdated view, or its cells cannot be read).
    pub(super) fn step(&self, op: &mut Op) -> Step {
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
            Op::Jump { jump, geometry } => {
                if *geometry != self.geometry_version {
                    return Step::Refuse(None);
                }
                match self.sheet.jump_step(jump) {
                    Ok(JumpStep::At(position)) => Step::Jumped(position),
                    Ok(JumpStep::Load(key)) => Step::Wait(vec![key]),
                    Err(_) => Step::Refuse(Some(UNREADABLE_STATUS.to_owned())),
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

    /// Whether a command that touches these chunks can run now.
    pub(super) fn readiness(&self, keys: Vec<ChunkKey>) -> Step {
        if self.sheet.first_unreadable(keys.iter().copied()).is_some() {
            Step::Refuse(Some(UNREADABLE_STATUS.to_owned()))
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

    /// Carries out a command whose chunks are all loaded.
    pub(super) fn run(&mut self, op: Op) {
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
                    Err(SheetError::ChunkUnreadable(_)) => {
                        self.status = UNREADABLE_STATUS.to_owned()
                    }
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
            Op::Jump { .. } => {}
        }
    }

    /// Clears every filled cell of the region as one step for undo.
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

    /// Inserts or deletes rows or columns and says what happened.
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

    /// Sends the new row and column maps to the screen and records the step for undo.
    pub(super) fn record_structure(&mut self, label: &'static str, edit: StructureEdit) {
        self.geometry_changed();
        self.record(Transaction {
            label,
            change: Change::Structure(edit),
            selection: self.selection,
        });
    }
}
