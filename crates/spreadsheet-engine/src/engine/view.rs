//! The screen's view: which chunks it holds, geometry, resizes and cell updates.

use super::*;

/// Chunks around the visible region the screen keeps when they are resident,
/// so scrolling into them needs no round trip.
const VIEW_MARGIN_CHUNKS: u64 = 1;

/// Most chunks the screen holds at once.
const MAX_VIEW_CHUNKS: usize = 512;

impl Engine {
    /// The screen scrolled or selected something: loads and sends the chunks that
    /// came into view and drops the ones that left it.
    pub(super) fn set_view(&mut self, region: Option<CellRegion>, selection: Selection) {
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
    pub(super) fn refresh_active_pin(&mut self) {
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
    pub(super) fn plan_view(&mut self) {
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
    pub(super) fn sync_view(&mut self) {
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
    pub(super) fn geometry_changed(&mut self) {
        self.geometry_version = self.geometry_version.saturating_add(1);
        self.events.push(EngineEvent::Geometry(Box::new(
            self.sheet.geometry(self.geometry_version),
        )));
        self.refresh_active_pin();
        self.plan_view();
        self.sync_view();
    }

    /// Sets a row height or column width and confirms the size to the screen.
    pub(super) fn resize(&mut self, axis: DimensionAxis, id: u64, size: f32) {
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
    pub(super) fn apply_cells(
        &mut self,
        changes: &[CellChange],
    ) -> Result<Vec<CellChange>, SheetError> {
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
}
