//! Rectangle aggregates against stored totals and a brute-force model.

use super::*;

#[test]
fn aggregates_over_unloaded_chunks_read_only_stored_totals() {
    let mut sheet = VirtualSheet::new(config(0));
    let mut expected = 0.0;
    for row in (0..5 * 4096).step_by(1000) {
        number(&mut sheet, row, 0, row as f64);
        expected += row as f64;
    }
    number(&mut sheet, 10, 1, 1_000_000.0);
    write_all(&mut sheet);
    assert_eq!(
        sheet.cache_stats().resident_chunks,
        0,
        "everything was evicted"
    );

    let region = CellRegion::new(0, 5 * 4096, 0, 1).expect("column A");
    let aggregate = sheet.aggregate(region);
    assert!(aggregate.missing.is_empty(), "{:?}", aggregate.missing);
    assert_eq!(aggregate.totals.sum, expected);
    assert_eq!(aggregate.totals.numbers, 21);
    assert_eq!(aggregate.totals.min, Some(0.0));
    assert_eq!(aggregate.totals.max, Some(20_000.0));
    assert_eq!(sheet.cache_stats().in_flight_reads, 0, "nothing was loaded");
}

#[test]
fn reopened_sheets_aggregate_from_installed_totals() {
    let mut data = DecodedChunk::default();
    for row in [2_u32, 7] {
        let _ = data.set_cell(
            LocalCellPosition::new(row, 0),
            Cell::new(CellValue::Number(f64::from(row))),
        );
    }
    let summary = data.summary().expect("cells");
    let key = ChunkKey::new(0, 0);
    let region = CellRegion::new(0, 4096, 0, 1).expect("first chunk of A");
    let reopen = |totals: spreadsheet_core::ChunkTotals| {
        let mut sheet = VirtualSheet::opening(config(1024 * 1024));
        sheet.install_opened(None, [key]).expect("opens");
        sheet.install_chunk_summaries([(key, summary)]);
        sheet.install_chunk_totals([(key, totals)]);
        sheet.aggregate(region)
    };

    let stored = reopen(spreadsheet_core::ChunkTotals::of(&data));
    assert!(stored.is_complete());
    assert_eq!((stored.totals.cells, stored.totals.sum), (2, 9.0));

    let mut other = DecodedChunk::default();
    let _ = other.set_cell(
        LocalCellPosition::new(0, 0),
        Cell::new(CellValue::Number(1.0)),
    );
    let disagreeing = reopen(spreadsheet_core::ChunkTotals::of(&other));
    assert_eq!(disagreeing.missing, [key], "bad totals are not trusted");
}

#[test]
fn edge_chunks_that_are_only_partly_covered_must_be_loaded() {
    let mut sheet = VirtualSheet::new(config(0));
    number(&mut sheet, 0, 0, 1.0);
    number(&mut sheet, 100, 0, 2.0);
    write_all(&mut sheet);
    let key = address(at(0, 0)).0;

    let region = CellRegion::new(50, 200, 0, 1).expect("rows 51 to 200");
    let aggregate = sheet.aggregate(region);
    assert_eq!(aggregate.missing, [key]);
    assert!(aggregate.scanned.is_empty());

    sheet.pin_chunk(key);
    let (_, plan) = sheet.plan_region(one_cell_region(at(9_000_000, 0)), 1);
    let mut data = DecodedChunk::default();
    let _ = data.set_cell(
        LocalCellPosition::new(0, 0),
        Cell::new(CellValue::Number(1.0)),
    );
    let _ = data.set_cell(
        LocalCellPosition::new(100, 0),
        Cell::new(CellValue::Number(2.0)),
    );
    sheet.complete_load(
        plan.expect("pinned chunk loads").request_id,
        1,
        [LoadedChunk {
            key,
            data: Some(Arc::new(data)),
        }],
    );
    let aggregate = sheet.aggregate(region);
    assert!(aggregate.missing.is_empty());
    assert_eq!(aggregate.totals.sum, 2.0);
    assert_eq!(aggregate.totals.cells, 1);
}

#[test]
fn dirty_chunks_are_scanned_instead_of_trusting_old_totals() {
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    number(&mut sheet, 0, 0, 1.0);
    write_all(&mut sheet);
    number(&mut sheet, 1, 0, 10.0);
    sheet.commit_input(at(2, 0), "TRUE").expect("edit");
    let aggregate = sheet.aggregate(CellRegion::new(0, 10, 0, 1).expect("valid"));
    assert!(aggregate.missing.is_empty());
    assert_eq!(aggregate.totals.sum, 11.0);
    assert_eq!(aggregate.totals.cells, 3);
    assert_eq!(aggregate.totals.numbers, 2);
}

#[test]
fn aggregates_follow_inserts_and_exclude_deleted_rows() {
    let mut sheet = VirtualSheet::new(config(1024 * 1024));
    for row in 0..10 {
        number(&mut sheet, row, 0, row as f64);
    }
    write_all(&mut sheet);
    let _ = sheet
        .delete(DimensionAxis::Row, 2, 3)
        .expect("delete")
        .expect("moves");
    let _ = sheet
        .insert(DimensionAxis::Row, 0, 4)
        .expect("insert")
        .expect("moves");
    let everything = sheet.aggregate(CellRegion::new(0, 100, 0, 1).expect("valid"));
    assert!(everything.missing.is_empty());
    assert_eq!(everything.totals.sum, 45.0 - 2.0 - 3.0 - 4.0);
    assert_eq!(everything.totals.cells, 7);
    let first_rows = sheet.aggregate(CellRegion::new(0, 6, 0, 1).expect("valid"));
    assert_eq!(first_rows.totals.sum, 1.0, "rows 0-3 are new, then 0 and 1");
}

/// A cache too small to keep anything: aggregates over unloaded chunks.
#[test]
fn random_aggregates_match_a_brute_force_model_with_evictions() {
    run_aggregate_model(600, 0x9e37_79b9_7f4a_7c15);
}

/// A roomy cache: chunks stay resident after writeback, so edits leave
/// clean-then-dirty chunks whose stored totals are stale.
#[test]
fn random_aggregates_match_a_brute_force_model_with_resident_chunks() {
    run_aggregate_model(1024 * 1024, 0x2545_f491_4f6c_dd1d);
}

/// Random edits, structure changes, writebacks and evictions on a small
/// chunk shape; every aggregate must match a brute-force sum once the
/// chunks it asks for are loaded.
fn run_aggregate_model(budget: usize, seed: u64) {
    use std::collections::{BTreeMap, HashMap};

    let mut state = seed;
    let mut next = move |bound: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % bound
    };
    const SIZE: u64 = 24;
    let mut metadata = VirtualSheet::new(config(0)).metadata_snapshot();
    metadata.chunk_shape = ChunkShape::new(4, 4).expect("small shape");
    let mut sheet = VirtualSheet::opening(config(budget));
    sheet.install_opened(Some(metadata), []).expect("opens");
    let mut model = BTreeMap::<(u64, u64), CellValue>::new();
    let mut disk = HashMap::<ChunkKey, Arc<DecodedChunk>>::new();

    let shift = |model: &mut BTreeMap<(u64, u64), CellValue>,
                 axis: DimensionAxis,
                 at: u64,
                 count: u64,
                 insert: bool| {
        let moved = std::mem::take(model);
        for ((row, column), value) in moved {
            let index = if axis == DimensionAxis::Row {
                row
            } else {
                column
            };
            let index = if insert {
                if index >= at { index + count } else { index }
            } else if index < at {
                index
            } else if index < at + count {
                continue;
            } else {
                index - count
            };
            let key = if axis == DimensionAxis::Row {
                (index, column)
            } else {
                (row, index)
            };
            let _ = model.insert(key, value);
        }
    };

    for step in 0..3_000 {
        match next(10) {
            0..=3 => {
                let (row, column) = (next(SIZE), next(SIZE));
                let value = match next(4) {
                    0 => CellValue::Text(format!("t{}", next(5))),
                    1 => CellValue::Bool(next(2) == 0),
                    _ => CellValue::Number((next(200) as f64 - 100.0) / 4.0),
                };
                if sheet
                    .set_cell(at(row, column), Cell::new(value.clone()))
                    .is_ok()
                {
                    let _ = model.insert((row, column), value);
                }
            }
            4 => {
                let (row, column) = (next(SIZE), next(SIZE));
                if sheet.clear_cell(at(row, column)).is_ok() {
                    let _ = model.remove(&(row, column));
                }
            }
            5 => {
                let axis = if next(2) == 0 {
                    DimensionAxis::Row
                } else {
                    DimensionAxis::Column
                };
                let (place, count) = (next(SIZE), next(3) + 1);
                if next(2) == 0 {
                    if sheet.insert(axis, place, count).is_ok() {
                        shift(&mut model, axis, place, count, true);
                    }
                } else if sheet.delete(axis, place, count).is_ok() {
                    shift(&mut model, axis, place, count, false);
                }
            }
            6 | 7 => {
                while let Some(plan) = sheet.take_writeback_plan() {
                    for snapshot in &plan.chunks {
                        if snapshot.data.is_empty() {
                            let _ = disk.remove(&snapshot.key);
                        } else {
                            let _ = disk.insert(snapshot.key, Arc::clone(&snapshot.data));
                        }
                    }
                    sheet.acknowledge_write(plan.request_id);
                }
            }
            _ => {
                let (top, left) = (next(SIZE * 2), next(SIZE * 2));
                let region =
                    CellRegion::new(top, top + next(SIZE) + 1, left, left + next(SIZE) + 1)
                        .expect("valid");
                let mut aggregate = sheet.aggregate(region);
                let mut pinned = Vec::new();
                for _attempt in 0..3 {
                    if aggregate.is_complete() {
                        break;
                    }
                    for key in aggregate.needed().collect::<Vec<_>>() {
                        sheet.pin_chunk(key);
                        pinned.push(key);
                    }
                    let (_, plan) = sheet.plan_region(one_cell_region(at(1_000, 1_000)), 1);
                    let plan = plan.expect("missing chunks load");
                    let loaded = plan
                        .keys
                        .iter()
                        .map(|key| LoadedChunk {
                            key: *key,
                            data: disk.get(key).cloned(),
                        })
                        .collect::<Vec<_>>();
                    sheet.complete_load(plan.request_id, 1, loaded);
                    aggregate = sheet.aggregate(region);
                }
                for key in pinned {
                    sheet.unpin_chunk(key);
                }
                assert!(aggregate.is_complete(), "step {step}: still missing");
                let inside = model
                    .iter()
                    .filter(|((row, column), _)| region.contains(at(*row, *column)))
                    .map(|(_, value)| value)
                    .collect::<Vec<_>>();
                let numbers = inside
                    .iter()
                    .filter_map(|value| match value {
                        CellValue::Number(number) => Some(*number),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let totals = aggregate.totals;
                assert_eq!(totals.cells, inside.len() as u64, "step {step}: count");
                assert_eq!(totals.numbers, numbers.len() as u64, "step {step}: numbers");
                assert_eq!(totals.sum, numbers.iter().sum::<f64>(), "step {step}: sum");
                assert_eq!(
                    totals.min,
                    numbers.iter().copied().reduce(f64::min),
                    "step {step}: min"
                );
                assert_eq!(
                    totals.max,
                    numbers.iter().copied().reduce(f64::max),
                    "step {step}: max"
                );
            }
        }
    }
}
