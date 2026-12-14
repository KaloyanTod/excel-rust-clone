//! [`WorkbookSession`] and its configuration: workbook behavior that does not
//! depend on a GUI toolkit.

use std::time::{Duration, Instant};

use spreadsheet_core::{
    CacheConfig, Cell, CellAvailability, CellChange, CellPosition, CellRegion, CellValue, ChunkKey,
    DimensionAxis, FlushId, ReclaimStep, RequestId, Selection, SheetError, StructureEdit,
    VirtualSheet,
};
use spreadsheet_storage::{
    LoadedBatch, OpenedWorkbook, StorageCommand, StorageError, StorageEvent, StoragePort,
};

use crate::{
    backoff::Backoff,
    history::{Change, Direction, History, Transaction},
    stats::{Coverage, SelectionStats},
};

/// Chunks the reclaimer may clean per [`WorkbookSession::poll`].
const RECLAIM_STEPS_PER_POLL: usize = 8;

/// Delay between reclaimer batches while work remains.
const RECLAIM_INTERVAL: Duration = Duration::from_millis(16);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restructure {
    Insert,
    Delete,
}

/// Timing, history, and safety limits for a session.
#[derive(Debug, Clone)]
pub struct SessionConfig {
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

impl Default for SessionConfig {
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

/// Which widget owns an in-progress edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditTarget {
    /// The in-cell editor drawn over the grid.
    Cell,
    /// The formula bar.
    Formula,
}

/// The cell being edited and the widget editing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditSession {
    pub position: CellPosition,
    pub target: EditTarget,
}

/// Observable progress of the close protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseState {
    /// Normal operation (a requested close may be waiting for a pending edit).
    Open,
    /// Edits are frozen and every dirty generation is being written.
    Saving,
    /// All writes are acknowledged; waiting for the durability barrier.
    Flushing,
    /// The storage worker was asked to stop.
    Stopping,
    /// The storage worker is gone; nothing more can be saved.
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseStage {
    Open,
    Saving(FlushId),
    Flushing(FlushId),
    Stopping,
    Stopped,
}

/// An interaction waiting for chunks to load. Its chunks stay pinned.
#[derive(Debug, Clone)]
enum Pending {
    BeginEdit {
        position: CellPosition,
        target: EditTarget,
        replacement: Option<String>,
    },
    Commit {
        position: CellPosition,
        text: String,
        move_down: bool,
    },
    ClearRange {
        region: CellRegion,
        keys: Vec<ChunkKey>,
    },
    History {
        direction: Direction,
        keys: Vec<ChunkKey>,
    },
}

enum Readiness {
    Ready,
    Waiting,
    Unreadable,
}

/// UI-agnostic workbook controller.
///
/// It owns the paged [`VirtualSheet`], selection, editing state, undo history
/// and the storage protocol (debounced writeback, retry backoff, close). A
/// GUI calls its methods in response to input, drains storage events into
/// [`Self::handle_storage_event`], and calls [`Self::poll`] every frame.
pub struct WorkbookSession {
    sheet: VirtualSheet,
    storage: Box<dyn StoragePort>,
    config: SessionConfig,
    selection: Selection,
    editing: Option<EditSession>,
    edit_buffer: String,
    pending: Option<Pending>,
    history: History,
    view_epoch: u64,
    planned_region: Option<CellRegion>,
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
    reveal: Option<CellPosition>,
    geometry_changed: bool,
    reclaim_busy: bool,
    status: String,
    selection_stats: Option<SelectionStats>,
    stats_key: Option<StatsKey>,
    /// Chunks pinned so loading selection totals can finish.
    stats_pins: Vec<ChunkKey>,
    loads_completed: u64,
}

/// The selection, sheet revision and load count cached selection totals
/// were computed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StatsKey {
    region: CellRegion,
    revision: u64,
    loads: u64,
}

impl WorkbookSession {
    /// Creates a session whose workbook is opening. The caller has already
    /// asked `storage` to open the workbook.
    #[must_use]
    pub fn new(storage: Box<dyn StoragePort>, config: SessionConfig) -> Self {
        let sheet = VirtualSheet::opening(config.cache);
        let seen_revision = sheet.revision();
        Self {
            sheet,
            storage,
            selection: Selection::default(),
            editing: None,
            edit_buffer: String::new(),
            pending: None,
            history: History::new(config.undo_depth),
            view_epoch: 0,
            planned_region: None,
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
            reveal: None,
            geometry_changed: false,
            reclaim_busy: false,
            status: "Opening workbook...".to_owned(),
            selection_stats: None,
            stats_key: None,
            stats_pins: Vec::new(),
            loads_completed: 0,
            config,
        }
    }

    // ----- Read access -------------------------------------------------

    /// The cache-only sheet, for rendering through `SheetView`.
    #[must_use]
    pub const fn sheet(&self) -> &VirtualSheet {
        &self.sheet
    }

    #[must_use]
    pub const fn selection(&self) -> Selection {
        self.selection
    }

    #[must_use]
    pub const fn active_cell(&self) -> CellPosition {
        self.selection.active()
    }

    #[must_use]
    pub const fn editing(&self) -> Option<EditSession> {
        self.editing
    }

    /// The text shown in the formula bar and in-cell editor.
    #[must_use]
    pub fn edit_buffer(&self) -> &str {
        &self.edit_buffer
    }

    /// Mutable editor text for a text widget.
    pub fn edit_buffer_mut(&mut self) -> &mut String {
        &mut self.edit_buffer
    }

    #[must_use]
    pub fn status(&self) -> &str {
        &self.status
    }

    /// Returns whether an interaction is waiting for chunks to load.
    #[must_use]
    pub const fn is_waiting_for_data(&self) -> bool {
        self.pending.is_some()
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.history.can(Direction::Undo)
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.history.can(Direction::Redo)
    }

    /// Returns whether new edits are accepted.
    #[must_use]
    pub const fn accepts_edits(&self) -> bool {
        matches!(self.close, CloseStage::Open)
            && !self.close_requested
            && !self.storage_disconnected
    }

    #[must_use]
    pub const fn close_state(&self) -> CloseState {
        match self.close {
            CloseStage::Open => CloseState::Open,
            CloseStage::Saving(_) => CloseState::Saving,
            CloseStage::Flushing(_) => CloseState::Flushing,
            CloseStage::Stopping => CloseState::Stopping,
            CloseStage::Stopped => CloseState::Stopped,
        }
    }

    /// Returns whether the user asked to close and nothing remains to save.
    #[must_use]
    pub const fn ready_to_exit(&self) -> bool {
        self.close_requested && matches!(self.close, CloseStage::Stopped)
    }

    /// Count, sum and average of the selection, for the status bar; `None`
    /// for a single cell.
    ///
    /// The result is cached until the selection, the data or the set of
    /// loaded chunks changes. Clean chunks the selection covers fully count
    /// from their stored totals; the chunks it still needs are pinned and
    /// requested, and the result reports [`Coverage::Loading`] until they
    /// arrive.
    pub fn selection_stats(&mut self) -> Option<SelectionStats> {
        if !self.sheet.is_open() || self.selection.is_single() {
            self.set_stats_pins(Vec::new());
            self.stats_key = None;
            self.selection_stats = None;
            return None;
        }
        let key = StatsKey {
            region: self.selection.range(),
            revision: self.sheet.revision(),
            loads: self.loads_completed,
        };
        let fresh = self.stats_key.is_some_and(|cached| {
            cached.region == key.region
                && cached.revision == key.revision
                // Loads do not change complete totals.
                && (cached.loads == key.loads
                    || self
                        .selection_stats
                        .is_some_and(|stats| stats.coverage == Coverage::Complete))
        });
        if fresh {
            return self.selection_stats;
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
        if request && let Some(visible) = self.planned_region {
            self.plan_visible_region(visible);
        }
        self.stats_key = Some(key);
        self.selection_stats = Some(SelectionStats {
            totals: aggregate.totals,
            coverage,
        });
        self.selection_stats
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

    /// Takes the cell the view should scroll to, if one was requested.
    pub fn take_reveal(&mut self) -> Option<CellPosition> {
        self.reveal.take()
    }

    /// Returns and clears whether row heights or column widths changed.
    pub fn take_geometry_changed(&mut self) -> bool {
        std::mem::take(&mut self.geometry_changed)
    }

    // ----- Storage protocol --------------------------------------------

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
    }

    /// Requests chunks for the visible region (plus interaction pins).
    pub fn plan_visible_region(&mut self, region: CellRegion) {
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

    /// Advances timers: debounced writeback, retries, and the close
    /// protocol. Returns how long until the next call is needed, if any.
    pub fn poll(&mut self, now: Instant) -> Option<Duration> {
        self.observe_changes(now);
        self.advance_close(now);
        if self.sheet.has_deferred_loads() && !self.load_backoff.is_waiting(now) {
            self.sheet.retry_deferred_loads();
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
        if self.save_requested && !self.sheet.has_pending_writeback() {
            self.save_requested = false;
            self.status = "All changes saved".to_owned();
        }
        self.next_wakeup(now)
    }

    /// Writes all pending changes without waiting for the debounce.
    pub fn save(&mut self) {
        if self.sheet.has_pending_writeback() {
            self.save_requested = true;
            self.status = "Saving...".to_owned();
        } else {
            self.status = "All changes saved".to_owned();
        }
    }

    /// Starts the close protocol; [`Self::ready_to_exit`] reports completion.
    pub fn request_close(&mut self) {
        self.close_requested = true;
        if let Some(Pending::BeginEdit { .. }) = &self.pending {
            self.cancel_pending();
        }
    }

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
        self.selection = Selection::single(self.sheet.restore_point());
        self.reveal = Some(self.selection.active());
        self.geometry_changed = true;
        self.status = "Ready".to_owned();
        if let Some(pending) = self.pending.clone() {
            // Opening replaced the pin table; pin the waiting interaction again.
            self.pin(&pending);
        }
        self.resume_pending();
        self.sync_buffer();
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
                self.resume_pending();
                self.sync_buffer();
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

    fn advance_close(&mut self, now: Instant) {
        if !self.close_requested || self.close != CloseStage::Open {
            return;
        }
        if self.storage_disconnected {
            self.close = CloseStage::Stopped;
            return;
        }
        let _ = self.commit_edit(false);
        if self.pending.is_some() {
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
        [writes, loads, reclaim]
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

    // ----- Selection ---------------------------------------------------

    /// Selects one cell (for example, from a click).
    pub fn select(&mut self, position: CellPosition) {
        self.change_selection(Selection::single(position), None);
    }

    /// Extends the selection to `position` (shift-click or drag).
    pub fn extend_selection_to(&mut self, position: CellPosition) {
        let selection = self.selection.extended_to(position);
        if selection != self.selection {
            self.change_selection(selection, None);
        }
    }

    /// Moves (or with `extend`, grows) the selection and reveals the result.
    pub fn move_selection(&mut self, rows: i64, columns: i64, extend: bool) {
        let (selection, reveal) = if extend {
            let selection = self.selection.extended_by(rows, columns);
            (selection, selection.focus())
        } else {
            let selection = self.selection.moved_by(rows, columns);
            (selection, selection.active())
        };
        self.change_selection(selection, Some(reveal));
    }

    fn change_selection(&mut self, selection: Selection, reveal: Option<CellPosition>) {
        if !matches!(self.close, CloseStage::Open) {
            return;
        }
        let _ = self.commit_edit(false);
        self.cancel_pending();
        self.selection = selection;
        self.sheet.set_restore_point(selection.active());
        if let Some(position) = reveal {
            self.reveal = Some(position);
        }
        self.sync_buffer();
    }

    // ----- Editing -----------------------------------------------------

    /// Starts editing the active cell, optionally replacing its content.
    pub fn begin_edit(&mut self, target: EditTarget, replacement: Option<String>) {
        if !self.accepts_edits() {
            return;
        }
        let position = self.selection.active();
        if let Some(editing) = &mut self.editing {
            if editing.position == position {
                editing.target = target;
                if let Some(replacement) = replacement {
                    self.edit_buffer = replacement;
                }
                return;
            }
            let _ = self.commit_edit(false);
        }
        match self.sheet.availability(position) {
            CellAvailability::Ready(cell) => {
                let current = cell.map_or_else(String::new, |cell| cell.value.input_text());
                if let Err(error) = self.sheet.pin_cell(position) {
                    self.status = format!("Cannot edit this cell: {error}");
                    return;
                }
                self.edit_buffer = replacement.unwrap_or(current);
                self.editing = Some(EditSession { position, target });
            }
            CellAvailability::Loading(_) | CellAvailability::WorkbookOpening => {
                self.set_pending(Pending::BeginEdit {
                    position,
                    target,
                    replacement,
                });
            }
            CellAvailability::Unreadable(_) => self.report_unreadable(),
        }
    }

    /// Commits the editor buffer. Returns whether an edit was in progress.
    pub fn commit_edit(&mut self, move_down: bool) -> bool {
        let Some(editing) = self.editing.take() else {
            return false;
        };
        let text = std::mem::take(&mut self.edit_buffer);
        self.commit_text(editing.position, text, move_down);
        self.sheet.unpin_cell(editing.position);
        self.sync_buffer();
        true
    }

    /// Abandons the editor buffer and any waiting interaction.
    pub fn cancel_edit(&mut self) {
        if let Some(editing) = self.editing.take() {
            self.sheet.unpin_cell(editing.position);
        }
        self.cancel_pending();
        self.sync_buffer();
    }

    fn commit_text(&mut self, position: CellPosition, text: String, move_down: bool) {
        let change = input_change(position, &text);
        match self.apply_recorded(vec![change], "edit") {
            Ok(()) => {
                if move_down && self.selection.active() == position {
                    self.selection = self.selection.moved_by(1, 0);
                    self.sheet.set_restore_point(self.selection.active());
                    self.reveal = Some(self.selection.active());
                }
            }
            Err(SheetError::ChunkNotReady(_) | SheetError::WorkbookNotOpen) => {
                self.set_pending(Pending::Commit {
                    position,
                    text,
                    move_down,
                });
            }
            Err(SheetError::ChunkUnreadable(_)) => self.report_unreadable(),
            Err(error) => {
                tracing::error!(%error, ?position, "cell edit failed");
                self.status = format!("Edit failed: {error}");
            }
        }
    }

    /// Clears every populated cell in the selection as one undoable step.
    pub fn clear_selection(&mut self) {
        if !self.accepts_edits() || !self.sheet.is_open() {
            return;
        }
        self.cancel_edit();
        let region = self.selection.range();
        let keys = self.sheet.allocated_chunks_in(region);
        if keys.len() > self.config.max_range_chunks {
            self.status = format!(
                "The selection spans {} stored chunks; clear at most {} at a time",
                keys.len(),
                self.config.max_range_chunks
            );
            return;
        }
        match self.readiness(&keys) {
            Readiness::Ready => self.clear_range_now(region),
            Readiness::Waiting => self.set_pending(Pending::ClearRange { region, keys }),
            Readiness::Unreadable => self.report_unreadable(),
        }
    }

    fn clear_range_now(&mut self, region: CellRegion) {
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
        self.sync_buffer();
    }

    // ----- Undo --------------------------------------------------------

    /// Reverts the most recent operation.
    pub fn undo(&mut self) {
        self.step_history(Direction::Undo);
    }

    /// Re-applies the most recently undone operation.
    pub fn redo(&mut self) {
        self.step_history(Direction::Redo);
    }

    fn step_history(&mut self, direction: Direction) {
        if !self.accepts_edits() || !self.sheet.is_open() {
            return;
        }
        self.cancel_edit();
        let Some(transaction) = self.history.peek(direction) else {
            return;
        };
        let changes = match &transaction.change {
            Change::Cells { forward, inverse } => match direction {
                Direction::Undo => inverse,
                Direction::Redo => forward,
            },
            // A map swap needs no cell data, so it never waits for loads.
            Change::Structure(_) => {
                self.apply_history(direction);
                return;
            }
        };
        let mut keys = changes
            .iter()
            .filter_map(|change| self.sheet.chunk_key_of(change.position))
            .collect::<Vec<_>>();
        keys.sort_unstable();
        keys.dedup();
        match self.readiness(&keys) {
            Readiness::Ready => self.apply_history(direction),
            Readiness::Waiting => self.set_pending(Pending::History { direction, keys }),
            Readiness::Unreadable => self.report_unreadable(),
        }
    }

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
                self.sheet.apply_changes(&changes).map(|_| ())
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
                self.geometry_changed = true;
                Ok(())
            }
        };
        match applied {
            Ok(()) => {
                if let Some(transaction) = self.history.complete(direction) {
                    self.selection = transaction.selection;
                    self.sheet.set_restore_point(self.selection.active());
                    self.reveal = Some(self.selection.active());
                }
                self.status = match direction {
                    Direction::Undo => format!("Undid {label}"),
                    Direction::Redo => format!("Redid {label}"),
                };
                self.sync_buffer();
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
        let inverse = self.sheet.apply_changes(&changes)?;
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

    /// Inserts as many rows as the selection is tall, above it.
    pub fn insert_rows(&mut self) {
        self.restructure(DimensionAxis::Row, Restructure::Insert);
    }

    /// Deletes the rows the selection spans.
    pub fn delete_rows(&mut self) {
        self.restructure(DimensionAxis::Row, Restructure::Delete);
    }

    /// Inserts as many columns as the selection is wide, to its left.
    pub fn insert_columns(&mut self) {
        self.restructure(DimensionAxis::Column, Restructure::Insert);
    }

    /// Deletes the columns the selection spans.
    pub fn delete_columns(&mut self) {
        self.restructure(DimensionAxis::Column, Restructure::Delete);
    }

    fn restructure(&mut self, axis: DimensionAxis, kind: Restructure) {
        if !self.accepts_edits() || !self.sheet.is_open() {
            return;
        }
        let _ = self.commit_edit(false);
        self.cancel_pending();
        let range = self.selection.range();
        let (at, count) = match axis {
            DimensionAxis::Row => (range.start_row, range.end_row - range.start_row),
            DimensionAxis::Column => (range.start_column, range.end_column - range.start_column),
        };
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
                self.sync_buffer();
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
        self.geometry_changed = true;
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
        if self.pending.is_some() || !self.sheet.has_reclaim_work() {
            return;
        }
        for _ in 0..RECLAIM_STEPS_PER_POLL {
            match self.sheet.reclaim_step() {
                ReclaimStep::Idle => return,
                ReclaimStep::Progress => {}
                ReclaimStep::Waiting(_) => {
                    // The chunk is pinned; planning again submits its load,
                    // and the load's completion wakes the next poll.
                    if let Some(region) = self.planned_region {
                        self.plan_visible_region(region);
                    }
                    return;
                }
            }
        }
        self.reclaim_busy = self.sheet.has_reclaim_work();
    }

    // ----- Dimensions --------------------------------------------------

    /// Sets a row height; returns whether the model changed.
    pub fn set_row_height(&mut self, row: u64, height: f32) -> bool {
        let result = self.sheet.set_row_height(row, height);
        self.dimension_result(result)
    }

    /// Sets a column width; returns whether the model changed.
    pub fn set_column_width(&mut self, column: u64, width: f32) -> bool {
        let result = self.sheet.set_column_width(column, width);
        self.dimension_result(result)
    }

    fn dimension_result(&mut self, result: Result<bool, SheetError>) -> bool {
        match result {
            Ok(changed) => {
                self.geometry_changed |= changed;
                changed
            }
            Err(error) => {
                self.status = format!("Could not resize: {error}");
                false
            }
        }
    }

    // ----- Pending interactions ----------------------------------------

    fn set_pending(&mut self, pending: Pending) {
        self.cancel_pending();
        self.pin(&pending);
        self.pending = Some(pending);
        self.status = "Loading cells...".to_owned();
    }

    fn cancel_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.unpin(&pending);
        }
    }

    fn pin(&mut self, pending: &Pending) {
        match pending {
            Pending::BeginEdit { position, .. } | Pending::Commit { position, .. } => {
                if self.sheet.is_open() {
                    let _ = self.sheet.pin_cell(*position);
                }
            }
            Pending::ClearRange { keys, .. } | Pending::History { keys, .. } => {
                for key in keys {
                    self.sheet.pin_chunk(*key);
                }
            }
        }
    }

    fn unpin(&mut self, pending: &Pending) {
        match pending {
            Pending::BeginEdit { position, .. } | Pending::Commit { position, .. } => {
                self.sheet.unpin_cell(*position);
            }
            Pending::ClearRange { keys, .. } | Pending::History { keys, .. } => {
                for key in keys {
                    self.sheet.unpin_chunk(*key);
                }
            }
        }
    }

    fn readiness(&self, keys: &[ChunkKey]) -> Readiness {
        if !self.sheet.is_open() {
            return Readiness::Waiting;
        }
        if self.sheet.first_unreadable(keys.iter().copied()).is_some() {
            return Readiness::Unreadable;
        }
        if self
            .sheet
            .keys_requiring_load(keys.iter().copied())
            .is_empty()
        {
            Readiness::Ready
        } else {
            Readiness::Waiting
        }
    }

    fn resume_pending(&mut self) {
        let Some(pending) = self.pending.clone() else {
            return;
        };
        let keys = match &pending {
            Pending::BeginEdit { position, .. } | Pending::Commit { position, .. } => {
                self.sheet.chunk_key_of(*position).into_iter().collect()
            }
            Pending::ClearRange { keys, .. } | Pending::History { keys, .. } => keys.clone(),
        };
        match self.readiness(&keys) {
            Readiness::Waiting => {}
            Readiness::Unreadable => {
                self.cancel_pending();
                self.report_unreadable();
            }
            Readiness::Ready => {
                self.cancel_pending();
                self.status = "Ready".to_owned();
                match pending {
                    Pending::BeginEdit {
                        position,
                        target,
                        replacement,
                    } => {
                        if self.selection.active() == position {
                            self.begin_edit(target, replacement);
                        }
                    }
                    Pending::Commit {
                        position,
                        text,
                        move_down,
                    } => self.commit_text(position, text, move_down),
                    Pending::ClearRange { region, .. } => self.clear_range_now(region),
                    Pending::History { direction, .. } => self.apply_history(direction),
                }
            }
        }
    }

    fn report_unreadable(&mut self) {
        self.status =
            "These cells could not be read from disk and are read-only until the workbook is reopened"
                .to_owned();
    }

    fn sync_buffer(&mut self) {
        if self.editing.is_none() {
            self.edit_buffer = match self.sheet.availability(self.selection.active()) {
                CellAvailability::Ready(Some(cell)) => cell.value.input_text(),
                _ => String::new(),
            };
        }
    }
}

fn input_change(position: CellPosition, input: &str) -> CellChange {
    if input.is_empty() {
        CellChange::clear(position)
    } else {
        CellChange::set(position, Cell::new(CellValue::parse_editor_input(input)))
    }
}
