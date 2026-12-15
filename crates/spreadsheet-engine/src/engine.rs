//! [`Engine`]: the workbook's owner, driven by commands from the screen and
//! completions from storage.

use std::{
    collections::{HashSet, VecDeque},
    time::{Duration, Instant},
};

use spreadsheet_core::{
    CacheConfig, Cell, CellChange, CellId, CellPosition, CellRegion, CellValue, ChunkKey,
    CloseState, CommandSeq, Coverage, DimensionAxis, EngineCommand, EngineEvent, EngineState,
    FlushId, ReclaimStep, RequestId, Selection, SelectionStats, SheetError, StructureEdit,
    VirtualSheet,
};
use spreadsheet_storage::{
    LoadedBatch, OpenedWorkbook, StorageCommand, StorageError, StorageEvent, StoragePort,
};

use crate::{
    backoff::Backoff,
    history::{Change, Direction, History, Transaction},
};

/// Chunks the reclaimer may clean per [`Engine::poll`].
const RECLAIM_STEPS_PER_POLL: usize = 8;

/// Delay between reclaimer batches while work remains.
const RECLAIM_INTERVAL: Duration = Duration::from_millis(16);

/// Chunks around the visible region the screen keeps when they are resident,
/// so scrolling into them needs no round trip.
const VIEW_MARGIN_CHUNKS: u64 = 1;

/// Most chunks the screen holds at once.
const MAX_VIEW_CHUNKS: usize = 512;

/// Status shown when a command was issued against row and column maps that
/// changed before the engine received it.
const STALE_GEOMETRY: &str =
    "The rows or columns changed before this command arrived; nothing was done";

const UNREADABLE: &str =
    "These cells could not be read from disk and are read-only until the workbook is reopened";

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseStage {
    Open,
    Saving(FlushId),
    Flushing(FlushId),
    Stopping,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restructure {
    Insert,
    Delete,
}

/// A document command waiting its turn.
#[derive(Debug, Clone)]
enum Op {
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
struct Queued {
    seq: CommandSeq,
    op: Op,
    /// Chunks pinned while this command waits for them to load.
    pins: Vec<ChunkKey>,
}

/// What the command at the front of the queue needs.
enum Step {
    Run,
    Wait(Vec<ChunkKey>),
    Refuse(Option<String>),
}

/// The inputs cached selection totals were computed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StatsKey {
    region: CellRegion,
    revision: u64,
    loads: u64,
    geometry: u64,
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

    // ----- Read access -------------------------------------------------

    /// The authoritative sheet.
    #[must_use]
    pub const fn sheet(&self) -> &VirtualSheet {
        &self.sheet
    }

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

    fn accepts_edits(&self) -> bool {
        matches!(self.close, CloseStage::Open)
            && !self.close_requested
            && !self.storage_disconnected
    }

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

    // ----- Entry points ------------------------------------------------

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
            StorageEvent::WorkerStopped => self.close = CloseStage::Stopped,
        }
        self.finish_batch();
    }

    /// Advances timers: debounced writeback, retries, reclamation and the
    /// close protocol. Returns how long until the next call is needed.
    pub fn poll(&mut self, now: Instant) -> Option<Duration> {
        self.observe_changes(now);
        self.advance_close(now);
        if self.sheet.has_deferred_loads() && !self.load_backoff.is_waiting(now) {
            self.sheet.retry_deferred_loads();
            self.plan_view();
        }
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

    // ----- The screen's view -------------------------------------------

    fn set_view(&mut self, region: Option<CellRegion>, selection: Selection) {
        if matches!(self.close, CloseStage::Open) {
            self.selection = selection;
            self.sheet.set_restore_point(selection.active());
        }
        if region.is_some() {
            self.view_region = region;
        }
        self.refresh_active_pin();
        self.plan_view();
        self.sync_view();
    }

    /// Keeps the active cell's chunk loaded, so the screen can start editing
    /// it even when it is scrolled out of view.
    fn refresh_active_pin(&mut self) {
        if !self.sheet.is_open() {
            return;
        }
        let key = self.sheet.chunk_key_of(self.selection.active());
        if key == self.active_key {
            return;
        }
        if let Some(key) = key {
            self.sheet.pin_chunk(key);
        }
        if let Some(old) = std::mem::replace(&mut self.active_key, key) {
            self.sheet.unpin_chunk(old);
        }
    }

    /// Requests chunks for the visible region and every pin.
    fn plan_view(&mut self) {
        let Some(region) = self.view_region else {
            return;
        };
        if self.storage_disconnected || !matches!(self.close, CloseStage::Open) {
            return;
        }
        if self.planned_region != Some(region) {
            self.view_epoch = self.view_epoch.saturating_add(1);
            self.planned_region = Some(region);
        }
        let (stats, plan) = self.sheet.plan_region(region, self.view_epoch);
        tracing::trace!(
            view_epoch = self.view_epoch,
            ?region,
            required_chunks = stats.required_chunks,
            resident_chunks = stats.resident_chunks,
            requested_chunks = stats.requested_chunks,
            "planned visible streaming region"
        );
        if let Some(plan) = plan {
            let request_id = plan.request_id;
            if self
                .storage
                .submit(StorageCommand::LoadChunks {
                    request_id,
                    view_epoch: plan.view_epoch,
                    keys: plan.keys,
                })
                .is_err()
            {
                self.sheet.fail_load(request_id);
                self.disconnected();
            }
        }
    }

    /// Sends chunks that entered the view and are known, and drops chunks
    /// that left it.
    fn sync_view(&mut self) {
        if !self.sheet.is_open() {
            return;
        }
        let mut wanted = self.view_region.map_or_else(Vec::new, |region| {
            self.sheet
                .view_keys(region, VIEW_MARGIN_CHUNKS, MAX_VIEW_CHUNKS)
        });
        if let Some(key) = self.active_key
            && !wanted.contains(&key)
        {
            wanted.push(key);
        }
        let wanted_set = wanted.iter().copied().collect::<HashSet<_>>();
        let dropped = self
            .sent
            .iter()
            .filter(|key| !wanted_set.contains(key))
            .copied()
            .collect::<Vec<_>>();
        for key in &dropped {
            self.sent.remove(key);
        }
        let mut chunks = Vec::new();
        for key in wanted {
            if self.sent.contains(&key) {
                continue;
            }
            if let Some(chunk) = self.sheet.view_chunk(key) {
                self.sent.insert(key);
                chunks.push((key, chunk));
            }
        }
        if !chunks.is_empty() || !dropped.is_empty() {
            self.events.push(EngineEvent::View { chunks, dropped });
        }
    }

    /// Sends the row and column maps after they changed.
    fn geometry_changed(&mut self) {
        self.geometry_version = self.geometry_version.saturating_add(1);
        self.events.push(EngineEvent::Geometry(Box::new(
            self.sheet.geometry(self.geometry_version),
        )));
        self.refresh_active_pin();
        self.plan_view();
        self.sync_view();
    }

    fn resize(&mut self, axis: DimensionAxis, id: u64, size: f32) {
        if !self.accepts_edits() || !self.sheet.is_open() {
            return;
        }
        match self.sheet.set_size(axis, id, size) {
            Ok(_) => {
                let size = match axis {
                    DimensionAxis::Row => self.sheet.dimensions().row_height(id),
                    DimensionAxis::Column => self.sheet.dimensions().column_width(id),
                };
                self.events.push(EngineEvent::Resized { axis, id, size });
            }
            Err(error) => self.status = format!("Resize failed: {error}"),
        }
    }

    /// Applies cell changes and tells the screen about those in chunks it
    /// holds. Returns the inverse batch.
    fn apply_cells(&mut self, changes: &[CellChange]) -> Result<Vec<CellChange>, SheetError> {
        let inverse = self.sheet.apply_changes(changes)?;
        let shape = self.sheet.chunk_shape();
        let visible = changes
            .iter()
            .filter_map(|change| {
                let id = self.sheet.cell_id(change.position)?;
                self.sent
                    .contains(&shape.address(id).0)
                    .then(|| (id, change.cell.clone()))
            })
            .collect::<Vec<_>>();
        if !visible.is_empty() {
            self.events.push(EngineEvent::Cells(visible));
        }
        Ok(inverse)
    }

    // ----- Selection totals --------------------------------------------

    /// Keeps the totals of the screen's selection current. Chunks they
    /// still need are pinned and requested, at most `max_range_chunks` at a
    /// time.
    fn refresh_selection_stats(&mut self) {
        if !self.sheet.is_open() || self.selection.is_single() {
            self.set_stats_pins(Vec::new());
            self.stats_key = None;
            self.stats = None;
            return;
        }
        let key = StatsKey {
            region: self.selection.range(),
            revision: self.sheet.revision(),
            loads: self.loads_completed,
            geometry: self.geometry_version,
        };
        let fresh = self.stats_key.is_some_and(|cached| {
            cached.region == key.region
                && cached.revision == key.revision
                && cached.geometry == key.geometry
                // Loads do not change complete totals.
                && (cached.loads == key.loads
                    || self
                        .stats
                        .is_some_and(|stats| stats.coverage == Coverage::Complete))
        });
        if fresh {
            return;
        }
        let aggregate = self.sheet.aggregate(key.region);
        let coverage = if aggregate.is_complete() {
            Coverage::Complete
        } else if self
            .sheet
            .first_unreadable(aggregate.missing.iter().copied())
            .is_some()
        {
            Coverage::Partial
        } else {
            Coverage::Loading
        };
        let pins = if coverage == Coverage::Loading {
            aggregate
                .needed()
                .take(self.config.max_range_chunks)
                .collect()
        } else {
            Vec::new()
        };
        let request = !pins.is_empty();
        self.set_stats_pins(pins);
        if request {
            self.plan_view();
        }
        self.stats_key = Some(key);
        self.stats = Some(SelectionStats {
            totals: aggregate.totals,
            coverage,
        });
    }

    /// Pins `pins` before releasing the previous pins, so a chunk in both
    /// sets is never evictable in between.
    fn set_stats_pins(&mut self, pins: Vec<ChunkKey>) {
        for key in &pins {
            self.sheet.pin_chunk(*key);
        }
        for key in std::mem::replace(&mut self.stats_pins, pins) {
            self.sheet.unpin_chunk(key);
        }
    }

    // ----- Storage protocol --------------------------------------------

    fn workbook_opened(&mut self, result: Result<OpenedWorkbook, StorageError>) {
        let opened = match result {
            Ok(opened) => opened,
            Err(error) => {
                tracing::error!(%error, "failed to open workbook");
                self.status = format!("Workbook open failed: {error}");
                self.stop_worker();
                return;
            }
        };
        let is_new = opened.metadata.is_none();
        if let Err(error) = self
            .sheet
            .install_opened(opened.metadata, opened.allocated_chunks)
        {
            tracing::error!(%error, "rejected invalid workbook metadata");
            self.status = format!("Workbook open failed: {error}");
            self.stop_worker();
            return;
        }
        self.sheet.install_chunk_summaries(opened.chunk_summaries);
        self.sheet.install_chunk_totals(opened.chunk_totals);
        self.seen_revision = self.sheet.revision();
        if is_new && !self.config.seed_new_workbook.is_empty() {
            let seed = self
                .config
                .seed_new_workbook
                .iter()
                .map(|(position, input)| input_change(*position, input))
                .collect::<Vec<_>>();
            if let Err(error) = self.sheet.apply_changes(&seed) {
                tracing::warn!(%error, "could not seed the new workbook");
            }
        }
        let active = self.sheet.restore_point();
        self.selection = Selection::single(active);
        self.status = "Ready".to_owned();
        self.events.push(EngineEvent::Opened { active });
        self.events.push(EngineEvent::Geometry(Box::new(
            self.sheet.geometry(self.geometry_version),
        )));
        // Opening cleared every pin.
        self.active_key = None;
        self.refresh_active_pin();
        self.plan_view();
        self.sync_view();
        self.process_queue();
    }

    fn chunks_loaded(
        &mut self,
        request_id: RequestId,
        view_epoch: u64,
        result: Result<LoadedBatch, StorageError>,
        now: Instant,
    ) {
        match result {
            Ok(batch) => {
                if let Some(first) = batch.unreadable.first() {
                    tracing::error!(
                        error = %first.error,
                        unreadable = batch.unreadable.len(),
                        "quarantined unreadable chunks"
                    );
                    self.status = format!(
                        "Some cells could not be read and are read-only: {}",
                        first.error
                    );
                    self.sheet
                        .mark_unreadable(batch.unreadable.iter().map(|chunk| chunk.key));
                }
                self.sheet
                    .complete_load(request_id, view_epoch, batch.chunks);
                self.loads_completed = self.loads_completed.wrapping_add(1);
                self.load_backoff.reset();
                self.sync_view();
                self.process_queue();
            }
            Err(error) => {
                self.sheet.fail_load(request_id);
                let delay = self.load_backoff.fail(now);
                tracing::error!(%error, request_id, "chunk load failed");
                self.status = format!(
                    "Could not read workbook data ({error}); retrying in {:.1}s",
                    delay.as_secs_f32()
                );
            }
        }
    }

    fn chunks_written(
        &mut self,
        request_id: RequestId,
        result: Result<(), StorageError>,
        now: Instant,
    ) {
        match result {
            Ok(()) => {
                self.sheet.acknowledge_write(request_id);
                self.write_backoff.reset();
            }
            Err(error) => {
                self.sheet.fail_write(request_id);
                let delay = self.write_backoff.fail(now);
                self.urgent_since = Some(now);
                tracing::error!(%error, request_id, "chunk writeback failed");
                if matches!(self.close, CloseStage::Saving(_) | CloseStage::Flushing(_)) {
                    self.sheet.cancel_closing();
                    self.close = CloseStage::Open;
                    self.close_requested = false;
                    self.status = format!(
                        "Close canceled: could not save ({error}); retrying in {:.1}s",
                        delay.as_secs_f32()
                    );
                } else {
                    self.status = format!(
                        "Could not save ({error}); retrying in {:.1}s",
                        delay.as_secs_f32()
                    );
                }
            }
        }
    }

    fn flushed(&mut self, flush_id: FlushId, result: Result<(), StorageError>) {
        if self.close != CloseStage::Flushing(flush_id) {
            return;
        }
        match result {
            Ok(()) => {
                self.sheet.finish_closing();
                self.stop_worker();
            }
            Err(error) => {
                tracing::error!(%error, "workbook flush failed");
                self.sheet.restore_after_flush_failure();
                self.close = CloseStage::Open;
                self.close_requested = false;
                self.status = format!("Close canceled: {error}");
            }
        }
    }

    fn observe_changes(&mut self, now: Instant) {
        let revision = self.sheet.revision();
        if revision != self.seen_revision {
            self.seen_revision = revision;
            self.last_change = Some(now);
            let _ = self.dirty_since.get_or_insert(now);
        }
    }

    fn save(&mut self) {
        if self.sheet.has_pending_writeback() || !self.queue.is_empty() {
            self.save_requested = true;
            self.status = "Saving...".to_owned();
        } else {
            self.status = "All changes saved".to_owned();
        }
    }

    fn advance_close(&mut self, now: Instant) {
        if !self.close_requested || self.close != CloseStage::Open {
            return;
        }
        if self.storage_disconnected {
            self.close = CloseStage::Stopped;
            return;
        }
        if !self.queue.is_empty() {
            self.status = "Waiting for cells to load before closing...".to_owned();
            return;
        }
        let flush_id = match self.sheet.request_flush() {
            Ok(id) => id,
            Err(SheetError::WorkbookNotOpen) => {
                self.stop_worker();
                return;
            }
            Err(error) => {
                tracing::error!(%error, "could not start closing");
                self.close_requested = false;
                self.status = format!("Could not close: {error}");
                return;
            }
        };
        if let Err(error) = self.sheet.begin_closing() {
            tracing::error!(%error, "could not enter closing state");
            self.close_requested = false;
            self.status = format!("Could not close: {error}");
            return;
        }
        self.close = CloseStage::Saving(flush_id);
        self.urgent_since = Some(now);
        self.status = "Saving workbook before close...".to_owned();
    }

    fn write_due_at(&self) -> Option<Instant> {
        if self.storage_disconnected || !self.sheet.has_submittable_writeback() {
            return None;
        }
        let debounced = match (self.last_change, self.dirty_since) {
            (Some(last), Some(first)) => {
                Some((last + self.config.write_debounce).min(first + self.config.write_max_delay))
            }
            _ => None,
        };
        let due = match (debounced, self.urgent_since) {
            (Some(left), Some(right)) => left.min(right),
            (Some(due), None) | (None, Some(due)) => due,
            (None, None) => return None,
        };
        Some(
            self.write_backoff
                .retry_at()
                .map_or(due, |retry_at| due.max(retry_at)),
        )
    }

    fn submit_writeback(&mut self) {
        while let Some(plan) = self.sheet.take_writeback_plan() {
            let request_id = plan.request_id;
            if self
                .storage
                .submit(StorageCommand::WriteChunks {
                    request_id,
                    chunks: plan.chunks,
                    metadata: plan.metadata,
                })
                .is_err()
            {
                self.sheet.fail_write(request_id);
                self.disconnected();
                return;
            }
        }
        if !self.sheet.has_unsubmitted_writeback() {
            self.last_change = None;
            self.dirty_since = None;
            self.urgent_since = None;
        }
    }

    fn submit_close_flush_if_ready(&mut self) {
        let CloseStage::Saving(flush_id) = self.close else {
            return;
        };
        if self.sheet.has_pending_writeback() {
            return;
        }
        if self
            .storage
            .submit(StorageCommand::Flush { flush_id })
            .is_err()
        {
            self.disconnected();
            return;
        }
        self.close = CloseStage::Flushing(flush_id);
    }

    fn next_wakeup(&self, now: Instant) -> Option<Duration> {
        let writes = self.write_due_at();
        let loads = self
            .sheet
            .has_deferred_loads()
            .then(|| self.load_backoff.retry_at())
            .flatten();
        let reclaim = self.reclaim_busy.then(|| now + RECLAIM_INTERVAL);
        // A requested close is advanced by polling.
        let close =
            (self.close_requested && self.close == CloseStage::Open && self.queue.is_empty())
                .then_some(now);
        [writes, loads, reclaim, close]
            .into_iter()
            .flatten()
            .min()
            .map(|at| at.saturating_duration_since(now))
    }

    fn stop_worker(&mut self) {
        if matches!(self.close, CloseStage::Stopping | CloseStage::Stopped) {
            return;
        }
        if self.storage.submit(StorageCommand::Shutdown).is_ok() {
            self.close = CloseStage::Stopping;
        } else {
            self.disconnected();
        }
    }

    fn disconnected(&mut self) {
        if !self.storage_disconnected {
            tracing::error!("storage worker disconnected");
        }
        self.storage_disconnected = true;
        self.close = CloseStage::Stopped;
        self.status =
            "Storage worker disconnected; changes since the last save cannot be written".to_owned();
    }

    // ----- The command queue -------------------------------------------

    fn enqueue(&mut self, seq: CommandSeq, op: Op) {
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
    fn process_queue(&mut self) {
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

    fn finish_queued(&mut self, queued: Queued) {
        for key in queued.pins {
            self.sheet.unpin_chunk(key);
        }
        self.sync_view();
        self.events.push(EngineEvent::Done(queued.seq));
    }

    fn step(&self, op: &Op) -> Step {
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

    fn readiness(&self, keys: Vec<ChunkKey>) -> Step {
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

    fn run(&mut self, op: Op) {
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

    fn clear_range(&mut self, region: CellRegion) {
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

    // ----- Undo --------------------------------------------------------

    fn apply_history(&mut self, direction: Direction) {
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
    fn record(&mut self, transaction: Transaction) {
        let evicted = self.history.record(transaction);
        self.release(evicted);
    }

    fn clear_history(&mut self) {
        let dropped = self.history.clear();
        self.release(dropped);
    }

    fn release(&mut self, transactions: Vec<Transaction>) {
        for transaction in transactions {
            if let Change::Structure(edit) = transaction.change
                && !edit.detached.is_empty()
            {
                self.sheet.release_detached(edit.axis, &edit.detached);
            }
        }
    }

    fn apply_recorded(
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

    // ----- Rows and columns --------------------------------------------

    fn restructure(&mut self, axis: DimensionAxis, kind: Restructure, at: u64, count: u64) {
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

    fn record_structure(&mut self, label: &'static str, edit: StructureEdit) {
        self.geometry_changed();
        self.record(Transaction {
            label,
            change: Change::Structure(edit),
            selection: self.selection,
        });
    }

    /// Clears stored cells of deleted rows or columns that undo can no
    /// longer restore, a few chunks per call.
    fn reclaim(&mut self) {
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

fn input_change(position: CellPosition, input: &str) -> CellChange {
    if input.is_empty() {
        CellChange::clear(position)
    } else {
        CellChange::set(position, Cell::new(CellValue::parse_editor_input(input)))
    }
}
