//! Undo history and reclamation of deleted rows and columns.

use super::*;

/// Chunks the reclaimer may clean per [`Engine::poll`].
const RECLAIM_STEPS_PER_POLL: usize = 8;

impl Engine {
    /// Undoes or redoes one step and selects what was selected when it was made.
    /// Cell changes are applied like any edit; an insert or delete only puts the
    /// earlier row or column map back.
    pub(super) fn apply_history(&mut self, direction: Direction) {
        let Some(transaction) = self.history.peek(direction) else {
            return;
        };
        let label = transaction.label;
        let applied = match &transaction.change {
            Change::Cells { forward, inverse } => {
                let changes = match direction {
                    Direction::Undo => inverse.clone(),
                    Direction::Redo => forward.clone(),
                };
                self.apply_cells(&changes).map(|_| ())
            }
            Change::Structure(edit) => {
                let edit = edit.clone();
                match direction {
                    Direction::Undo => self.sheet.apply_axis(edit.axis, &edit.before, &[]),
                    Direction::Redo => {
                        self.sheet
                            .apply_axis(edit.axis, &edit.after, &edit.detached);
                    }
                }
                self.geometry_changed();
                Ok(())
            }
        };
        match applied {
            Ok(()) => {
                if let Some(transaction) = self.history.complete(direction) {
                    self.selection = transaction.selection;
                    self.sheet.set_restore_point(self.selection.active());
                    self.events.push(EngineEvent::Select(self.selection));
                    self.refresh_active_pin();
                    self.plan_view();
                    self.sync_view();
                }
                self.status = match direction {
                    Direction::Undo => format!("Undid {label}"),
                    Direction::Redo => format!("Redid {label}"),
                };
            }
            Err(error) => {
                self.status = match direction {
                    Direction::Undo => format!("Could not undo: {error}"),
                    Direction::Redo => format!("Could not redo: {error}"),
                };
            }
        }
    }

    /// Records a transaction and lets the reclaimer clear deleted rows or
    /// columns that undo can no longer bring back.
    pub(super) fn record(&mut self, transaction: Transaction) {
        let evicted = self.history.record(transaction);
        self.release(evicted);
    }

    /// Forgets all steps, for example after a change too large to record.
    pub(super) fn clear_history(&mut self) {
        let dropped = self.history.clear();
        self.release(dropped);
    }

    /// Lets the cells of deleted rows and columns go once no step can restore them.
    pub(super) fn release(&mut self, transactions: Vec<Transaction>) {
        for transaction in transactions {
            if let Change::Structure(edit) = transaction.change
                && !edit.detached.is_empty()
            {
                self.sheet.release_detached(edit.axis, &edit.detached);
            }
        }
    }

    /// Applies cell changes and records how to reverse them. A change that changes
    /// nothing is not recorded; one with too many cells is applied, but the
    /// history before it is dropped.
    pub(super) fn apply_recorded(
        &mut self,
        changes: Vec<CellChange>,
        label: &'static str,
    ) -> Result<(), SheetError> {
        if changes.is_empty() {
            return Ok(());
        }
        let inverse = self.apply_cells(&changes)?;
        let changed = changes
            .iter()
            .zip(inverse.iter().rev())
            .any(|(change, previous)| change.cell != previous.cell);
        if !changed {
            return Ok(());
        }
        if changes.len() > self.config.max_undo_cells {
            self.clear_history();
            self.status = format!("This {label} was too large to undo");
            return Ok(());
        }
        self.record(Transaction {
            label,
            change: Change::Cells {
                forward: changes,
                inverse,
            },
            selection: self.selection,
        });
        Ok(())
    }

    /// Clears stored cells of deleted rows or columns that undo can no
    /// longer restore, a few chunks per call.
    pub(super) fn reclaim(&mut self) {
        self.reclaim_busy = false;
        if !self.queue.is_empty() || !self.sheet.has_reclaim_work() {
            return;
        }
        for _ in 0..RECLAIM_STEPS_PER_POLL {
            match self.sheet.reclaim_step() {
                ReclaimStep::Idle => return,
                ReclaimStep::Progress => {}
                ReclaimStep::Waiting(_) => {
                    // The chunk is pinned; planning again submits its load,
                    // and the load's completion wakes the next poll.
                    self.plan_view();
                    return;
                }
            }
        }
        self.reclaim_busy = self.sheet.has_reclaim_work();
    }
}
