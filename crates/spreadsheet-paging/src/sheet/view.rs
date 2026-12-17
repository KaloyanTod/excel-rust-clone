//! What the engine sends the screen: IDs, geometry and view chunks.

use super::*;

impl VirtualSheet {
    /// The permanent ID of the cell shown at `position`.
    #[must_use]
    pub fn cell_id(&self, position: CellPosition) -> Option<CellId> {
        Some(CellId::new(
            self.rows.id_of(position.row)?,
            self.columns.id_of(position.column)?,
        ))
    }

    /// Where the cell with permanent `id` is shown, or `None` once its row
    /// or column was deleted.
    #[must_use]
    pub fn position_of(&self, id: CellId) -> Option<CellPosition> {
        Some(CellPosition::new(
            self.rows.visible_of(id.row)?,
            self.columns.visible_of(id.column)?,
        ))
    }

    /// Row and column maps and sizes for the screen.
    #[must_use]
    pub fn geometry(&self, version: u64) -> spreadsheet_core::Geometry {
        spreadsheet_core::Geometry {
            version,
            shape: self.chunk_shape,
            rows: self.rows.clone(),
            columns: self.columns.clone(),
            dimensions: self.dimensions.clone(),
        }
    }

    /// Chunks covering `region`, widened by `margin` chunks on every side,
    /// without duplicates and capped at `limit` keys.
    #[must_use]
    pub fn view_keys(&self, region: CellRegion, margin: u64, limit: usize) -> Vec<ChunkKey> {
        let maximum = self.chunk_shape.maximum_key();
        let mut seen = HashSet::new();
        let mut keys = Vec::new();
        for bounds in self.region_chunk_bounds(region) {
            let widened = ChunkBounds {
                start_row: bounds.start_row.saturating_sub(margin),
                end_row: bounds.end_row.saturating_add(margin).min(maximum.row_block),
                start_column: bounds.start_column.saturating_sub(margin),
                end_column: bounds
                    .end_column
                    .saturating_add(margin)
                    .min(maximum.column_block),
            };
            for key in collect_keys(widened, limit.saturating_sub(keys.len())) {
                if seen.insert(key) {
                    keys.push(key);
                }
            }
            if keys.len() >= limit {
                break;
            }
        }
        keys
    }

    /// What the screen may show for `key`: its resident cells, confirmed
    /// emptiness, or unreadability. `None` while it is unknown (not loaded).
    #[must_use]
    pub fn view_chunk(&self, key: ChunkKey) -> Option<spreadsheet_core::ViewChunk> {
        if self.open_state != OpenState::Open {
            return None;
        }
        if let Some(entry) = self.cache.peek(&key) {
            Some(spreadsheet_core::ViewChunk::Data(Arc::clone(&entry.data)))
        } else if self.unreadable.contains(&key) {
            Some(spreadsheet_core::ViewChunk::Unreadable)
        } else if self.directory.contains(&key) {
            None
        } else {
            Some(spreadsheet_core::ViewChunk::Empty)
        }
    }
}
