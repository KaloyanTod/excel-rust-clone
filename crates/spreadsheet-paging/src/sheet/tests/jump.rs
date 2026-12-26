//! Ctrl+Arrow against Excel's rules, the data's edge, and a naive model.

use std::collections::BTreeSet;

use spreadsheet_core::Arrow::{self, Down, Left, Right, Up};

use super::*;

/// A sheet and what was written to disk, so evicted chunks can load again.
struct Book {
    sheet: VirtualSheet,
    disk: HashMap<ChunkKey, Arc<DecodedChunk>>,
    loads: usize,
}

impl Book {
    fn new(sheet: VirtualSheet) -> Self {
        Self {
            sheet,
            disk: HashMap::new(),
            loads: 0,
        }
    }

    /// A sheet whose cache keeps nothing that is saved.
    fn uncached(cells: impl IntoIterator<Item = (u64, u64)>) -> Self {
        let mut book = Self::new(VirtualSheet::new(config(0)));
        for (row, column) in cells {
            number(&mut book.sheet, row, column, 1.0);
        }
        book.save();
        assert_eq!(book.sheet.cache_stats().resident_chunks, 0);
        book
    }

    fn save(&mut self) {
        while let Some(plan) = self.sheet.take_writeback_plan() {
            for chunk in plan.chunks {
                if chunk.data.is_empty() {
                    self.disk.remove(&chunk.key);
                } else {
                    self.disk.insert(chunk.key, chunk.data);
                }
            }
            self.sheet.acknowledge_write(plan.request_id);
        }
    }

    fn load(&mut self, key: ChunkKey) {
        self.loads += 1;
        self.sheet.pin_chunk(key);
        let far = one_cell_region(at(1 << 40, 1 << 40));
        let (_, plan) = self.sheet.plan_region(far, 1);
        let plan = plan.expect("only chunks that are not resident are asked for");
        let chunks = plan.keys.iter().map(|key| LoadedChunk {
            key: *key,
            data: self.disk.get(key).cloned(),
        });
        self.sheet
            .complete_load(plan.request_id, 1, chunks.collect::<Vec<_>>());
    }

    fn jump(&mut self, from: CellPosition, arrow: Arrow) -> CellPosition {
        let mut jump = Jump::new(from, arrow);
        loop {
            match self.sheet.jump_step(&mut jump).expect("readable") {
                JumpStep::At(position) => return position,
                JumpStep::Load(key) => {
                    self.load(key);
                    let next = self.sheet.jump_step(&mut jump).expect("readable");
                    self.sheet.unpin_chunk(key);
                    match next {
                        JumpStep::At(position) => return position,
                        JumpStep::Load(next) => assert_ne!(next, key, "no progress"),
                    }
                }
            }
        }
    }

    /// Every stop on the way from `from` until the jump stays in place.
    fn stops(&mut self, from: CellPosition, arrow: Arrow) -> Vec<(u64, u64)> {
        let mut stops = Vec::new();
        let mut position = from;
        loop {
            let next = self.jump(position, arrow);
            if next == position {
                return stops;
            }
            stops.push((next.row, next.column));
            position = next;
        }
    }
}

/// Column CN, the last one with data in these tests.
const CN: u64 = 91;

#[test]
fn right_stops_at_block_edges_then_at_the_last_column_with_data() {
    let row = [0, 1, 2, 5, 6, 9].map(|column| (0, column));
    let mut book = Book::uncached(row.into_iter().chain([(30, CN)]));
    assert_eq!(
        book.stops(at(0, 0), Right),
        [(0, 2), (0, 5), (0, 6), (0, 9), (0, CN)],
        "CN has data only in row 31"
    );
    assert_eq!(
        book.stops(at(0, CN), Left),
        [(0, 9), (0, 6), (0, 5), (0, 2), (0, 0)]
    );
    assert_eq!(book.stops(at(7, 3), Right), [(7, CN)], "an empty row");
    assert_eq!(book.stops(at(7, 3), Left), [(7, 0)]);
}

#[test]
fn down_stops_at_block_edges_then_at_the_last_row_with_data() {
    let column = [0, 1, 2, 5000, 5001].map(|row| (row, 4));
    let mut book = Book::uncached(column.into_iter().chain([(9_000, 0)]));
    assert_eq!(
        book.stops(at(0, 4), Down),
        [(2, 4), (5000, 4), (5001, 4), (9_000, 4)]
    );
    assert_eq!(
        book.stops(at(9_000, 4), Up),
        [(5001, 4), (5000, 4), (2, 4), (0, 4)]
    );
}

#[test]
fn past_the_data_the_jump_stays_or_comes_back() {
    let mut book = Book::uncached([(3, 2), (0, CN)]);
    let far = at(3, 800);
    assert_eq!(book.jump(far, Right), far, "never backwards");
    assert_eq!(book.jump(far, Down), far);
    assert_eq!(book.jump(far, Left), at(3, 2));
    assert_eq!(book.jump(far, Up), at(0, 800));

    let mut empty = Book::uncached([]);
    for arrow in [Up, Down, Left, Right] {
        assert_eq!(empty.jump(at(0, 0), arrow), at(0, 0));
    }
    assert_eq!(empty.jump(at(9, 9), Left), at(9, 0));
}

#[test]
fn only_cells_that_are_still_there_set_the_edge() {
    let mut book = Book::new(VirtualSheet::new(config(1024 * 1024)));
    for (row, column) in [(0, 0), (4, 3), (2, 50), (60, 1)] {
        number(&mut book.sheet, row, column, 1.0);
    }
    // Sizes are not data.
    let _ = book.sheet.set_column_width(700, 30.0).expect("resize");
    let _ = book.sheet.set_row_height(700, 30.0).expect("resize");
    assert_eq!(book.jump(at(9, 9), Right), at(9, 50));

    // A cleared cell, saved or not.
    let _ = book.sheet.clear_cell(at(2, 50)).expect("clear");
    assert_eq!(book.jump(at(9, 1), Right), at(9, 3));
    book.save();
    assert_eq!(book.jump(at(9, 1), Right), at(9, 3));

    // A deleted row, whose cells stay stored while undo can restore them.
    let _ = book
        .sheet
        .delete(DimensionAxis::Row, 60, 1)
        .expect("delete");
    assert_eq!(book.jump(at(0, 9), Down), at(4, 9));
    // And the only row that used column D.
    let _ = book.sheet.delete(DimensionAxis::Row, 4, 1).expect("delete");
    assert_eq!(book.jump(at(9, 0), Right), at(9, 0));
}

#[test]
fn long_full_columns_and_wide_gaps_are_crossed_without_loading() {
    let full = (0..5 * 4096).map(|row| (row, 0));
    let mut book = Book::uncached(full.chain([(900_000_000_000, 0), (0, 1)]));
    assert_eq!(book.jump(at(0, 0), Down), at(5 * 4096 - 1, 0));
    assert_eq!(book.jump(at(5 * 4096 - 1, 0), Up), at(0, 0));
    assert_eq!(book.jump(at(5 * 4096 - 1, 0), Down), at(900_000_000_000, 0));
    assert_eq!(book.jump(at(77, 2), Down), at(900_000_000_000, 2));
    assert_eq!(book.loads, 0);
}

#[test]
fn a_partly_filled_chunk_is_loaded_once() {
    let mut book = Book::uncached([(0, 0), (1, 0), (2, 0), (9, 0)]);
    assert_eq!(book.jump(at(0, 0), Down), at(2, 0));
    assert_eq!(book.loads, 1);
}

#[test]
fn an_unreadable_chunk_ends_the_search() {
    let mut book = Book::uncached([(0, 0), (2, 0), (9_000, 0)]);
    let key = address(at(0, 0)).0;
    book.sheet.mark_unreadable([key]);
    let mut jump = Jump::new(at(0, 0), Down);
    assert_eq!(
        book.sheet.jump_step(&mut jump),
        Err(SheetError::ChunkUnreadable(key)),
        "unknown cells are not taken for empty ones"
    );
}

/// Excel's rule on a set of cells, one index at a time.
fn naive(cells: &BTreeSet<(u64, u64)>, from: CellPosition, arrow: Arrow) -> CellPosition {
    let vertical = matches!(arrow, Up | Down);
    let on_line = |index: u64| {
        if vertical {
            at(index, from.column)
        } else {
            at(from.row, index)
        }
    };
    let filled = |index: u64| {
        let position = on_line(index);
        cells.contains(&(position.row, position.column))
    };
    let last = cells
        .iter()
        .map(|(row, column)| if vertical { *row } else { *column })
        .max()
        .unwrap_or(0);
    let start = if vertical { from.row } else { from.column };
    let ahead: Vec<u64> = if matches!(arrow, Down | Right) {
        (start + 1..=last).collect()
    } else {
        (0..start).rev().collect()
    };
    let edge = ahead.last().copied().unwrap_or(start);
    let in_block = filled(start) && ahead.first().is_some_and(|next| filled(*next));
    on_line(if in_block {
        let block = ahead.iter().take_while(|index| filled(**index));
        *block.last().expect("the next cell is filled")
    } else {
        *ahead.iter().find(|index| filled(**index)).unwrap_or(&edge)
    })
}

#[test]
fn random_sheets_match_the_naive_rule() {
    // Chunks of 8 rows and 4 columns, so small sheets cross many of them.
    for (seed, budget) in (0..60_u64).flat_map(|seed| [(seed, 0), (seed, 1 << 20)]) {
        let mut state = seed * 0x9E37_79B9 + 0x1234_5678_9ABC_DEF1;
        let mut random = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) % bound
        };
        let mut metadata = VirtualSheet::new(config(0)).metadata_snapshot();
        metadata.chunk_shape = ChunkShape::new(8, 4).expect("shape");
        let mut sheet = VirtualSheet::opening(config(budget));
        sheet.install_opened(Some(metadata), []).expect("opens");
        let mut book = Book::new(sheet);
        let mut cells = BTreeSet::new();
        for step in 0..60 {
            let (row, column) = (random(40), random(24));
            let count = 1 + random(4);
            let axis = [DimensionAxis::Row, DimensionAxis::Column][random(2) as usize];
            let index_of = |cell: &(u64, u64)| match axis {
                DimensionAxis::Row => cell.0,
                DimensionAxis::Column => cell.1,
            };
            let moved = |cell: (u64, u64), index: u64| match axis {
                DimensionAxis::Row => (index, cell.1),
                DimensionAxis::Column => (cell.0, index),
            };
            match random(12) {
                // Fill or clear a run, so that blocks and full chunks appear.
                0..=6 => {
                    let clear = random(3) == 0;
                    let wide = random(2) == 0;
                    let length = 1 + random(14);
                    let run = (0..length).map(|step| {
                        if wide {
                            (row, column + step)
                        } else {
                            (row + step, column)
                        }
                    });
                    for (row, column) in run {
                        let key = book.sheet.chunk_key_of(at(row, column)).expect("valid");
                        if book.sheet.keys_requiring_load([key]).is_empty() {
                            book.sheet.pin_chunk(key);
                        } else {
                            book.load(key);
                        }
                        if clear {
                            let _ = book.sheet.clear_cell(at(row, column)).expect("clear");
                            cells.remove(&(row, column));
                        } else {
                            number(&mut book.sheet, row, column, 1.0);
                            cells.insert((row, column));
                        }
                        book.sheet.unpin_chunk(key);
                    }
                }
                7 => {
                    let at = if axis == DimensionAxis::Row {
                        row
                    } else {
                        column
                    };
                    let _ = book.sheet.insert(axis, at, count).expect("insert");
                    cells = cells
                        .into_iter()
                        .map(|cell| {
                            let index = index_of(&cell);
                            moved(cell, if index >= at { index + count } else { index })
                        })
                        .collect();
                }
                8 => {
                    let at = if axis == DimensionAxis::Row {
                        row
                    } else {
                        column
                    };
                    let _ = book.sheet.delete(axis, at, count).expect("delete");
                    cells = cells
                        .into_iter()
                        .filter(|cell| !(at..at + count).contains(&index_of(cell)))
                        .map(|cell| {
                            let index = index_of(&cell);
                            moved(cell, if index >= at { index - count } else { index })
                        })
                        .collect();
                }
                _ => book.save(),
            }
            for arrow in [Up, Down, Left, Right] {
                // Start on a cell half of the time.
                let from = match cells.iter().nth(random(80) as usize) {
                    Some((row, column)) => at(*row, *column),
                    None => at(random(50), random(30)),
                };
                assert_eq!(
                    book.jump(from, arrow),
                    naive(&cells, from, arrow),
                    "seed {seed}, budget {budget}, step {step}: {arrow:?} from {from:?}"
                );
            }
        }
    }
}
