//! Where Ctrl+Arrow goes: the end of a block of filled cells, the next filled
//! cell, or the last row or column with data.

use spreadsheet_core::Arrow;

use super::*;

/// A search for the cell Ctrl+Arrow goes to. It keeps its place, so the chunks
/// it asks for can be loaded and evicted one by one. The sheet must not change
/// between its steps.
#[derive(Debug, Clone)]
pub struct Jump {
    from: CellPosition,
    arrow: Arrow,
    stage: Stage,
    /// The next index to look at.
    next: u64,
    /// The last index known to hold data, at least the starting one.
    edge: u64,
    /// Chunks already counted in `edge`.
    measured: HashSet<ChunkKey>,
}

/// The questions a search answers, in this order. Only `Start` is always asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Is the starting cell filled? If not, which one is next?
    Start,
    /// Where does the block that begins at the starting cell end?
    Block,
    /// Which filled cell comes after the gap?
    Gap,
    /// Nothing is left on this line: where does the sheet's data end?
    Edge,
}

/// Result of one [`VirtualSheet::jump_step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JumpStep {
    /// The cell to go to.
    At(CellPosition),
    /// This chunk must load before the search can go on.
    Load(ChunkKey),
}

/// Result of one walk along the row or column.
enum Search {
    Found(u64),
    /// Nothing up to the end of the axis.
    Nothing,
    /// The answer depends on this chunk's cells, from this index on.
    Load(ChunkKey, u64),
}

/// A chunk's stored totals do not tell which cells are filled.
struct NotLoaded;

impl Jump {
    /// Starts at `from`, which may lie past the data.
    #[must_use]
    pub fn new(from: CellPosition, arrow: Arrow) -> Self {
        let start = match arrow.axis() {
            DimensionAxis::Row => from.row,
            DimensionAxis::Column => from.column,
        };
        Self {
            from,
            arrow,
            stage: Stage::Start,
            next: start,
            edge: start,
            measured: HashSet::new(),
        }
    }

    /// The index the search began at, on the axis it moves along.
    fn start(&self) -> u64 {
        match self.arrow.axis() {
            DimensionAxis::Row => self.from.row,
            DimensionAxis::Column => self.from.column,
        }
    }

    /// The cell at `index` on the row or column being searched.
    fn at(&self, index: u64) -> JumpStep {
        JumpStep::At(match self.arrow.axis() {
            DimensionAxis::Row => CellPosition::new(index, self.from.column),
            DimensionAxis::Column => CellPosition::new(self.from.row, index),
        })
    }
}

impl VirtualSheet {
    /// Continues a search until it ends or needs a chunk.
    ///
    /// Stored totals answer for chunks whose columns are full or empty, so
    /// crossing a long column loads only its partly filled chunks.
    ///
    /// # Errors
    ///
    /// Returns [`SheetError::ChunkUnreadable`] when the answer depends on cells
    /// that could not be read.
    pub fn jump_step(&self, jump: &mut Jump) -> Result<JumpStep, SheetError> {
        let start = jump.start();
        let forward = jump.arrow.is_forward();
        let limit = self.axis_map(jump.arrow.axis()).limit();
        let neighbor = if forward {
            start.checked_add(1).filter(|next| *next < limit)
        } else {
            start.checked_sub(1)
        };
        while jump.stage != Stage::Edge {
            let found = match self.search(jump, jump.stage != Stage::Block) {
                Search::Found(index) => Some(index),
                Search::Nothing => None,
                Search::Load(key, index) => {
                    jump.next = index;
                    return self.load_step(key);
                }
            };
            match (jump.stage, found) {
                (Stage::Start, Some(index)) if index == start => {
                    let Some(neighbor) = neighbor else {
                        return Ok(jump.at(start));
                    };
                    jump.stage = Stage::Block;
                    jump.next = neighbor;
                }
                (Stage::Block, Some(empty)) if Some(empty) == neighbor => jump.stage = Stage::Gap,
                (Stage::Block, Some(empty)) if forward => return Ok(jump.at(empty - 1)),
                (Stage::Block, Some(empty)) => return Ok(jump.at(empty + 1)),
                (Stage::Block, None) => return Ok(jump.at(if forward { limit - 1 } else { 0 })),
                (_, Some(filled)) => return Ok(jump.at(filled)),
                (_, None) => jump.stage = Stage::Edge,
            }
        }
        if !forward {
            return Ok(jump.at(0));
        }
        match self.measure_edge(jump) {
            Some(key) => self.load_step(key),
            None => Ok(jump.at(jump.edge)),
        }
    }

    /// Asks for a chunk, or gives up if it cannot be read.
    fn load_step(&self, key: ChunkKey) -> Result<JumpStep, SheetError> {
        if self.unreadable.contains(&key) {
            Err(SheetError::ChunkUnreadable(key))
        } else {
            Ok(JumpStep::Load(key))
        }
    }

    /// Finds the first filled (or empty) cell from `jump.next` on.
    fn search(&self, jump: &Jump, filled: bool) -> Search {
        let axis = jump.arrow.axis();
        let forward = jump.arrow.is_forward();
        let shape = self.chunk_shape;
        let (extent, cross_extent, cross) = match axis {
            DimensionAxis::Row => (
                shape.rows,
                shape.columns,
                self.columns.id_of(jump.from.column),
            ),
            DimensionAxis::Column => (shape.columns, shape.rows, self.rows.id_of(jump.from.row)),
        };
        let Some(cross) = cross else {
            return Search::Nothing;
        };
        let extent = u64::from(extent);
        let cross_block = cross / u64::from(cross_extent);
        let cross_local = (cross % u64::from(cross_extent)) as u32;
        let map = self.axis_map(axis);
        let mut segments = if forward {
            map.segments(jump.next, map.limit())
        } else {
            map.segments(0, jump.next.saturating_add(1))
        };
        if !forward {
            segments.reverse();
        }
        for segment in segments {
            let ids = IdRange::new(segment.first_id, segment.len);
            let visible = |id: u64| segment.visible_start + (id - ids.first);
            let (mut id, end) = if forward {
                (ids.first, ids.last())
            } else {
                (ids.last(), ids.first)
            };
            loop {
                let nearest = self
                    .directory
                    .nearest(axis, cross_block, id / extent, end / extent);
                if !filled && nearest != Some(id / extent) {
                    return Search::Found(visible(id));
                }
                let Some(block) = nearest else {
                    break;
                };
                let base = block * extent;
                let mut low = ids.first.max(base);
                let mut high = ids.last().min(base.saturating_add(extent - 1));
                if forward {
                    low = low.max(id);
                } else {
                    high = high.min(id);
                }
                let key = match axis {
                    DimensionAxis::Row => ChunkKey::new(block, cross_block),
                    DimensionAxis::Column => ChunkKey::new(cross_block, block),
                };
                let span = ((low - base) as u32, (high - base) as u32);
                match self.search_chunk(key, jump.arrow, cross_local, span, filled) {
                    Ok(Some(local)) => return Search::Found(visible(base + u64::from(local))),
                    Ok(None) => {}
                    Err(NotLoaded) => {
                        return Search::Load(key, visible(if forward { low } else { high }));
                    }
                }
                let last = if forward { high } else { low };
                if last == end {
                    break;
                }
                id = if forward { last + 1 } else { last - 1 };
            }
        }
        Search::Nothing
    }

    /// Finds the first filled (or empty) cell of one chunk's row or column
    /// `cross`, between the local indices `low` and `high`.
    fn search_chunk(
        &self,
        key: ChunkKey,
        arrow: Arrow,
        cross: u32,
        (low, high): (u32, u32),
        filled: bool,
    ) -> Result<Option<u32>, NotLoaded> {
        let local = |index: u32| match arrow.axis() {
            DimensionAxis::Row => LocalCellPosition::new(index, cross),
            DimensionAxis::Column => LocalCellPosition::new(cross, index),
        };
        if let Some(entry) = self.cache.peek(&key) {
            let matches = |index: &u32| entry.data.cell(local(*index)).is_some() == filled;
            return Ok(if arrow.is_forward() {
                (low..=high).find(matches)
            } else {
                (low..=high).rev().find(matches)
            });
        }
        // Only dirty chunks have outdated totals, and those are resident.
        let (Some(bounds), Some(totals)) =
            (self.directory.summary(&key), self.directory.totals(&key))
        else {
            return Err(NotLoaded);
        };
        let height = bounds.last_row - bounds.first_row + 1;
        let is_filled = |index: u32| {
            let LocalCellPosition { row, column } = local(index);
            if !(bounds.first_row..=bounds.last_row).contains(&row) {
                return Ok(false);
            }
            match totals.column(column) {
                None => Ok(false),
                Some(column) if column.cells == height => Ok(true),
                Some(_) => Err(NotLoaded),
            }
        };
        let clip = |index: u32| index.clamp(low, high);
        let candidates = match arrow {
            // Within a column the answer changes only at the chunk's bounds.
            Arrow::Down => vec![low, clip(bounds.first_row), clip(bounds.last_row + 1)],
            Arrow::Up => vec![
                high,
                clip(bounds.last_row),
                clip(bounds.first_row.saturating_sub(1)),
            ],
            Arrow::Right => (low..=high).collect(),
            Arrow::Left => (low..=high).rev().collect(),
        };
        for index in candidates {
            if is_filled(index)? == filled {
                return Ok(Some(index));
            }
        }
        Ok(None)
    }

    /// Raises `jump.edge` to the last row or column with data. Returns a chunk
    /// that must load first, if its bounds may end at a deleted row or column.
    fn measure_edge(&self, jump: &mut Jump) -> Option<ChunkKey> {
        let axis = jump.arrow.axis();
        let mut chunks = self
            .directory
            .iter()
            .filter(|(key, _)| !jump.measured.contains(key))
            .filter_map(|(key, summary)| Some((self.last_index_of(axis, key, summary)?, *key)))
            .filter(|(last, _)| *last > jump.edge)
            .collect::<Vec<_>>();
        chunks.sort_unstable();
        while let Some((last, key)) = chunks.pop() {
            if last <= jump.edge {
                break;
            }
            let exact = match self.exact_last(axis, key, last) {
                Ok(exact) => exact,
                // Its cells are unknown, so its bounds are the best guess.
                Err(NotLoaded) if self.unreadable.contains(&key) => Some(last),
                Err(NotLoaded) => return Some(key),
            };
            jump.edge = jump.edge.max(exact.unwrap_or(0));
            let _ = jump.measured.insert(key);
        }
        None
    }

    /// The last visible index on `axis` with a cell of chunk `key`, whose
    /// bounds reach to `last`.
    fn exact_last(
        &self,
        axis: DimensionAxis,
        key: ChunkKey,
        last: u64,
    ) -> Result<Option<u64>, NotLoaded> {
        if let Some(entry) = self.cache.peek(&key) {
            let visible = entry.data.iter().filter_map(|(local, _)| {
                let position = self.position_of(self.chunk_shape.global_id(key, local).ok()?)?;
                Some(match axis {
                    DimensionAxis::Row => position.row,
                    DimensionAxis::Column => position.column,
                })
            });
            return Ok(visible.max());
        }
        let (Some(bounds), Some(totals)) =
            (self.directory.summary(&key), self.directory.totals(&key))
        else {
            return Err(NotLoaded);
        };
        let rows = self.row_ids(&key, &bounds);
        let columns = self.column_ids(&key, &bounds);
        match axis {
            DimensionAxis::Row
                if self.columns.all_mapped(columns.0, columns.1)
                    && self.rows.visible_of(rows.1) == Some(last) =>
            {
                Ok(Some(last))
            }
            DimensionAxis::Column if self.rows.all_mapped(rows.0, rows.1) => {
                let base = columns.0 - u64::from(bounds.first_column);
                let used = totals.columns().iter();
                Ok(used
                    .filter_map(|(column, _)| self.columns.visible_of(base + u64::from(*column)))
                    .max())
            }
            _ => Err(NotLoaded),
        }
    }
}
