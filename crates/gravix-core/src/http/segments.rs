// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from Xtreme Download Manager (XDM), Copyright (C) Subhra Das Gupta,
// GNU GPL with no version limit (used here under version 3, GPL-2.0 §9): SegmentDownloader.java, SegmentImpl.java.
// Changed for Gravix: rewritten in Rust, 2027.

//! The segment table of one download: which byte ranges exist, which are on
//! disk, and which a worker is writing now. Pure logic, no I/O.
//!
//! Ported from XDM's `SegmentDownloader`: split the active segment with the
//! largest remainder in half, let a finished segment absorb the untouched one
//! that starts at its end ("needy chunk"), and retry failed segments first.
//!
//! Positions are absolute file offsets. For each segment
//! `start <= written <= reserved <= end`: `[start, written)` is on disk,
//! `[written, reserved)` is being written by the segment's worker. A split
//! only ever cuts above `reserved`, so segments never overlap or leave gaps.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::model::SegmentProgress;

/// End of the single segment of a download whose length is unknown.
pub(crate) const UNKNOWN_END: u64 = u64::MAX;

/// One segment as stored in the resume journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SegmentRecord {
    /// First byte.
    pub start: u64,
    /// One past the last byte.
    pub end: u64,
    /// Bytes on disk from `start`.
    pub written: u64,
}

#[derive(Debug, Clone)]
struct Segment {
    id: u32,
    start: u64,
    end: u64,
    written: u64,
    reserved: u64,
    active: bool,
    fails: u32,
    retry_at: Option<Instant>,
}

impl Segment {
    fn finished(&self) -> bool {
        self.written == self.end
    }
}

/// First backoff step; a tenth of it under test, so retry tests run quickly.
const BACKOFF_BASE: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 500 });

/// Backoff before a failed segment is retried: 0.5, 1, 2, 4, then 5 seconds.
pub(crate) fn backoff(fails: u32) -> Duration {
    backoff_from(BACKOFF_BASE, fails)
}

/// `base` doubled per failure after the first, capped at ten times `base`.
fn backoff_from(base: Duration, fails: u32) -> Duration {
    base.saturating_mul(1 << fails.saturating_sub(1).min(4))
        .min(base.saturating_mul(10))
}

/// All segments of one download, ordered by `start`.
#[derive(Debug, Clone)]
pub(crate) struct SegmentTable {
    segments: Vec<Segment>,
    next_id: u32,
}

impl SegmentTable {
    /// One segment covering the whole file (or an unbounded one when the
    /// length is unknown).
    pub(crate) fn new(total: Option<u64>) -> Self {
        Self::from_records(&[SegmentRecord {
            start: 0,
            end: total.unwrap_or(UNKNOWN_END),
            written: 0,
        }])
    }

    /// Rebuild from the journal. Nothing is active.
    pub(crate) fn from_records(records: &[SegmentRecord]) -> Self {
        let mut segments: Vec<Segment> = records
            .iter()
            .zip(0u32..)
            .map(|(r, id)| {
                let written = r.start.saturating_add(r.written).min(r.end);
                Segment {
                    id,
                    start: r.start,
                    end: r.end,
                    written,
                    reserved: written,
                    active: false,
                    fails: 0,
                    retry_at: None,
                }
            })
            .collect();
        segments.sort_by_key(|s| s.start);
        let next_id = u32::try_from(segments.len()).unwrap_or(u32::MAX);
        Self { segments, next_id }
    }

    /// The journal's view: only bytes on disk count.
    pub(crate) fn records(&self) -> Vec<SegmentRecord> {
        self.segments
            .iter()
            .map(|s| SegmentRecord {
                start: s.start,
                end: s.end,
                written: s.written - s.start,
            })
            .collect()
    }

    /// The progress window's view: the journal's plus which segments are active.
    pub(crate) fn progress(&self) -> Vec<SegmentProgress> {
        self.records()
            .into_iter()
            .zip(&self.segments)
            .map(|(r, s)| SegmentProgress {
                start: r.start,
                end: (r.end != UNKNOWN_END).then_some(r.end),
                written: r.written,
                active: s.active,
            })
            .collect()
    }

    fn get(&self, id: u32) -> Option<&Segment> {
        self.segments.iter().find(|s| s.id == id)
    }

    fn get_mut(&mut self, id: u32) -> Option<&mut Segment> {
        self.segments.iter_mut().find(|s| s.id == id)
    }

    /// Bytes on disk across all segments.
    pub(crate) fn written_total(&self) -> u64 {
        self.segments.iter().map(|s| s.written - s.start).sum()
    }

    /// Segments with a worker.
    pub(crate) fn active_count(&self) -> usize {
        self.segments.iter().filter(|s| s.active).count()
    }

    /// Every byte is on disk.
    pub(crate) fn all_finished(&self) -> bool {
        self.segments.iter().all(Segment::finished)
    }

    /// A segment's write position and end. `None` when it is gone.
    pub(crate) fn position(&self, id: u32) -> Option<(u64, u64)> {
        self.get(id).map(|s| (s.written, s.end))
    }

    /// Throw away what a segment wrote, for a server that can't resume: the
    /// next attempt starts at the segment's first byte. Failures still count.
    pub(crate) fn rewind(&mut self, id: u32) {
        if let Some(s) = self.get_mut(id) {
            s.written = s.start;
            s.reserved = s.start;
        }
    }

    /// Where a (re)starting worker must request from: its first byte not on
    /// disk, and the segment's end. Forgets any unfinished reservation, so a
    /// failed write can't leave a hole. `None` when the segment is gone.
    pub(crate) fn restart_point(&mut self, id: u32) -> Option<(u64, u64)> {
        let s = self.get_mut(id)?;
        s.reserved = s.written;
        Some((s.written, s.end))
    }

    /// Claim up to `want` bytes for writing. Returns the file offset and the
    /// number of bytes claimed, which is 0 once the segment has reached its
    /// end. `None` when the segment is gone (absorbed by its neighbour).
    pub(crate) fn reserve(&mut self, id: u32, want: u64) -> Option<(u64, u64)> {
        let s = self.get_mut(id)?;
        let n = want.min(s.end - s.reserved);
        let at = s.reserved;
        s.reserved += n;
        Some((at, n))
    }

    /// Record `n` claimed bytes as written. Receiving data clears the
    /// segment's failure count.
    pub(crate) fn commit(&mut self, id: u32, n: u64) {
        if let Some(s) = self.get_mut(id) {
            s.written = (s.written + n).min(s.reserved);
            if n > 0 {
                s.fails = 0;
            }
        }
    }

    /// A download of unknown length hit end of stream: its size is what was
    /// written.
    pub(crate) fn finish_unknown(&mut self, id: u32) {
        if let Some(s) = self.get_mut(id) {
            s.end = s.written;
            s.reserved = s.written;
        }
    }

    /// The segment's worker died or gave up. Returns its consecutive
    /// failure count; it becomes eligible for retry after [`backoff`].
    pub(crate) fn fail(&mut self, id: u32, now: Instant) -> u32 {
        let Some(s) = self.get_mut(id) else { return 0 };
        s.active = false;
        s.reserved = s.written;
        s.fails += 1;
        s.retry_at = Some(now + backoff(s.fails));
        s.fails
    }

    /// The segment's worker stopped without failing (finished, or stopped).
    pub(crate) fn release(&mut self, id: u32) {
        if let Some(s) = self.get_mut(id) {
            s.active = false;
            s.reserved = s.written;
        }
    }

    /// Mark every segment idle (after all workers were stopped).
    pub(crate) fn release_all(&mut self) {
        for s in &mut self.segments {
            s.active = false;
            s.reserved = s.written;
        }
    }

    /// XDM's needy-chunk merge: a segment that reached its end absorbs the
    /// untouched segment starting right there, so its connection keeps
    /// streaming. Returns the absorbed segment's id.
    pub(crate) fn absorb_next(&mut self, id: u32) -> Option<u32> {
        let (end, finished) = self.get(id).map(|s| (s.end, s.finished()))?;
        if !finished {
            return None;
        }
        let pos = self
            .segments
            .iter()
            .position(|n| n.start == end && n.reserved == n.start && !n.finished())?;
        let next = self.segments.remove(pos);
        let s = self.get_mut(id)?;
        s.end = next.end;
        Some(next.id)
    }

    /// XDM's `createChunk`: up to `max` active segments, retrying failed
    /// segments whose backoff has passed first, then splitting the active
    /// segment with the largest remainder (when `split` and the remainder is
    /// at least `min`). Returns the segments that need a worker, already
    /// marked active.
    pub(crate) fn plan(&mut self, max: usize, min: u64, split: bool, now: Instant) -> Vec<u32> {
        let mut started = Vec::new();
        while self.active_count() < max {
            if let Some(s) = self
                .segments
                .iter_mut()
                .find(|s| !s.active && !s.finished() && s.retry_at.is_none_or(|t| t <= now))
            {
                s.active = true;
                started.push(s.id);
                continue;
            }
            if split && let Some(id) = self.split_largest(min) {
                started.push(id);
                continue;
            }
            break;
        }
        started
    }

    /// Split the active segment with the largest unclaimed remainder; the new
    /// half is returned active.
    fn split_largest(&mut self, min: u64) -> Option<u32> {
        let (pos, rem) = self
            .segments
            .iter()
            .enumerate()
            .filter(|(_, s)| s.active && s.end != UNKNOWN_END)
            .map(|(i, s)| (i, s.end - s.reserved))
            .filter(|&(_, rem)| rem >= min.max(2))
            .max_by_key(|&(_, rem)| rem)?;
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let old = &mut self.segments[pos];
        let cut = old.end - rem / 2;
        let new = Segment {
            id,
            start: cut,
            end: old.end,
            written: cut,
            reserved: cut,
            active: true,
            fails: 0,
            retry_at: None,
        };
        old.end = cut;
        self.segments.insert(pos + 1, new);
        Some(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIB: u64 = 1024;
    const MIN: u64 = 256 * KIB;

    fn now() -> Instant {
        Instant::now()
    }

    fn ends(t: &SegmentTable) -> Vec<(u64, u64)> {
        t.segments.iter().map(|s| (s.start, s.end)).collect()
    }

    #[test]
    fn new_table_covers_the_whole_file() {
        assert_eq!(ends(&SegmentTable::new(Some(100))), vec![(0, 100)]);
    }

    #[test]
    fn unknown_length_gets_an_unbounded_segment() {
        assert_eq!(ends(&SegmentTable::new(None)), vec![(0, UNKNOWN_END)]);
    }

    #[test]
    fn plan_starts_the_first_segment() {
        let mut t = SegmentTable::new(Some(100));
        assert_eq!(t.plan(1, MIN, true, now()), vec![0]);
    }

    #[test]
    fn plan_splits_up_to_the_maximum() {
        let mut t = SegmentTable::new(Some(8 * MIN * 4));
        t.plan(8, MIN, true, now());
        assert_eq!(t.active_count(), 8);
    }

    #[test]
    fn split_gives_the_new_segment_the_upper_half_of_the_remainder() {
        let mut t = SegmentTable::new(Some(1000 * KIB));
        t.plan(1, MIN, true, now());
        t.reserve(0, 100 * KIB);
        t.plan(2, MIN, true, now());
        // rem = 900 KiB: the old keeps 450, the new takes the last 450.
        assert_eq!(ends(&t), vec![(0, 550 * KIB), (550 * KIB, 1000 * KIB)]);
    }

    #[test]
    fn split_picks_the_largest_remainder() {
        let mut t = SegmentTable::new(Some(4096 * KIB));
        t.plan(2, MIN, true, now()); // [0,2048) [2048,4096)
        t.reserve(1, 1024 * KIB);
        t.plan(3, MIN, true, now());
        assert_eq!(ends(&t)[0], (0, 1024 * KIB));
    }

    #[test]
    fn split_never_cuts_reserved_bytes() {
        let mut t = SegmentTable::new(Some(1000 * KIB));
        t.plan(1, MIN, true, now());
        t.reserve(0, 999 * KIB);
        t.plan(2, 1, true, now());
        assert!(t.segments[0].end >= 999 * KIB);
    }

    #[test]
    fn remainder_below_minimum_is_not_split() {
        let mut t = SegmentTable::new(Some(MIN - 1));
        assert_eq!(t.plan(8, MIN, true, now()).len(), 1);
    }

    #[test]
    fn remainder_at_minimum_is_split() {
        let mut t = SegmentTable::new(Some(MIN));
        assert_eq!(t.plan(8, MIN, true, now()).len(), 2);
    }

    #[test]
    fn no_split_when_splitting_is_off() {
        let mut t = SegmentTable::new(Some(100 * MIN));
        assert_eq!(t.plan(8, MIN, false, now()).len(), 1);
    }

    #[test]
    fn unknown_length_is_never_split() {
        let mut t = SegmentTable::new(None);
        assert_eq!(t.plan(8, MIN, true, now()).len(), 1);
    }

    #[test]
    fn reserve_stops_at_the_segment_end() {
        let mut t = SegmentTable::new(Some(10));
        assert_eq!(t.reserve(0, 64), Some((0, 10)));
    }

    #[test]
    fn reserve_at_the_end_claims_nothing() {
        let mut t = SegmentTable::new(Some(10));
        t.reserve(0, 10);
        assert_eq!(t.reserve(0, 1), Some((10, 0)));
    }

    #[test]
    fn reserve_on_a_missing_segment_is_none() {
        let mut t = SegmentTable::new(Some(10));
        assert_eq!(t.reserve(7, 1), None);
    }

    #[test]
    fn commit_counts_written_bytes() {
        let mut t = SegmentTable::new(Some(10));
        t.reserve(0, 4);
        t.commit(0, 4);
        assert_eq!(t.written_total(), 4);
    }

    #[test]
    fn commit_never_passes_the_reservation() {
        let mut t = SegmentTable::new(Some(10));
        t.reserve(0, 4);
        t.commit(0, 9);
        assert_eq!(t.written_total(), 4);
    }

    #[test]
    fn restart_point_drops_an_unfinished_reservation() {
        let mut t = SegmentTable::new(Some(10));
        t.reserve(0, 6);
        t.commit(0, 2);
        assert_eq!(t.restart_point(0), Some((2, 10)));
    }

    #[test]
    fn fail_drops_the_reservation_so_the_range_is_refetched() {
        let mut t = SegmentTable::new(Some(10));
        t.reserve(0, 6);
        t.commit(0, 2);
        t.fail(0, now());
        assert_eq!(t.reserve(0, 10), Some((2, 8)));
    }

    #[test]
    fn failed_segment_waits_for_its_backoff() {
        let mut t = SegmentTable::new(Some(10));
        let start = now();
        t.plan(1, MIN, true, start);
        t.fail(0, start);
        assert!(t.plan(1, MIN, true, start).is_empty());
    }

    #[test]
    fn failed_segment_is_retried_after_its_backoff() {
        let mut t = SegmentTable::new(Some(10));
        let start = now();
        t.plan(1, MIN, true, start);
        t.fail(0, start);
        assert_eq!(t.plan(1, MIN, true, start + backoff(1)), vec![0]);
    }

    #[test]
    fn retry_comes_before_a_split() {
        let mut t = SegmentTable::new(Some(100 * MIN));
        let start = now();
        t.plan(2, MIN, true, start);
        t.fail(1, start);
        let later = start + backoff(1);
        assert_eq!(t.plan(2, MIN, true, later), vec![1]);
    }

    #[test]
    fn failures_count_up_until_data_arrives() {
        let mut t = SegmentTable::new(Some(10));
        t.fail(0, now());
        assert_eq!(t.fail(0, now()), 2);
    }

    #[test]
    fn data_clears_the_failure_count() {
        let mut t = SegmentTable::new(Some(10));
        t.fail(0, now());
        t.reserve(0, 1);
        t.commit(0, 1);
        assert_eq!(t.fail(0, now()), 1);
    }

    #[rstest::rstest]
    #[case(1, 500)]
    #[case(2, 1_000)]
    #[case(3, 2_000)]
    #[case(4, 4_000)]
    #[case(5, 5_000)]
    #[case(40, 5_000)]
    fn backoff_doubles_up_to_five_seconds(#[case] fails: u32, #[case] ms: u64) {
        let real_base = Duration::from_millis(500);
        assert_eq!(backoff_from(real_base, fails), Duration::from_millis(ms));
    }

    #[test]
    fn backoff_under_test_is_a_tenth_of_the_real_one() {
        assert_eq!(backoff(1), Duration::from_millis(50));
        assert_eq!(backoff(40), Duration::from_millis(500));
    }

    #[test]
    fn journal_with_bytes_past_a_segment_end_is_clamped() {
        let t = SegmentTable::from_records(&[SegmentRecord {
            start: 0,
            end: 100,
            written: 150,
        }]);
        assert_eq!(t.written_total(), 100);
    }

    #[test]
    fn journal_records_out_of_order_are_sorted() {
        let t = SegmentTable::from_records(&[
            SegmentRecord {
                start: 500,
                end: 1000,
                written: 0,
            },
            SegmentRecord {
                start: 0,
                end: 500,
                written: 10,
            },
        ]);
        let starts: Vec<u64> = t.records().iter().map(|r| r.start).collect();
        assert_eq!(starts, [0, 500]);
    }

    fn finished_first_of_two() -> SegmentTable {
        let mut t = SegmentTable::new(Some(1000 * KIB));
        t.plan(2, MIN, true, now());
        t.reserve(0, 500 * KIB);
        t.commit(0, 500 * KIB);
        t
    }

    #[test]
    fn finished_segment_absorbs_an_untouched_neighbour() {
        let mut t = finished_first_of_two();
        assert_eq!(t.absorb_next(0), Some(1));
    }

    #[test]
    fn absorbing_extends_the_segment_to_the_neighbours_end() {
        let mut t = finished_first_of_two();
        t.absorb_next(0);
        assert_eq!(ends(&t), vec![(0, 1000 * KIB)]);
    }

    #[test]
    fn neighbour_with_reserved_bytes_is_not_absorbed() {
        let mut t = finished_first_of_two();
        t.reserve(1, 1);
        assert_eq!(t.absorb_next(0), None);
    }

    #[test]
    fn unfinished_segment_absorbs_nothing() {
        let mut t = SegmentTable::new(Some(1000 * KIB));
        t.plan(2, MIN, true, now());
        assert_eq!(t.absorb_next(0), None);
    }

    #[test]
    fn absorbed_segment_is_gone() {
        let mut t = finished_first_of_two();
        t.absorb_next(0);
        assert_eq!(t.position(1), None);
    }

    #[test]
    fn position_reports_written_and_end() {
        let mut t = SegmentTable::new(Some(10));
        t.reserve(0, 4);
        t.commit(0, 3);
        assert_eq!(t.position(0), Some((3, 10)));
    }

    #[test]
    fn rewind_forgets_written_bytes() {
        let mut t = SegmentTable::new(Some(10));
        t.reserve(0, 4);
        t.commit(0, 4);
        t.rewind(0);
        assert_eq!(t.written_total(), 0);
    }

    #[test]
    fn rewind_keeps_the_failure_count() {
        let mut t = SegmentTable::new(Some(10));
        t.fail(0, now());
        t.rewind(0);
        assert_eq!(t.fail(0, now()), 2);
    }

    #[test]
    fn finish_unknown_sets_the_size_to_what_was_written() {
        let mut t = SegmentTable::new(None);
        t.reserve(0, 42);
        t.commit(0, 42);
        t.finish_unknown(0);
        assert!(t.all_finished());
    }

    /// A resumed table has more segments than connections: only the running
    /// ones are active.
    #[rstest::rstest]
    #[case::one_running(1, [true, false, false])]
    #[case::two_running(2, [true, true, false])]
    fn progress_marks_only_running_segments(#[case] max: usize, #[case] active: [bool; 3]) {
        let records = [0, 1, 2].map(|i| SegmentRecord {
            start: i * MIN,
            end: (i + 1) * MIN,
            written: 1,
        });
        let mut t = SegmentTable::from_records(&records);
        t.plan(max, MIN, true, now());

        let got: Vec<bool> = t.progress().iter().map(|s| s.active).collect();

        assert_eq!(got, active);
    }

    #[test]
    fn records_round_trip_through_the_journal() {
        let mut t = finished_first_of_two();
        t.reserve(1, 10);
        t.commit(1, 7);
        let back = SegmentTable::from_records(&t.records());
        assert_eq!(back.records(), t.records());
    }

    #[test]
    fn journal_records_only_written_bytes() {
        let mut t = SegmentTable::new(Some(10));
        t.reserve(0, 8);
        t.commit(0, 3);
        assert_eq!(t.records()[0].written, 3);
    }

    #[test]
    fn restored_table_has_nothing_active() {
        let t = SegmentTable::from_records(&finished_first_of_two().records());
        assert_eq!(t.active_count(), 0);
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;

        #[derive(Debug, Clone)]
        enum Op {
            Plan(usize),
            Reserve(usize, u64),
            Commit(usize),
            Fail(usize),
            Release(usize),
            Absorb(usize),
            Journal,
        }

        fn op() -> impl Strategy<Value = Op> {
            prop_oneof![
                (1usize..10).prop_map(Op::Plan),
                (0usize..16, 1u64..5000).prop_map(|(i, n)| Op::Reserve(i, n)),
                (0usize..16).prop_map(Op::Commit),
                (0usize..16).prop_map(Op::Fail),
                (0usize..16).prop_map(Op::Release),
                (0usize..16).prop_map(Op::Absorb),
                Just(Op::Journal),
            ]
        }

        /// Segments partition `[0, total)` and keep `start <= written <= reserved <= end`.
        fn check(t: &SegmentTable, total: u64) -> Result<(), TestCaseError> {
            let mut pos = 0;
            for s in &t.segments {
                prop_assert_eq!(s.start, pos, "gap or overlap at {}", pos);
                prop_assert!(s.start <= s.written && s.written <= s.reserved && s.reserved <= s.end);
                pos = s.end;
            }
            prop_assert_eq!(pos, total);
            Ok(())
        }

        proptest! {
            #[test]
            fn segments_never_overlap_or_leave_gaps(
                total in 1u64..200_000,
                ops in prop::collection::vec(op(), 1..200),
            ) {
                let mut t = SegmentTable::new(Some(total));
                // Bytes claimed by a worker but not yet committed: (id, n).
                let mut pending: Vec<(u32, u64)> = Vec::new();
                // Bytes that reached the file, by offset, to catch double writes.
                let mut on_disk = vec![false; usize::try_from(total).unwrap()];
                let clock = Instant::now();
                for (step, op) in ops.into_iter().enumerate() {
                    let now = clock + Duration::from_secs(step as u64 * 6);
                    let id_at = |t: &SegmentTable, i: usize| t.segments.get(i % t.segments.len()).map(|s| s.id);
                    match op {
                        Op::Plan(max) => { t.plan(max, 1000, true, now); }
                        Op::Reserve(i, n) => {
                            let Some(id) = id_at(&t, i) else { continue };
                            if pending.iter().any(|p| p.0 == id) { continue; }
                            if let Some((at, got)) = t.reserve(id, n) {
                                for b in at..at + got {
                                    let b = usize::try_from(b).unwrap();
                                    prop_assert!(!on_disk[b], "byte {} claimed twice", b);
                                }
                                pending.push((id, got));
                            }
                        }
                        Op::Commit(i) => {
                            if pending.is_empty() { continue; }
                            let (id, n) = pending.remove(i % pending.len());
                            let (at, _) = t.restart_point_peek(id);
                            for b in at..at + n {
                                on_disk[usize::try_from(b).unwrap()] = true;
                            }
                            t.commit(id, n);
                        }
                        Op::Fail(i) => {
                            let Some(id) = id_at(&t, i) else { continue };
                            pending.retain(|p| p.0 != id);
                            t.fail(id, now);
                        }
                        Op::Release(i) => {
                            let Some(id) = id_at(&t, i) else { continue };
                            pending.retain(|p| p.0 != id);
                            t.release(id);
                        }
                        Op::Absorb(i) => {
                            let Some(id) = id_at(&t, i) else { continue };
                            if let Some(gone) = t.absorb_next(id) {
                                prop_assert!(!pending.iter().any(|p| p.0 == gone));
                            }
                        }
                        Op::Journal => {
                            pending.clear();
                            t = SegmentTable::from_records(&t.records());
                        }
                    }
                    check(&t, total)?;
                    let expected = on_disk.iter().filter(|b| **b).count() as u64;
                    prop_assert_eq!(t.written_total(), expected);
                }
            }
        }
    }

    impl SegmentTable {
        /// Test helper: the segment's write position, without changing it.
        fn restart_point_peek(&self, id: u32) -> (u64, u64) {
            self.get(id).map(|s| (s.written, s.end)).unwrap_or_default()
        }
    }
}
