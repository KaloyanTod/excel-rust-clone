//! Translation between visible row or column indices and permanent IDs.
//!
//! Rows and columns keep their ID for life. Cells, chunks and custom sizes are
//! stored by ID, so inserting or deleting rows only rewrites this map: data
//! below the edit is never moved. An untouched axis is a single run that maps
//! every index to the identical ID.

use crate::SheetError;

/// A contiguous span of IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IdRange {
    /// First ID in the span.
    pub first: u64,
    /// Number of IDs; never zero for ranges produced by [`AxisMap`].
    pub len: u64,
}

impl IdRange {
    /// The span of `len` IDs that begins at `first`.
    #[must_use]
    pub const fn new(first: u64, len: u64) -> Self {
        Self { first, len }
    }

    /// Returns the last ID in the span.
    #[must_use]
    pub const fn last(self) -> u64 {
        self.first + (self.len - 1)
    }

    /// Returns whether `id` is in the span.
    #[must_use]
    pub const fn contains(self, id: u64) -> bool {
        id >= self.first && id - self.first < self.len
    }

    /// Returns whether the span shares an ID with `first..=last`.
    #[must_use]
    pub const fn overlaps(self, first: u64, last: u64) -> bool {
        self.len > 0 && self.first <= last && first <= self.last()
    }
}

/// One run in a persisted [`AxisLayout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AxisRun {
    /// Number of visible indices covered.
    pub len: u64,
    /// ID of the first index; the rest follow consecutively.
    pub first_id: u64,
}

/// Persisted form of an [`AxisMap`]: its runs in visible order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxisLayout {
    /// Runs in visible order; together they cover the axis.
    pub runs: Vec<AxisRun>,
    /// Next ID handed to an inserted row or column.
    pub next_fresh_id: u64,
}

/// A visible span and the IDs it maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    /// First visible index.
    pub visible_start: u64,
    /// ID shown at `visible_start`; the rest follow consecutively.
    pub first_id: u64,
    /// Number of indices.
    pub len: u64,
}

/// Consecutive indices from `start` that show consecutive IDs from `first_id`.
/// Runs lie next to each other and cover the whole axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    start: u64,
    len: u64,
    first_id: u64,
}

impl Run {
    /// One past the last visible index.
    const fn end(self) -> u64 {
        self.start + self.len
    }

    /// The IDs this run shows.
    const fn ids(self) -> IdRange {
        IdRange::new(self.first_id, self.len)
    }
}

/// Visible index ↔ permanent ID for one axis of `limit` indices.
///
/// Lookups cost `O(log runs)`; insert and delete cost `O(runs)`. Neither
/// depends on how many rows, columns or cells exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxisMap {
    runs: Vec<Run>,
    /// Indices into `runs`, sorted by `first_id`.
    by_id: Vec<usize>,
    limit: u64,
    next_fresh_id: u64,
}

impl AxisMap {
    /// Maps every index to the identical ID. Fresh IDs start at `limit`.
    #[must_use]
    pub fn identity(limit: u64) -> Self {
        let limit = limit.max(1);
        Self {
            runs: vec![Run {
                start: 0,
                len: limit,
                first_id: 0,
            }],
            by_id: vec![0],
            limit,
            next_fresh_id: limit,
        }
    }

    /// Rebuilds a map from persisted runs, validating every invariant.
    pub fn from_layout(limit: u64, layout: AxisLayout) -> Result<Self, SheetError> {
        let invalid = |reason: &str| SheetError::InvalidAxisLayout(reason.to_owned());
        if layout.runs.is_empty() {
            return Err(invalid("an axis needs at least one run"));
        }
        let mut runs = Vec::with_capacity(layout.runs.len());
        let mut start = 0_u64;
        for run in &layout.runs {
            if run.len == 0 {
                return Err(invalid("runs must not be empty"));
            }
            if run.first_id.checked_add(run.len).is_none() {
                return Err(invalid("run IDs overflow"));
            }
            runs.push(Run {
                start,
                len: run.len,
                first_id: run.first_id,
            });
            start = start
                .checked_add(run.len)
                .ok_or_else(|| invalid("run lengths overflow"))?;
        }
        if start != limit {
            return Err(invalid("runs must cover the whole axis"));
        }
        let mut map = Self {
            runs,
            by_id: Vec::new(),
            limit,
            next_fresh_id: layout.next_fresh_id,
        };
        map.rebuild_id_index();
        for pair in map.by_id.windows(2) {
            if map.runs[pair[0]].ids().last() >= map.runs[pair[1]].first_id {
                return Err(invalid("runs must not share IDs"));
            }
        }
        let highest_end = map
            .runs
            .iter()
            .map(|run| run.first_id + run.len)
            .max()
            .unwrap_or(0);
        if layout.next_fresh_id < limit || layout.next_fresh_id < highest_end.max(limit) {
            return Err(invalid("the fresh ID counter is behind IDs already in use"));
        }
        map.merge_contiguous();
        Ok(map)
    }

    /// Returns the persisted form of this map.
    #[must_use]
    pub fn layout(&self) -> AxisLayout {
        AxisLayout {
            runs: self
                .runs
                .iter()
                .map(|run| AxisRun {
                    len: run.len,
                    first_id: run.first_id,
                })
                .collect(),
            next_fresh_id: self.next_fresh_id,
        }
    }

    /// Number of visible indices on this axis.
    #[must_use]
    pub const fn limit(&self) -> u64 {
        self.limit
    }

    /// Number of runs: a measure of how fragmented the axis is.
    #[must_use]
    pub fn run_count(&self) -> usize {
        self.runs.len()
    }

    /// Returns whether every index maps to the identical ID.
    #[must_use]
    pub fn is_identity(&self) -> bool {
        self.runs.len() == 1 && self.runs[0].first_id == 0
    }

    /// Returns the ID shown at `visible`, or `None` past the end of the axis.
    #[must_use]
    pub fn id_of(&self, visible: u64) -> Option<u64> {
        if visible >= self.limit {
            return None;
        }
        let run = self.runs[self.run_index(visible)];
        Some(run.first_id + (visible - run.start))
    }

    /// Returns where `id` is shown, or `None` if it is not on the axis.
    #[must_use]
    pub fn visible_of(&self, id: u64) -> Option<u64> {
        let slot = self
            .by_id
            .partition_point(|&index| self.runs[index].first_id <= id);
        let run = self.runs[*self.by_id.get(slot.checked_sub(1)?)?];
        run.ids()
            .contains(id)
            .then(|| run.start + (id - run.first_id))
    }

    /// Returns the runs covering `start..end`, clipped to that span.
    #[must_use]
    pub fn segments(&self, start: u64, end: u64) -> Vec<Segment> {
        let end = end.min(self.limit);
        if start >= end {
            return Vec::new();
        }
        let mut segments = Vec::new();
        for run in &self.runs[self.run_index(start)..] {
            if run.start >= end {
                break;
            }
            let from = run.start.max(start);
            let to = run.end().min(end);
            segments.push(Segment {
                visible_start: from,
                first_id: run.first_id + (from - run.start),
                len: to - from,
            });
        }
        segments
    }

    /// Returns the largest visible index among IDs in `first..=last`, or
    /// `None` if none of them is on the axis.
    #[must_use]
    pub fn last_visible_in(&self, first: u64, last: u64) -> Option<u64> {
        if first > last {
            return None;
        }
        let begin = self
            .by_id
            .partition_point(|&index| self.runs[index].first_id <= first)
            .saturating_sub(1);
        let mut best = None;
        for &index in &self.by_id[begin..] {
            let run = self.runs[index];
            if run.first_id > last {
                break;
            }
            if run.ids().overlaps(first, last) {
                let id = last.min(run.ids().last());
                let visible = run.start + (id - run.first_id);
                best = best.max(Some(visible));
            }
        }
        best
    }

    /// Returns whether any ID in `range` is on the axis.
    #[must_use]
    pub fn is_mapped(&self, range: IdRange) -> bool {
        range.len > 0 && self.last_visible_in(range.first, range.last()).is_some()
    }

    /// Returns whether every ID in `first..=last` is on the axis.
    #[must_use]
    pub fn all_mapped(&self, first: u64, last: u64) -> bool {
        let begin = self
            .by_id
            .partition_point(|&index| self.runs[index].first_id <= first)
            .saturating_sub(1);
        let mut needed = first;
        for &index in &self.by_id[begin..] {
            let ids = self.runs[index].ids();
            if !ids.contains(needed) {
                return false;
            }
            if ids.last() >= last {
                return true;
            }
            needed = ids.last() + 1;
        }
        false
    }

    /// Inserts `count` fresh indices at `at`. Indices pushed past the end of
    /// the axis leave it; their IDs are returned.
    pub fn insert(&mut self, at: u64, count: u64) -> Result<Vec<IdRange>, SheetError> {
        self.check_range(at, count)?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let fresh = self.allocate(count)?;
        let slot = self.split_at(at);
        self.runs.insert(
            slot,
            Run {
                start: at,
                len: count,
                first_id: fresh,
            },
        );
        for run in &mut self.runs[slot + 1..] {
            run.start += count;
        }
        let pushed_off = self.truncate_to_limit();
        self.merge_contiguous();
        Ok(pushed_off)
    }

    /// Deletes `count` indices at `at` and returns their IDs. Fresh indices
    /// fill the end of the axis so its length does not change.
    pub fn delete(&mut self, at: u64, count: u64) -> Result<Vec<IdRange>, SheetError> {
        self.check_range(at, count)?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let fresh = self.allocate(count)?;
        let first = self.split_at(at);
        let after = self.split_at(at + count);
        let mut removed = self
            .runs
            .drain(first..after)
            .map(Run::ids)
            .collect::<Vec<_>>();
        for run in &mut self.runs[first..] {
            run.start -= count;
        }
        self.runs.push(Run {
            start: self.limit - count,
            len: count,
            first_id: fresh,
        });
        self.merge_contiguous();
        removed.sort_unstable();
        Ok(removed)
    }

    /// Replaces this map with `other`, keeping the larger fresh ID counter so
    /// IDs handed out before are never reused.
    pub fn restore(&mut self, other: &Self) {
        let next_fresh_id = self.next_fresh_id.max(other.next_fresh_id);
        *self = other.clone();
        self.next_fresh_id = next_fresh_id;
    }

    /// Refuses a range that does not lie on the axis.
    fn check_range(&self, at: u64, count: u64) -> Result<(), SheetError> {
        if at < self.limit && count <= self.limit - at {
            Ok(())
        } else {
            Err(SheetError::AxisRangeOutOfBounds { at, count })
        }
    }

    /// Hands out `count` IDs that were never used before.
    fn allocate(&mut self, count: u64) -> Result<u64, SheetError> {
        let first = self.next_fresh_id;
        self.next_fresh_id = first
            .checked_add(count)
            .filter(|next| *next < u64::MAX)
            .ok_or(SheetError::CoordinateOverflow)?;
        Ok(first)
    }

    /// Slot of the run that shows `visible`.
    fn run_index(&self, visible: u64) -> usize {
        self.runs
            .partition_point(|run| run.start <= visible)
            .saturating_sub(1)
    }

    /// Ensures a run starts at `visible` and returns its slot.
    fn split_at(&mut self, visible: u64) -> usize {
        if visible >= self.limit {
            return self.runs.len();
        }
        let slot = self.run_index(visible);
        let run = self.runs[slot];
        if run.start == visible {
            return slot;
        }
        let left = visible - run.start;
        self.runs[slot].len = left;
        self.runs.insert(
            slot + 1,
            Run {
                start: visible,
                len: run.len - left,
                first_id: run.first_id + left,
            },
        );
        slot + 1
    }

    /// Cuts off what an insert pushed past the end of the axis and returns the
    /// IDs that were cut.
    fn truncate_to_limit(&mut self) -> Vec<IdRange> {
        let mut pushed_off = Vec::new();
        while let Some(last) = self.runs.last_mut() {
            if last.start >= self.limit {
                pushed_off.push(last.ids());
                let _ = self.runs.pop();
                continue;
            }
            if last.end() > self.limit {
                let keep = self.limit - last.start;
                pushed_off.push(IdRange::new(last.first_id + keep, last.len - keep));
                last.len = keep;
            }
            break;
        }
        pushed_off.sort_unstable();
        pushed_off
    }

    /// Joins neighbouring runs whose IDs continue each other, such as the two
    /// halves left by an insert that was undone, then rebuilds the ID index.
    fn merge_contiguous(&mut self) {
        let mut merged: Vec<Run> = Vec::with_capacity(self.runs.len());
        for run in self.runs.drain(..) {
            match merged.last_mut() {
                Some(previous)
                    if previous.first_id.checked_add(previous.len) == Some(run.first_id) =>
                {
                    previous.len += run.len;
                }
                _ => merged.push(run),
            }
        }
        self.runs = merged;
        self.rebuild_id_index();
    }

    /// Sorts the runs by ID again. Needed after every change of the runs.
    fn rebuild_id_index(&mut self) {
        self.by_id = (0..self.runs.len()).collect();
        let runs = &self.runs;
        self.by_id
            .sort_unstable_by_key(|&index| runs[index].first_id);
    }
}

#[cfg(test)]
mod tests {
    use super::{AxisLayout, AxisMap, AxisRun, IdRange, Segment};
    use crate::SheetError;

    const LIMIT: u64 = 100;

    fn ids(map: &AxisMap, visible: &[u64]) -> Vec<Option<u64>> {
        visible.iter().map(|index| map.id_of(*index)).collect()
    }

    #[test]
    fn an_identity_map_is_one_run_and_translates_both_ways() {
        let map = AxisMap::identity(LIMIT);
        assert!(map.is_identity());
        assert_eq!(map.run_count(), 1);
        assert_eq!(
            ids(&map, &[0, 42, 99, 100]),
            [Some(0), Some(42), Some(99), None]
        );
        assert_eq!(map.visible_of(42), Some(42));
        assert_eq!(map.visible_of(100), None);
    }

    #[test]
    fn insert_splices_fresh_ids_and_shifts_everything_after() {
        let mut map = AxisMap::identity(LIMIT);
        let pushed_off = map.insert(10, 3).expect("valid insert");
        assert_eq!(pushed_off, [IdRange::new(97, 3)]);
        assert_eq!(
            ids(&map, &[9, 10, 12, 13, 99]),
            [Some(9), Some(100), Some(102), Some(10), Some(96)]
        );
        assert_eq!(map.visible_of(10), Some(13));
        assert_eq!(map.visible_of(101), Some(11));
        assert_eq!(map.visible_of(97), None);
        assert_eq!(map.run_count(), 3);
        assert!(!map.is_identity());
    }

    #[test]
    fn delete_detaches_ids_and_appends_fresh_rows_at_the_end() {
        let mut map = AxisMap::identity(LIMIT);
        let detached = map.delete(10, 5).expect("valid delete");
        assert_eq!(detached, [IdRange::new(10, 5)]);
        assert_eq!(
            ids(&map, &[9, 10, 94, 95, 99]),
            [Some(9), Some(15), Some(99), Some(100), Some(104)]
        );
        assert_eq!(map.visible_of(12), None);
        assert_eq!(map.visible_of(15), Some(10));
    }

    #[test]
    fn adjacent_runs_with_contiguous_ids_merge() {
        let mut map = AxisMap::identity(LIMIT);
        map.insert(10, 3).expect("insert");
        map.delete(10, 3).expect("delete the inserted rows");
        assert_eq!(map.run_count(), 2, "0..97 merges back into one run");
        assert_eq!(map.id_of(50), Some(50));
    }

    #[test]
    fn fresh_ids_are_never_reused_after_restore() {
        let mut map = AxisMap::identity(LIMIT);
        let before = map.clone();
        map.insert(5, 2).expect("insert");
        let first_fresh = map.id_of(5);
        map.restore(&before);
        assert_eq!(ids(&map, &[5, 6, 7]), ids(&before, &[5, 6, 7]));
        map.insert(5, 1).expect("insert again");
        assert!(map.id_of(5) > first_fresh);
    }

    #[test]
    fn segments_clip_runs_to_a_visible_span() {
        let mut map = AxisMap::identity(LIMIT);
        map.insert(10, 3).expect("insert");
        assert_eq!(
            map.segments(8, 15),
            [
                Segment {
                    visible_start: 8,
                    first_id: 8,
                    len: 2
                },
                Segment {
                    visible_start: 10,
                    first_id: 100,
                    len: 3
                },
                Segment {
                    visible_start: 13,
                    first_id: 10,
                    len: 2
                },
            ]
        );
        assert!(map.segments(20, 20).is_empty());
    }

    #[test]
    fn last_visible_in_ignores_detached_ids() {
        let mut map = AxisMap::identity(LIMIT);
        map.delete(10, 5).expect("delete");
        assert_eq!(map.last_visible_in(0, 14), Some(9));
        assert_eq!(map.last_visible_in(10, 14), None);
        assert_eq!(map.last_visible_in(12, 20), Some(15));
        assert!(map.is_mapped(IdRange::new(8, 3)));
        assert!(!map.is_mapped(IdRange::new(10, 5)));
    }

    #[test]
    fn layouts_round_trip_and_invalid_layouts_are_rejected() {
        let mut map = AxisMap::identity(LIMIT);
        map.insert(30, 4).expect("insert");
        map.delete(2, 1).expect("delete");
        let restored = AxisMap::from_layout(LIMIT, map.layout()).expect("valid layout");
        assert_eq!(restored, map);

        let short = AxisLayout {
            runs: vec![AxisRun {
                len: 50,
                first_id: 0,
            }],
            next_fresh_id: LIMIT,
        };
        assert!(matches!(
            AxisMap::from_layout(LIMIT, short),
            Err(SheetError::InvalidAxisLayout(_))
        ));
        let overlapping = AxisLayout {
            runs: vec![
                AxisRun {
                    len: 50,
                    first_id: 0,
                },
                AxisRun {
                    len: 50,
                    first_id: 49,
                },
            ],
            next_fresh_id: LIMIT,
        };
        assert!(AxisMap::from_layout(LIMIT, overlapping).is_err());
        let stale_counter = AxisLayout {
            runs: vec![
                AxisRun {
                    len: 99,
                    first_id: 0,
                },
                AxisRun {
                    len: 1,
                    first_id: 150,
                },
            ],
            next_fresh_id: 120,
        };
        assert!(AxisMap::from_layout(LIMIT, stale_counter).is_err());
    }

    /// Compares the run map with a plain vector of IDs over random edits.
    #[test]
    fn random_edits_match_a_naive_model() {
        const SMALL: u64 = 64;
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        let mut map = AxisMap::identity(SMALL);
        let mut model = (0..SMALL).collect::<Vec<_>>();
        let mut fresh = SMALL;
        for step in 0..2_000 {
            let at = next(SMALL);
            let count = next(SMALL - at) + 1;
            if next(2) == 0 {
                let pushed = map.insert(at, count).expect("valid insert");
                let inserted = (fresh..fresh + count).collect::<Vec<_>>();
                fresh += count;
                let tail = model.split_off(at as usize);
                model.extend(inserted);
                model.extend(tail);
                let mut expected = model.split_off(SMALL as usize);
                expected.sort_unstable();
                let mut got = pushed
                    .iter()
                    .flat_map(|range| range.first..range.first + range.len)
                    .collect::<Vec<_>>();
                got.sort_unstable();
                assert_eq!(got, expected, "step {step}: pushed-off IDs");
            } else {
                let detached = map.delete(at, count).expect("valid delete");
                let mut expected = model
                    .drain(at as usize..(at + count) as usize)
                    .collect::<Vec<_>>();
                model.extend(fresh..fresh + count);
                fresh += count;
                expected.sort_unstable();
                let mut got = detached
                    .iter()
                    .flat_map(|range| range.first..range.first + range.len)
                    .collect::<Vec<_>>();
                got.sort_unstable();
                assert_eq!(got, expected, "step {step}: detached IDs");
            }
            for (visible, id) in model.iter().enumerate() {
                assert_eq!(map.id_of(visible as u64), Some(*id), "step {step}");
                assert_eq!(map.visible_of(*id), Some(visible as u64), "step {step}");
            }
            assert_eq!(
                AxisMap::from_layout(SMALL, map.layout()).as_ref(),
                Ok(&map),
                "step {step}: layout round trip"
            );
        }
    }

    #[test]
    fn out_of_range_operations_are_rejected_and_zero_counts_are_no_ops() {
        let mut map = AxisMap::identity(LIMIT);
        assert!(matches!(
            map.insert(100, 1),
            Err(SheetError::AxisRangeOutOfBounds { .. })
        ));
        assert!(map.delete(95, 6).is_err());
        assert_eq!(map.insert(5, 0), Ok(Vec::new()));
        assert!(map.is_identity());
        let pushed = map.insert(90, 10).expect("fill to the end");
        assert_eq!(pushed, [IdRange::new(90, 10)]);
    }

    #[test]
    fn all_mapped_needs_every_id() {
        let mut map = AxisMap::identity(100);
        assert!(map.all_mapped(0, 99));
        assert!(!map.all_mapped(99, 100));
        let _ = map.delete(10, 5).expect("delete");
        assert!(map.all_mapped(0, 9));
        assert!(map.all_mapped(15, 99));
        assert!(!map.all_mapped(9, 15));
        assert!(!map.all_mapped(11, 12));
        // Deleting made IDs 100 to 104, and inserting makes 105 and 106.
        let _ = map.insert(3, 2).expect("insert");
        assert!(map.all_mapped(105, 106));
        assert!(map.all_mapped(0, 9), "split, but complete");
    }
}
