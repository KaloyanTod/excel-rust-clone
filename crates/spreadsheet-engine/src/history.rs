//! Undo/redo stacks of applied transactions.

use std::collections::VecDeque;

use spreadsheet_core::Selection;
use spreadsheet_paging::{CellChange, StructureEdit};

/// What a transaction changed.
#[derive(Debug, Clone)]
pub(crate) enum Change {
    /// Cell values, with the batch that reverses them.
    Cells {
        forward: Vec<CellChange>,
        inverse: Vec<CellChange>,
    },
    /// An inserted or deleted range of rows or columns.
    Structure(StructureEdit),
}

/// One user-level operation.
#[derive(Debug, Clone)]
pub(crate) struct Transaction {
    pub(crate) label: &'static str,
    pub(crate) change: Change,
    /// Selection when the operation happened, restored by undo and redo.
    pub(crate) selection: Selection,
}

/// Which way to walk through the history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Undo,
    Redo,
}

/// Bounded undo history; recording a new operation discards the redo branch.
#[derive(Debug)]
pub(crate) struct History {
    undo: VecDeque<Transaction>,
    redo: Vec<Transaction>,
    depth: usize,
}

impl History {
    /// An empty history that keeps up to `depth` steps.
    pub(crate) fn new(depth: usize) -> Self {
        Self {
            undo: VecDeque::new(),
            redo: Vec::new(),
            depth: depth.max(1),
        }
    }

    /// Records a transaction and returns the oldest ones that no longer fit.
    /// Discarded redo entries are not returned: they are already undone.
    pub(crate) fn record(&mut self, transaction: Transaction) -> Vec<Transaction> {
        self.redo.clear();
        self.undo.push_back(transaction);
        let mut evicted = Vec::new();
        while self.undo.len() > self.depth {
            evicted.extend(self.undo.pop_front());
        }
        evicted
    }

    /// Forgets everything and returns the transactions undo could still apply.
    pub(crate) fn clear(&mut self) -> Vec<Transaction> {
        self.redo.clear();
        self.undo.drain(..).collect()
    }

    /// Whether there is a step in this direction.
    pub(crate) fn can(&self, direction: Direction) -> bool {
        match direction {
            Direction::Undo => !self.undo.is_empty(),
            Direction::Redo => !self.redo.is_empty(),
        }
    }

    /// The next step in this direction. It stays where it is until [`Self::complete`].
    pub(crate) fn peek(&self, direction: Direction) -> Option<&Transaction> {
        match direction {
            Direction::Undo => self.undo.back(),
            Direction::Redo => self.redo.last(),
        }
    }

    /// Moves the next transaction in `direction` onto the opposite stack.
    pub(crate) fn complete(&mut self, direction: Direction) -> Option<&Transaction> {
        match direction {
            Direction::Undo => {
                let transaction = self.undo.pop_back()?;
                self.redo.push(transaction);
                self.redo.last()
            }
            Direction::Redo => {
                let transaction = self.redo.pop()?;
                self.undo.push_back(transaction);
                self.undo.back()
            }
        }
    }
}
