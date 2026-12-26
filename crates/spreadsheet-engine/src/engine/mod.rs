//! [`Engine`]: the workbook's owner, driven by commands from the screen and
//! completions from storage. Its methods are grouped by concern in the child
//! modules.

mod persistence;
mod queue;
mod stats;
mod undo;
mod view;

use queue::{Op, Queued, Restructure};
use stats::StatsKey;

use std::{
    collections::{HashSet, VecDeque},
    time::{Duration, Instant},
};

use spreadsheet_core::{
    Cell, CellId, CellPosition, CellRegion, ChunkKey, CloseState, CommandSeq, Coverage,
    DimensionAxis, EngineCommand, EngineEvent, EngineState, FlushId, RequestId, Selection,
    SelectionStats, SheetError,
};
use spreadsheet_paging::{
    CacheConfig, CellChange, Jump, JumpStep, ReclaimStep, StructureEdit, VirtualSheet,
};
use spreadsheet_storage::{
    LoadedBatch, OpenedWorkbook, StorageCommand, StorageError, StorageEvent, StoragePort,
};

use crate::{
    backoff::Backoff,
    history::{Change, Direction, History, Transaction},
};

/// Timing, history, and safety limits for the engine.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Decoded chunk cache policy.
    pub cache: CacheConfig,
    /// Quiet time after the last document change before writing.
    pub write_debounce: Duration,
    /// Longest time a change may wait while edits keep arriving.
    pub write_max_delay: Duration,
    /// First retry delay after a storage failure; doubles per failure.
    pub retry_initial: Duration,
    /// Largest retry delay.
    pub retry_max: Duration,
    /// Number of undoable operations kept.
    pub undo_depth: usize,
    /// Operations touching more cells than this are applied without undo.
    pub max_undo_cells: usize,
    /// Range operations touching more allocated chunks than this are refused.
    pub max_range_chunks: usize,
    /// Inputs written into a newly created workbook (not undoable).
    pub seed_new_workbook: Vec<(CellPosition, String)>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            cache: CacheConfig::default(),
            write_debounce: Duration::from_millis(400),
            write_max_delay: Duration::from_secs(2),
            retry_initial: Duration::from_millis(250),
            retry_max: Duration::from_secs(10),
            undo_depth: 100,
            max_undo_cells: 100_000,
            max_range_chunks: 64,
            seed_new_workbook: Vec::new(),
        }
    }
}

/// How far closing has come: `Open`, `Saving` (every change is being written),
/// `Flushing` (waiting until it is safely on disk), `Stopping` (the storage
/// worker was told to stop), `Stopped`. A failed write or flush leads back to
/// `Open`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseStage {
    Open,
    Saving(FlushId),
    Flushing(FlushId),
    Stopping,
    Stopped,
}

/// The workbook's owner.
///
/// It owns the paged [`VirtualSheet`], undo history, the queue of document
/// commands, debounced writeback with retry backoff, the reclaimer, the close
/// protocol, and the screen's view: which chunks the screen holds and what
/// changed in them. It runs no thread itself: the caller feeds it commands
/// and storage events, calls [`Self::poll`] when it asks to be woken, and
/// forwards [`Self::take_events`] to the screen. Tests drive it directly.
pub struct Engine {
    sheet: VirtualSheet,
    storage: Box<dyn StoragePort>,
    config: EngineConfig,
    queue: VecDeque<Queued>,
    history: History,
    selection: Selection,
    view_region: Option<CellRegion>,
    view_epoch: u64,
    planned_region: Option<CellRegion>,
    /// Chunks the screen holds; changes inside them are sent as cells.
    sent: HashSet<ChunkKey>,
    active_key: Option<ChunkKey>,
    geometry_version: u64,
    seen_revision: u64,
    last_change: Option<Instant>,
    dirty_since: Option<Instant>,
    urgent_since: Option<Instant>,
    save_requested: bool,
    write_backoff: Backoff,
    load_backoff: Backoff,
    close: CloseStage,
    close_requested: bool,
    storage_disconnected: bool,
    reclaim_busy: bool,
    loads_completed: u64,
    stats_key: Option<StatsKey>,
    stats: Option<SelectionStats>,
    stats_pins: Vec<ChunkKey>,
    status: String,
    events: Vec<EngineEvent>,
    sent_status: Option<String>,
    sent_state: Option<EngineState>,
    sent_stats: Option<Option<SelectionStats>>,
}

impl Engine {
    /// Creates an engine whose workbook is opening. The caller has already
    /// asked `storage` to open the workbook.
    #[must_use]
    pub fn new(storage: Box<dyn StoragePort>, config: EngineConfig) -> Self {
        let sheet = VirtualSheet::opening(config.cache);
        let seen_revision = sheet.revision();
        Self {
            sheet,
            storage,
            queue: VecDeque::new(),
            history: History::new(config.undo_depth),
            selection: Selection::default(),
            view_region: None,
            view_epoch: 0,
            planned_region: None,
            sent: HashSet::new(),
            active_key: None,
            geometry_version: 0,
            seen_revision,
            last_change: None,
            dirty_since: None,
            urgent_since: None,
            save_requested: false,
            write_backoff: Backoff::new(config.retry_initial, config.retry_max),
            load_backoff: Backoff::new(config.retry_initial, config.retry_max),
            close: CloseStage::Open,
            close_requested: false,
            storage_disconnected: false,
            reclaim_busy: false,
            loads_completed: 0,
            stats_key: None,
            stats: None,
            stats_pins: Vec::new(),
            status: "Opening workbook...".to_owned(),
            events: Vec::new(),
            sent_status: None,
            sent_state: None,
            sent_stats: None,
            config,
        }
    }

    /// The authoritative sheet.
    #[must_use]
    pub const fn sheet(&self) -> &VirtualSheet {
        &self.sheet
    }

    /// The message the status bar shows.
    #[must_use]
    pub fn status(&self) -> &str {
        &self.status
    }

    /// Version of the row and column maps the screen must name in commands
    /// that address visible positions.
    #[must_use]
    pub const fn geometry_version(&self) -> u64 {
        self.geometry_version
    }

    /// Returns whether the storage worker is gone, so nothing more can
    /// happen and the engine's thread may stop.
    #[must_use]
    pub const fn is_finished(&self) -> bool {
        matches!(self.close, CloseStage::Stopped)
    }

    /// Takes the events produced since the last call, in order.
    pub fn take_events(&mut self) -> Vec<EngineEvent> {
        std::mem::take(&mut self.events)
    }

    /// Whether document commands are taken: not while closing or without storage.
    fn accepts_edits(&self) -> bool {
        matches!(self.close, CloseStage::Open)
            && !self.close_requested
            && !self.storage_disconnected
    }

    /// What the screen should know about the engine right now.
    fn state(&self) -> EngineState {
        let stats = self.sheet.cache_stats();
        EngineState {
            can_undo: self.history.can(Direction::Undo),
            can_redo: self.history.can(Direction::Redo),
            accepts_edits: self.accepts_edits(),
            close: match self.close {
                CloseStage::Open => CloseState::Open,
                CloseStage::Saving(_) => CloseState::Saving,
                CloseStage::Flushing(_) => CloseState::Flushing,
                CloseStage::Stopping => CloseState::Stopping,
                CloseStage::Stopped => CloseState::Stopped,
            },
            close_requested: self.close_requested,
            waiting: !self.queue.is_empty(),
            unsaved: self.sheet.has_pending_writeback() || !self.queue.is_empty(),
            resident_chunks: stats.resident_chunks,
            resident_bytes: stats.resident_bytes,
            unreadable_chunks: stats.unreadable_chunks,
        }
    }

    /// Applies one command from the screen.
    pub fn handle_command(&mut self, command: EngineCommand) {
        match command {
            EngineCommand::View { region, selection } => self.set_view(region, selection),
            EngineCommand::Edit { seq, cell, value } => {
                self.enqueue(seq, Op::Edit { cell, value });
            }
            EngineCommand::Clear {
                seq,
                region,
                geometry,
            } => self.enqueue(seq, Op::Clear { region, geometry }),
            EngineCommand::Insert {
                seq,
                axis,
                at,
                count,
                geometry,
            } => self.enqueue(
                seq,
                Op::Restructure {
                    axis,
                    kind: Restructure::Insert,
                    at,
                    count,
                    geometry,
                },
            ),
            EngineCommand::Delete {
                seq,
                axis,
                at,
                count,
                geometry,
            } => self.enqueue(
                seq,
                Op::Restructure {
                    axis,
                    kind: Restructure::Delete,
                    at,
                    count,
                    geometry,
                },
            ),
            EngineCommand::Jump {
                seq,
                from,
                arrow,
                geometry,
            } => self.enqueue(
                seq,
                Op::Jump {
                    jump: Jump::new(from, arrow),
                    geometry,
                },
            ),
            EngineCommand::Resize { axis, id, size } => self.resize(axis, id, size),
            EngineCommand::Undo { seq } => self.enqueue(seq, Op::History(Direction::Undo)),
            EngineCommand::Redo { seq } => self.enqueue(seq, Op::History(Direction::Redo)),
            EngineCommand::Save => self.save(),
            EngineCommand::Close => self.close_requested = true,
        }
        self.finish_batch();
    }

    /// Applies one storage completion.
    pub fn handle_storage_event(&mut self, event: StorageEvent, now: Instant) {
        if matches!(self.close, CloseStage::Stopping | CloseStage::Stopped)
            && !matches!(event, StorageEvent::WorkerStopped)
        {
            return;
        }
        match event {
            StorageEvent::Opened(opened) => self.workbook_opened(opened.result),
            StorageEvent::ChunksLoaded(loaded) => {
                self.chunks_loaded(loaded.request_id, loaded.view_epoch, loaded.result, now);
            }
            StorageEvent::ChunksWritten(written) => {
                self.chunks_written(written.request_id, written.result, now);
            }
            StorageEvent::Flushed { flush_id, result } => self.flushed(flush_id, result),
            StorageEvent::WorkerStopped
                if matches!(self.close, CloseStage::Stopping | CloseStage::Stopped) =>
            {
                self.close = CloseStage::Stopped;
            }
            // Nobody asked it to stop, so it died.
            StorageEvent::WorkerStopped => self.disconnected(),
        }
        self.finish_batch();
    }

    /// Advances timers: debounced writeback, retries, reclamation and the
    /// close protocol. Returns how long until the next call is needed.
    pub fn poll(&mut self, now: Instant) -> Option<Duration> {
        self.observe_changes(now);
        self.advance_close(now);
        // Read again what failed, once the delay is over.
        if self.sheet.has_deferred_loads() && !self.load_backoff.is_waiting(now) {
            self.sheet.retry_deferred_loads();
            self.plan_view();
        }
        // Unsaved chunks cannot leave memory, so a full cache is a reason to write
        // now; so is Ctrl+S.
        if self.sheet.is_over_budget() && self.sheet.has_submittable_writeback() {
            let _ = self.urgent_since.get_or_insert(now);
        }
        if self.save_requested && self.sheet.has_submittable_writeback() {
            let _ = self.urgent_since.get_or_insert(now);
        }
        self.reclaim();
        if self.write_due_at().is_some_and(|due| due <= now) {
            self.submit_writeback();
        }
        self.submit_close_flush_if_ready();
        if self.save_requested && !self.sheet.has_pending_writeback() && self.queue.is_empty() {
            self.save_requested = false;
            self.status = "All changes saved".to_owned();
        }
        self.finish_batch();
        self.next_wakeup(now)
    }

    /// Emits status, state and selection totals that changed during this
    /// batch.
    fn finish_batch(&mut self) {
        self.refresh_selection_stats();
        if self.sent_status.as_deref() != Some(self.status.as_str()) {
            self.sent_status = Some(self.status.clone());
            self.events.push(EngineEvent::Status(self.status.clone()));
        }
        let state = self.state();
        if self.sent_state != Some(state) {
            self.sent_state = Some(state);
            self.events.push(EngineEvent::State(state));
        }
        if self.sent_stats != Some(self.stats) {
            self.sent_stats = Some(self.stats);
            self.events.push(EngineEvent::SelectionStats(self.stats));
        }
    }
}
