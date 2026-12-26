//! The screen's read-only copy of what it shows.
//!
//! [`ViewCache`] holds the chunks the engine sent for the visible region, the
//! engine's row and column maps, and an overlay of edits the screen has sent
//! but the engine has not finished yet. The overlay is keyed by [`CellId`], so
//! a typed value stays on its cell when rows or columns move before the
//! engine answers.

use std::{collections::HashMap, sync::Arc};

use crate::{
    AxisMap, Cell, CellId, CellPosition, ChunkKey, ChunkShape, CommandSeq, DEFAULT_COLUMN_WIDTH,
    DEFAULT_ROW_HEIGHT, DecodedChunk, DimensionAxis, Geometry, SHEET_COLUMNS, SHEET_ROWS,
    SheetDimensions, ViewChunk,
};

/// Cache-only data and dimensions needed by rendering and geometry.
///
/// Implementations must never perform storage, codec, or blocking work from
/// any method in this trait.
pub trait SheetView {
    /// Returns a ready populated cell. Missing and loading cells both render
    /// visually empty; editing code must ask the cache that owns the cell.
    fn cell(&self, position: CellPosition) -> Option<&Cell>;
    /// Returns the effective row height.
    fn row_height(&self, row: u64) -> f32;
    /// Returns the effective column width.
    fn column_width(&self, column: u64) -> f32;
}

/// What the screen knows about one visible cell.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ViewAvailability<'a> {
    /// The workbook has not opened yet.
    Opening,
    /// The cell's value (`None` when empty).
    Ready(Option<&'a Cell>),
    /// The engine has not sent the cell's chunk yet.
    Loading,
    /// The cell's chunk could not be read from disk.
    Unreadable,
}

/// Chunks, geometry and pending edits the screen paints from.
#[derive(Debug, Clone)]
pub struct ViewCache {
    open: bool,
    geometry: Geometry,
    chunks: HashMap<ChunkKey, ViewChunk>,
    overlay: HashMap<CellId, (CommandSeq, Option<Cell>)>,
}

impl Default for ViewCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ViewCache {
    /// An empty view of a workbook that is still opening.
    #[must_use]
    pub fn new() -> Self {
        Self {
            open: false,
            geometry: Geometry {
                version: 0,
                shape: ChunkShape::default(),
                rows: AxisMap::identity(SHEET_ROWS),
                columns: AxisMap::identity(SHEET_COLUMNS),
                dimensions: SheetDimensions::new(DEFAULT_ROW_HEIGHT, DEFAULT_COLUMN_WIDTH)
                    .expect("default sizes are valid"),
            },
            chunks: HashMap::new(),
            overlay: HashMap::new(),
        }
    }

    /// Whether the engine has opened the workbook.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Marks the workbook open; cells become readable as chunks arrive.
    pub fn mark_open(&mut self) {
        self.open = true;
    }

    /// The row and column maps and sizes the grid is drawn with.
    #[must_use]
    pub const fn geometry(&self) -> &Geometry {
        &self.geometry
    }

    /// Replaces the row and column maps and sizes.
    pub fn set_geometry(&mut self, geometry: Geometry) {
        self.geometry = geometry;
    }

    /// Sets one row or column size; returns whether it changed.
    pub fn resize(&mut self, axis: DimensionAxis, id: u64, size: f32) -> bool {
        let sizes = match axis {
            DimensionAxis::Row => self.geometry.dimensions.rows_mut(),
            DimensionAxis::Column => self.geometry.dimensions.columns_mut(),
        };
        sizes.set(axis, id, size).unwrap_or(false)
    }

    /// Stores chunks the engine sent and forgets the dropped ones.
    pub fn update_chunks(
        &mut self,
        chunks: impl IntoIterator<Item = (ChunkKey, ViewChunk)>,
        dropped: &[ChunkKey],
    ) {
        for key in dropped {
            self.chunks.remove(key);
        }
        self.chunks.extend(chunks);
    }

    /// Applies cell changes to the chunks the screen holds; changes to other
    /// chunks are ignored.
    pub fn apply_cells(&mut self, changes: &[(CellId, Option<Cell>)]) {
        for (id, value) in changes {
            let (key, local) = self.geometry.shape.address(*id);
            let Some(chunk) = self.chunks.get_mut(&key) else {
                continue;
            };
            match (chunk, value) {
                (ViewChunk::Data(data), Some(cell)) => {
                    let _ = Arc::make_mut(data).set_cell(local, cell.clone());
                }
                (ViewChunk::Data(data), None) => {
                    let _ = Arc::make_mut(data).clear_cell(local);
                }
                (chunk @ ViewChunk::Empty, Some(cell)) => {
                    let mut data = DecodedChunk::default();
                    let _ = data.set_cell(local, cell.clone());
                    *chunk = ViewChunk::Data(Arc::new(data));
                }
                (ViewChunk::Empty | ViewChunk::Unreadable, _) => {}
            }
        }
    }

    /// Shows an edit at once, until the engine finishes command `seq`.
    pub fn edit(&mut self, seq: CommandSeq, id: CellId, value: Option<Cell>) {
        self.overlay.insert(id, (seq, value));
    }

    /// Drops overlay entries of every command up to `seq`: the engine has
    /// applied them (and sent their cells first) or refused them.
    pub fn done(&mut self, seq: CommandSeq) {
        self.overlay.retain(|_, (pending, _)| *pending > seq);
    }

    /// Number of edits shown but not finished by the engine.
    #[must_use]
    pub fn pending_edits(&self) -> usize {
        self.overlay.len()
    }

    /// Number of chunks held.
    #[must_use]
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// The ID of the row or column shown at `index`.
    #[must_use]
    pub fn id_of(&self, axis: DimensionAxis, index: u64) -> Option<u64> {
        match axis {
            DimensionAxis::Row => self.geometry.rows.id_of(index),
            DimensionAxis::Column => self.geometry.columns.id_of(index),
        }
    }

    /// The cell shown at `position`.
    #[must_use]
    pub fn cell_id(&self, position: CellPosition) -> Option<CellId> {
        Some(CellId::new(
            self.geometry.rows.id_of(position.row)?,
            self.geometry.columns.id_of(position.column)?,
        ))
    }

    /// What the screen knows about the cell shown at `position`.
    #[must_use]
    pub fn availability(&self, position: CellPosition) -> ViewAvailability<'_> {
        if !self.open {
            return ViewAvailability::Opening;
        }
        let Some(id) = self.cell_id(position) else {
            return ViewAvailability::Ready(None);
        };
        if let Some((_, value)) = self.overlay.get(&id) {
            return ViewAvailability::Ready(value.as_ref());
        }
        let (key, local) = self.geometry.shape.address(id);
        match self.chunks.get(&key) {
            Some(ViewChunk::Data(data)) => ViewAvailability::Ready(data.cell(local)),
            Some(ViewChunk::Empty) => ViewAvailability::Ready(None),
            Some(ViewChunk::Unreadable) => ViewAvailability::Unreadable,
            None => ViewAvailability::Loading,
        }
    }
}

impl SheetView for ViewCache {
    fn cell(&self, position: CellPosition) -> Option<&Cell> {
        match self.availability(position) {
            ViewAvailability::Ready(cell) => cell,
            _ => None,
        }
    }

    fn row_height(&self, row: u64) -> f32 {
        self.geometry.rows.id_of(row).map_or_else(
            || self.geometry.dimensions.rows().default_size(),
            |id| self.geometry.dimensions.row_height(id),
        )
    }

    fn column_width(&self, column: u64) -> f32 {
        self.geometry.columns.id_of(column).map_or_else(
            || self.geometry.dimensions.columns().default_size(),
            |id| self.geometry.dimensions.column_width(id),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, VecDeque},
        sync::Arc,
    };

    use super::{ViewAvailability, ViewCache};
    use crate::{
        AxisMap, Cell, CellId, CellPosition, CellValue, ChunkKey, ChunkShape, CommandSeq,
        DecodedChunk, DimensionAxis, Geometry, SHEET_COLUMNS, SHEET_ROWS, SheetView, ViewChunk,
    };

    fn number(value: f64) -> Cell {
        Cell::new(CellValue::Number(value))
    }

    fn open_view() -> ViewCache {
        let mut view = ViewCache::new();
        view.mark_open();
        view
    }

    fn at(row: u64, column: u64) -> CellPosition {
        CellPosition::new(row, column)
    }

    #[test]
    fn cells_are_loading_until_their_chunk_arrives() {
        let mut view = ViewCache::new();
        assert_eq!(view.availability(at(0, 0)), ViewAvailability::Opening);
        view.mark_open();
        assert_eq!(view.availability(at(0, 0)), ViewAvailability::Loading);

        let mut data = DecodedChunk::default();
        let _ = data.set_cell(crate::LocalCellPosition::new(0, 0), number(1.0));
        view.update_chunks(
            [
                (ChunkKey::new(0, 0), ViewChunk::Data(Arc::new(data))),
                (ChunkKey::new(1, 0), ViewChunk::Empty),
                (ChunkKey::new(2, 0), ViewChunk::Unreadable),
            ],
            &[],
        );
        assert_eq!(view.cell(at(0, 0)), Some(&number(1.0)));
        assert_eq!(
            view.availability(at(4096, 0)),
            ViewAvailability::Ready(None)
        );
        assert_eq!(view.availability(at(8192, 0)), ViewAvailability::Unreadable);

        view.update_chunks([], &[ChunkKey::new(0, 0)]);
        assert_eq!(view.availability(at(0, 0)), ViewAvailability::Loading);
    }

    #[test]
    fn an_optimistic_edit_shows_until_the_engine_finishes_it() {
        let mut view = open_view();
        view.update_chunks([(ChunkKey::new(0, 0), ViewChunk::Empty)], &[]);
        let id = view.cell_id(at(3, 2)).expect("mapped");
        view.edit(1, id, Some(number(5.0)));
        assert_eq!(view.cell(at(3, 2)), Some(&number(5.0)));

        // The engine applies it: cells first, then the acknowledgement.
        view.apply_cells(&[(id, Some(number(5.0)))]);
        view.done(1);
        assert_eq!(view.pending_edits(), 0);
        assert_eq!(
            view.cell(at(3, 2)),
            Some(&number(5.0)),
            "now from the chunk"
        );
    }

    #[test]
    fn a_refused_edit_reverts_to_the_engine_value() {
        let mut view = open_view();
        view.update_chunks([(ChunkKey::new(0, 0), ViewChunk::Empty)], &[]);
        let id = view.cell_id(at(0, 0)).expect("mapped");
        view.edit(7, id, Some(number(1.0)));
        view.done(7);
        assert_eq!(view.cell(at(0, 0)), None);
    }

    #[test]
    fn a_later_edit_of_the_same_cell_survives_an_earlier_acknowledgement() {
        let mut view = open_view();
        view.update_chunks([(ChunkKey::new(0, 0), ViewChunk::Empty)], &[]);
        let id = view.cell_id(at(0, 0)).expect("mapped");
        view.edit(1, id, Some(number(1.0)));
        view.edit(2, id, Some(number(2.0)));
        view.apply_cells(&[(id, Some(number(1.0)))]);
        view.done(1);
        assert_eq!(view.cell(at(0, 0)), Some(&number(2.0)));
    }

    #[test]
    fn pending_edits_follow_their_cell_when_rows_are_inserted_above() {
        let mut view = open_view();
        view.update_chunks([(ChunkKey::new(0, 0), ViewChunk::Empty)], &[]);
        let id = view.cell_id(at(5, 0)).expect("mapped");
        view.edit(1, id, Some(number(9.0)));

        let mut rows = AxisMap::identity(SHEET_ROWS);
        let _ = rows.insert(2, 3).expect("insert");
        let geometry = Geometry {
            version: 1,
            rows,
            ..view.geometry().clone()
        };
        view.set_geometry(geometry);
        assert_eq!(view.cell(at(8, 0)), Some(&number(9.0)), "moved down by 3");
        assert_eq!(view.availability(at(5, 0)), ViewAvailability::Ready(None));
        assert_eq!(
            view.availability(at(2, 0)),
            ViewAvailability::Loading,
            "inserted rows have fresh IDs in chunks the screen does not hold"
        );
    }

    #[test]
    fn sizes_follow_their_row() {
        let mut view = open_view();
        let id = view.id_of(DimensionAxis::Row, 4).expect("mapped");
        assert!(view.resize(DimensionAxis::Row, id, 40.0));
        assert!(!view.resize(DimensionAxis::Row, id, 40.0));
        assert_eq!(view.row_height(4), 40.0);
        let mut rows = AxisMap::identity(SHEET_ROWS);
        let _ = rows.insert(0, 1).expect("insert");
        view.set_geometry(Geometry {
            version: 1,
            rows,
            ..view.geometry().clone()
        });
        assert_eq!(view.row_height(5), 40.0);
    }

    // ----- Model test --------------------------------------------------

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound
        }
    }

    /// The engine side of the model: authoritative cells and row map.
    struct EngineModel {
        shape: ChunkShape,
        rows: AxisMap,
        columns: AxisMap,
        version: u64,
        cells: HashMap<CellId, Cell>,
    }

    impl EngineModel {
        fn geometry(&self, template: &Geometry) -> Geometry {
            Geometry {
                version: self.version,
                shape: self.shape,
                rows: self.rows.clone(),
                columns: self.columns.clone(),
                dimensions: template.dimensions.clone(),
            }
        }

        /// Every chunk holding a cell of the window, as the engine has it.
        fn snapshot(&self, window: (u64, u64)) -> Vec<(ChunkKey, ViewChunk)> {
            let mut keys = Vec::new();
            for row in 0..window.0 {
                for column in 0..window.1 {
                    let id = CellId::new(
                        self.rows.id_of(row).expect("row"),
                        self.columns.id_of(column).expect("column"),
                    );
                    let key = self.shape.address(id).0;
                    if !keys.contains(&key) {
                        keys.push(key);
                    }
                }
            }
            keys.into_iter()
                .map(|key| {
                    let mut data = DecodedChunk::default();
                    for (id, cell) in &self.cells {
                        let (cell_key, local) = self.shape.address(*id);
                        if cell_key == key {
                            let _ = data.set_cell(local, cell.clone());
                        }
                    }
                    let chunk = if data.is_empty() {
                        ViewChunk::Empty
                    } else {
                        ViewChunk::Data(Arc::new(data))
                    };
                    (key, chunk)
                })
                .collect()
        }
    }

    enum Command {
        Edit(CommandSeq, CellId, Option<Cell>),
    }

    /// The screen edits optimistically while the engine processes commands
    /// and restructures rows at random times; messages are delivered in
    /// order but late. The view must always show the screen's own pending
    /// edits on their cells and otherwise what the engine last reported, and
    /// must match the engine exactly once everything is delivered.
    #[test]
    fn random_exchanges_match_a_model_of_both_sides() {
        let window = (10_u64, 6_u64);
        let mut rng = Rng(0x5851_f42d_4c95_7f2d);
        let shape = ChunkShape::new(4, 4).expect("shape");
        let mut engine = EngineModel {
            shape,
            rows: AxisMap::identity(SHEET_ROWS),
            columns: AxisMap::identity(SHEET_COLUMNS),
            version: 0,
            cells: HashMap::new(),
        };
        let mut view = open_view();
        let template = Geometry {
            shape,
            ..view.geometry().clone()
        };
        view.set_geometry(engine.geometry(&template));
        let initial = engine.snapshot(window);
        let mut held = initial
            .iter()
            .map(|(key, _)| *key)
            .collect::<std::collections::HashSet<_>>();
        view.update_chunks(initial, &[]);

        let mut commands = VecDeque::<Command>::new();
        let mut events = VecDeque::<crate::EngineEvent>::new();
        // What the screen should show: its own pending edits, and a mirror
        // of everything the engine delivered.
        let mut pending = HashMap::<CellId, (CommandSeq, Option<Cell>)>::new();
        let mut delivered = HashMap::<CellId, Cell>::new();
        let mut delivered_rows = engine.rows.clone();
        let mut seq = 0;

        for step in 0..4000 {
            match rng.below(10) {
                0..=2 => {
                    let position = at(rng.below(window.0), rng.below(window.1));
                    let id = view.cell_id(position).expect("mapped");
                    let value = (rng.below(4) != 0).then(|| number(rng.below(100) as f64));
                    seq += 1;
                    view.edit(seq, id, value.clone());
                    pending.insert(id, (seq, value.clone()));
                    commands.push_back(Command::Edit(seq, id, value));
                }
                3..=4 => {
                    if let Some(Command::Edit(seq, id, value)) = commands.pop_front() {
                        // Edits of deleted rows are refused.
                        if engine.rows.visible_of(id.row).is_some() {
                            match &value {
                                Some(cell) => {
                                    engine.cells.insert(id, cell.clone());
                                }
                                None => {
                                    engine.cells.remove(&id);
                                }
                            }
                            events.push_back(crate::EngineEvent::Cells(vec![(id, value)]));
                        }
                        events.push_back(crate::EngineEvent::Done(seq));
                    }
                }
                5 => {
                    let at_row = rng.below(window.0);
                    let count = 1 + rng.below(3);
                    if rng.below(2) == 0 {
                        let _ = engine.rows.insert(at_row, count).expect("insert");
                    } else {
                        let detached = engine.rows.delete(at_row, count).expect("delete");
                        // The model forgets deleted cells, as reclamation would.
                        engine
                            .cells
                            .retain(|id, _| !detached.iter().any(|range| range.contains(id.row)));
                    }
                    engine.version += 1;
                    events.push_back(crate::EngineEvent::Geometry(Box::new(
                        engine.geometry(&template),
                    )));
                    events.push_back(crate::EngineEvent::View {
                        chunks: engine.snapshot(window),
                        dropped: Vec::new(),
                    });
                }
                _ => {
                    if let Some(event) = events.pop_front() {
                        match event {
                            crate::EngineEvent::Cells(changes) => {
                                view.apply_cells(&changes);
                                for (id, value) in changes {
                                    // Changes to chunks the screen does not
                                    // hold are not shown.
                                    if !held.contains(&shape.address(id).0) {
                                        continue;
                                    }
                                    match value {
                                        Some(cell) => {
                                            delivered.insert(id, cell);
                                        }
                                        None => {
                                            delivered.remove(&id);
                                        }
                                    }
                                }
                            }
                            crate::EngineEvent::Done(done) => {
                                view.done(done);
                                pending.retain(|_, (pending_seq, _)| *pending_seq > done);
                            }
                            crate::EngineEvent::Geometry(geometry) => {
                                delivered_rows = geometry.rows.clone();
                                view.set_geometry(*geometry);
                            }
                            crate::EngineEvent::View { chunks, dropped } => {
                                for (key, chunk) in &chunks {
                                    held.insert(*key);
                                    delivered.retain(|id, _| shape.address(*id).0 != *key);
                                    if let ViewChunk::Data(data) = chunk {
                                        for (local, cell) in data.iter() {
                                            let id = shape
                                                .global_id(*key, local)
                                                .expect("inside the shape");
                                            delivered.insert(id, cell.clone());
                                        }
                                    }
                                }
                                view.update_chunks(chunks, &dropped);
                            }
                            _ => unreachable!("the model sends no other events"),
                        }
                    }
                }
            }

            for row in 0..window.0 {
                for column in 0..window.1 {
                    let position = at(row, column);
                    let id = CellId::new(delivered_rows.id_of(row).expect("row"), column);
                    let expected = match pending.get(&id) {
                        Some((_, value)) => ViewAvailability::Ready(value.as_ref()),
                        None if held.contains(&shape.address(id).0) => {
                            ViewAvailability::Ready(delivered.get(&id))
                        }
                        None => ViewAvailability::Loading,
                    };
                    assert_eq!(
                        view.availability(position),
                        expected,
                        "step {step}: cell {position:?}"
                    );
                }
            }
        }

        // Deliver everything: the view matches the engine.
        while let Some(Command::Edit(seq, id, value)) = commands.pop_front() {
            if engine.rows.visible_of(id.row).is_some() {
                match &value {
                    Some(cell) => {
                        engine.cells.insert(id, cell.clone());
                    }
                    None => {
                        engine.cells.remove(&id);
                    }
                }
                events.push_back(crate::EngineEvent::Cells(vec![(id, value)]));
            }
            events.push_back(crate::EngineEvent::Done(seq));
        }
        while let Some(event) = events.pop_front() {
            match event {
                crate::EngineEvent::Cells(changes) => view.apply_cells(&changes),
                crate::EngineEvent::Done(done) => view.done(done),
                crate::EngineEvent::Geometry(geometry) => view.set_geometry(*geometry),
                crate::EngineEvent::View { chunks, dropped } => {
                    view.update_chunks(chunks, &dropped);
                }
                _ => unreachable!(),
            }
        }
        assert_eq!(view.pending_edits(), 0);
        for row in 0..window.0 {
            for column in 0..window.1 {
                let id = CellId::new(engine.rows.id_of(row).expect("row"), column);
                assert_eq!(view.cell(at(row, column)), engine.cells.get(&id));
            }
        }
    }
}
