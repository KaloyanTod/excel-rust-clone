//! Storage completions, debounced writeback with retry backoff, and closing.

use super::*;

/// Delay between reclaimer batches while work remains.
const RECLAIM_INTERVAL: Duration = Duration::from_millis(16);

impl Engine {
    /// Installs what storage found, or reports why the workbook cannot open and
    /// stops the worker. A new workbook gets the configured example cells.
    /// Commands that arrived before the workbook was open run at the end.
    pub(super) fn workbook_opened(&mut self, result: Result<OpenedWorkbook, StorageError>) {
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

    /// Stores loaded chunks, sends the visible ones to the screen and lets waiting
    /// commands go on. A chunk that cannot be decoded is set aside alone; if the
    /// whole batch failed, it is read again after a delay.
    pub(super) fn chunks_loaded(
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
                if self.sheet.has_unrequested_loads() {
                    self.plan_view();
                }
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

    /// Marks written changes as saved. After a failure they stay unsaved and are
    /// written again after a delay, and a close in progress is canceled.
    pub(super) fn chunks_written(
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
                    self.status = format!(
                        "Close canceled: could not save ({error}); retrying in {:.1}s",
                        delay.as_secs_f32()
                    );
                    self.resume_after_failed_close();
                } else {
                    self.status = format!(
                        "Could not save ({error}); retrying in {:.1}s",
                        delay.as_secs_f32()
                    );
                }
            }
        }
    }

    /// The answer to the flush that ends a close. Only now is everything safely on
    /// disk, so only now may the worker stop.
    pub(super) fn flushed(&mut self, flush_id: FlushId, result: Result<(), StorageError>) {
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
                self.status = format!("Close canceled: {error}");
                self.resume_after_failed_close();
            }
        }
    }

    /// Accepts edits again. Nothing is planned or sent to the screen while
    /// closing, so chunks it scrolled to or that loaded meanwhile are due now.
    fn resume_after_failed_close(&mut self) {
        self.close = CloseStage::Open;
        self.close_requested = false;
        self.plan_view();
        self.sync_view();
    }

    /// Notes when the document last changed; [`Self::write_due_at`] counts from it.
    pub(super) fn observe_changes(&mut self, now: Instant) {
        let revision = self.sheet.revision();
        if revision != self.seen_revision {
            self.seen_revision = revision;
            self.last_change = Some(now);
            let _ = self.dirty_since.get_or_insert(now);
        }
    }

    /// Writes pending changes at the next poll instead of after the quiet time.
    pub(super) fn save(&mut self) {
        if self.sheet.has_pending_writeback() || !self.queue.is_empty() {
            self.save_requested = true;
            self.status = "Saving...".to_owned();
        } else {
            self.status = "All changes saved".to_owned();
        }
    }

    /// Starts closing once no command is waiting: freezes edits and has every
    /// change written. [`Self::submit_close_flush_if_ready`] goes on from there.
    pub(super) fn advance_close(&mut self, now: Instant) {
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

    /// When to write next, or `None` if there is nothing to write. Changes wait for
    /// a short pause in editing, but no longer than the maximum delay; saving,
    /// closing and a full cache skip the wait. After a failure the retry delay
    /// comes first.
    pub(super) fn write_due_at(&self) -> Option<Instant> {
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

    /// Hands every unsaved change to storage, batch by batch.
    pub(super) fn submit_writeback(&mut self) {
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

    /// Asks for the final flush once all writes of a close are acknowledged.
    pub(super) fn submit_close_flush_if_ready(&mut self) {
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

    /// Time until something is due: a write, a retry, more reclaiming or a close.
    /// `None` lets the engine thread sleep until a message arrives.
    pub(super) fn next_wakeup(&self, now: Instant) -> Option<Duration> {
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

    /// Tells the storage worker to finish its queue and stop.
    pub(super) fn stop_worker(&mut self) {
        if matches!(self.close, CloseStage::Stopping | CloseStage::Stopped) {
            return;
        }
        if self.storage.submit(StorageCommand::Shutdown).is_ok() {
            self.close = CloseStage::Stopping;
        } else {
            self.disconnected();
        }
    }

    /// The storage worker is gone, so nothing can be saved any more. Edits are
    /// refused from here on and the status says why.
    pub(super) fn disconnected(&mut self) {
        if !self.storage_disconnected {
            tracing::error!("storage worker disconnected");
        }
        self.storage_disconnected = true;
        self.close = CloseStage::Stopped;
        self.status =
            "Storage worker disconnected; changes since the last save cannot be written".to_owned();
    }
}

/// A change that sets a cell to typed text.
fn input_change(position: CellPosition, input: &str) -> CellChange {
    CellChange {
        position,
        cell: Cell::from_input(input),
    }
}
