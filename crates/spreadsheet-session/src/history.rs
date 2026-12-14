//! Undo/redo stacks of applied cell transactions.

use std::collections::VecDeque;

use spreadsheet_core::{CellChange, Selection};

/// One user-level operation and the batch that reverses it.
#[derive(Debug, Clone)]
pub(crate) struct Transaction {
    pub(crate) label: &'static str,
    pub(crate) forward: Vec<CellChange>,
    pub(crate) inverse: Vec<CellChange>,
    /// Selection when the operation happened, restored by undo and redo.
    pub(crate) selection: Selection,
}

impl Transaction {
    /// Returns the batch that moves the document in the given direction.
    pub(crate) fn changes(&self, direction: Direction) -> &[CellChange] {
        match direction {
            Direction::Undo => &self.inverse,
            Direction::Redo => &self.forward,
        }
    }
}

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
    pub(crate) fn new(depth: usize) -> Self {
        Self {
            undo: VecDeque::new(),
            redo: Vec::new(),
            depth: depth.max(1),
        }
    }

    pub(crate) fn record(&mut self, transaction: Transaction) {
        self.redo.clear();
        self.undo.push_back(transaction);
        while self.undo.len() > self.depth {
            let _ = self.undo.pop_front();
        }
    }

    pub(crate) fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }

    pub(crate) fn can(&self, direction: Direction) -> bool {
        match direction {
            Direction::Undo => !self.undo.is_empty(),
            Direction::Redo => !self.redo.is_empty(),
        }
    }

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
