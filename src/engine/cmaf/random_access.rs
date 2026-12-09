// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Whether a passthrough source gives the segmenter a random-access point to
//! start a segment on (edge#212).
//!
//! A segment starts, and the open one closes, only on one: an H.264 IDR, an
//! H.264 intra picture carrying a recovery point with `recovery_frame_cnt`
//! 0, or an HEVC IRAP. A source with none of those — gradual decoding
//! refresh alone, intra pictures with no recovery-point message — publishes
//! `init.mp4` and no segment, or none after the one its last random-access
//! point opened, which the open-segment cap closes
//! (`segmenter::OPEN_SEGMENT_CAP_90K`, past the longest [`threshold`]) and
//! publishes, its video dropped from there until one arrives; until edge#212
//! it did either without a word, and held that segment open, unpublished,
//! for as long as it ran. A feed whose random-access points are further apart
//! than the wait below publishes segments as long as its GOP, up to the cap.
//! H.264 sources whose only random-access points were recovery points
//! (IDR-less DVB) were the common case, and they now start segments; what is
//! left is reported.
//!
//! [`RandomAccessWatch`] times a **wait**: the video arriving since the last
//! random-access point the segmenter took, or since the output started. A
//! stream discontinuity (an input switch: the new source must bring its own)
//! starts a wait again when the one running began at a random-access point
//! of the old source and has not been reported; otherwise the wait carries
//! on, so a flow switching between two sources without random access faster
//! than the threshold is still reported. The wait counts the time over which
//! access units arrived, each step between two of them up to [`MAX_STEP`]: an
//! input that stops sending for a while (a reconnect, a stall) is not video
//! with no random-access point in it.
//!
//! Past [`threshold`] a wait is reported, once; the random-access point that
//! ends a reported wait reports that. One a seam's wait drops
//! (`VideoSegmenter::awaiting_past_a_seam`) ends only a wait not yet
//! reported ([`RandomAccessWatch::held_random_access`]): it starts no
//! segment. After a reported wait has ended, no other is reported until the
//! source has shown [`REARM_AFTER`] of video in waits that each ended within
//! the threshold, or a discontinuity — so a source whose random-access points
//! are a little further apart than the threshold is reported once, not at
//! every one, while one that recovers and later loses random access (an
//! encoder switched to periodic intra refresh under the same connection) is
//! reported again.
//!
//! [`LeadingPictures`] is the rule that drops the leading pictures of the
//! random-access point a wait for one ended on: after an input switch, the
//! new source's first (`VideoSegmenter::await_random_access`, and the
//! `video_encode` re-encoder's own wait), after the open-segment cap, the
//! source's next, and at a seam, the point stepping back that the
//! passthrough segmenter took or waited past (`VideoSegmenter::push`).

use std::time::{Duration, Instant};

use super::segmenter::MAX_COMPOSITION_OFFSET_90K;

/// The least a wait runs before it is reported: past any GOP a broadcast
/// encoder sends, whatever the segment length.
const MIN_THRESHOLD: Duration = Duration::from_secs(10);

/// The most one step between two access units counts towards a wait.
const MAX_STEP: Duration = Duration::from_secs(1);

/// How much video, in waits that each ended within the threshold, turns
/// reporting back on after a reported wait has ended. A wait past the
/// threshold meanwhile, reported or not, starts the count again.
const REARM_AFTER: Duration = Duration::from_secs(300);

/// How long a wait runs before it is reported: three segments, and never
/// under [`MIN_THRESHOLD`].
pub(super) fn threshold(segment_duration_secs: f64) -> Duration {
    Duration::try_from_secs_f64(3.0 * segment_duration_secs)
        .unwrap_or(MIN_THRESHOLD)
        .max(MIN_THRESHOLD)
}

/// The leading pictures of a random-access point some media was dropped
/// ahead of, and the rule that drops them too.
///
/// A leading picture follows its random-access point in decode order and
/// presents before it: an HEVC RASL or RADL picture, or an H.264 open-GOP B
/// picture ahead of an intra picture carrying a recovery point. A RASL
/// picture, or such a B picture, references pictures from before the
/// random-access point; after an input switch those are the old source's,
/// or were never sent, and it decodes as garbage. A RADL picture decodes,
/// but presents before the point the new source starts at, among the old
/// source's last pictures. So once a wait for a random-access point has
/// ended on one, every picture presenting before it is dropped until the
/// next random-access point (edge#212). So too at a seam, a random-access
/// point stepping back, whose leading pictures reference, or present among,
/// the outgoing source's pictures the seam dropped. A random-access point
/// taken in the ordinary run of a stream starts no such rule: what its
/// leading pictures reference is in the media before it, which was not
/// dropped.
///
/// An H.264 leading picture may itself be a reference picture (the middle B
/// of a B-pyramid), and dropping it leaves a gap in `frame_num`. That is
/// deliberate: a decoder fills the gap with "non-existing" frames (§8.2.5.2;
/// FFmpeg does whatever `gaps_in_frame_num_value_allowed_flag` says), as it
/// does at the recovery point itself, whose `frame_num` follows nothing the
/// old source sent, and no picture presenting at or after a recovery point
/// of count 0 references a leading picture — what references one presents
/// before the point and is dropped with it. Kept, the picture would show the
/// old source's pictures, or nothing, in place of the new one's.
#[derive(Default)]
pub(super) struct LeadingPictures {
    /// The presentation time (90 kHz) of the random-access point a wait
    /// ended on, until the next random-access point.
    before: Option<u64>,
}

impl LeadingPictures {
    /// A wait for a random-access point ended on one presenting at `pts`.
    pub(super) fn start(&mut self, pts: u64) {
        self.before = Some(pts);
    }

    /// Whether an access unit presenting at `pts` is one of those leading
    /// pictures, to drop: it presents before the random-access point, by up
    /// to [`MAX_COMPOSITION_OFFSET_90K`] (the furthest a picture presents
    /// after it decodes), compared on the 33-bit clock. An access unit with
    /// no presentation time of its own is not judged.
    ///
    /// A random-access point ends the rule, and so does a picture presenting
    /// further than [`MAX_COMPOSITION_OFFSET_90K`] from the point either
    /// way. After it: that picture decodes after the point presents, and so
    /// does every picture after it in decode order, so none of them presents
    /// before the point. Before it: no leading picture presents that far
    /// before its point — it presents no earlier than it decodes, after the
    /// point, which decodes at most that much before the point presents — so
    /// the source has jumped back, and its pictures are not the point's.
    /// Kept until the next random-access point alone, the rule would
    /// outlive a source that sends no other (an intra-refresh encoder, after
    /// its one IDR), and drop every picture within its reach before the
    /// point once a lap of the 33-bit clock (26.5 h), or a restart below the
    /// point, brought the source's timestamps round to it.
    pub(super) fn drops(&mut self, random_access: bool, pts: Option<u64>) -> bool {
        if random_access {
            self.before = None;
            return false;
        }
        let (Some(rap), Some(pts)) = (self.before, pts) else {
            return false;
        };
        const MASK_33: u64 = (1 << 33) - 1;
        let ahead = rap.wrapping_sub(pts) & MASK_33;
        if ahead != 0 && ahead <= MAX_COMPOSITION_OFFSET_90K {
            return true;
        }
        if pts.wrapping_sub(rap) & MASK_33 > MAX_COMPOSITION_OFFSET_90K {
            self.before = None;
        }
        false
    }
}

/// What a wait has come to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Change {
    /// No random-access point within the threshold.
    Missing {
        /// The video time in the wait.
        waited: Duration,
        /// Video access units in the wait.
        access_units: u64,
        /// Among them, H.264 recovery points no segment starts on: gradual
        /// decoding refresh, on a P or B picture or with a count above 0.
        gradual_refresh: u64,
        /// Among them, random-access points a wait for one dropped because
        /// the parameter sets a decoder starts from had not all come since
        /// the stream discontinuity ([`RandomAccessWatch::note_without_sets`]).
        without_sets: u64,
    },
    /// A random-access point ended a wait that had been reported.
    Found { waited: Duration },
}

/// One output's wait for a random-access point.
#[derive(Debug)]
pub(super) struct RandomAccessWatch {
    /// A wait may be reported: from the output's start, again from each
    /// stream discontinuity, and again once [`REARM_AFTER`] of video has
    /// come in waits within the threshold — until a reported wait ends.
    reportable: bool,
    /// While no wait may be reported: the video in the waits since the last
    /// one that ran past the threshold, or since the reported wait ended.
    within_threshold: Duration,
    /// The wait began at a random-access point the segmenter took, rather
    /// than at the output's start or a discontinuity.
    after_random_access: bool,
    /// When the previous access unit arrived.
    last: Option<Instant>,
    /// The video time in the wait: each step between its access units, up
    /// to [`MAX_STEP`].
    waited: Duration,
    access_units: u64,
    gradual_refresh: u64,
    without_sets: u64,
    /// The wait has been reported.
    reported: bool,
}

impl RandomAccessWatch {
    pub(super) fn new() -> Self {
        Self {
            reportable: true,
            within_threshold: Duration::ZERO,
            after_random_access: false,
            last: None,
            waited: Duration::ZERO,
            access_units: 0,
            gradual_refresh: 0,
            without_sets: 0,
            reported: false,
        }
    }

    /// Whether the wait running now may still be reported: what an access
    /// unit's gradual decoding refresh is asked for.
    pub(super) fn may_report(&self) -> bool {
        self.reportable && !self.reported
    }

    /// The video time in the wait running now.
    #[cfg(test)]
    pub(super) fn waited(&self) -> Duration {
        self.waited
    }

    /// A stream discontinuity: the source from here on must bring a
    /// random-access point of its own, and a wait for it may be reported. A
    /// wait that began at one of the old source's starts again; one that
    /// did not, or that has been reported, carries on.
    pub(super) fn discontinuity(&mut self) {
        self.reportable = true;
        if self.after_random_access && !self.reported {
            self.restart(false);
        }
    }

    /// A wait of `waited` ended while none may be reported: within the
    /// threshold it counts towards [`REARM_AFTER`], past it the count starts
    /// again.
    fn rearm_after(&mut self, waited: Duration, threshold: Duration) {
        if waited >= threshold {
            self.within_threshold = Duration::ZERO;
            return;
        }
        self.within_threshold = self.within_threshold.saturating_add(waited);
        if self.within_threshold >= REARM_AFTER {
            self.reportable = true;
        }
    }

    fn restart(&mut self, after_random_access: bool) {
        self.after_random_access = after_random_access;
        self.waited = Duration::ZERO;
        self.access_units = 0;
        self.gradual_refresh = 0;
        self.without_sets = 0;
        self.reported = false;
    }

    /// The access unit [`Self::access_unit`] is told of next is a
    /// random-access point a wait for one dropped because the parameter sets
    /// a decoder starts from have not all come since the stream
    /// discontinuity: the source sends random-access points, and what is
    /// missing is their sets. Counted, a wait reported as a source sending
    /// none was a source sending them without the sets.
    pub(super) fn note_without_sets(&mut self) {
        self.without_sets += 1;
    }

    /// One video access unit, which arrived `at`. `took_random_access`: the
    /// segmenter took it as a random-access point. `gradual_refresh`: it is
    /// an H.264 recovery point no segment starts on
    /// (`nalu::h264_is_gradual_refresh`).
    pub(super) fn access_unit(
        &mut self,
        at: Instant,
        took_random_access: bool,
        gradual_refresh: bool,
        threshold: Duration,
    ) -> Option<Change> {
        if let Some(last) = self.last {
            let step = at.saturating_duration_since(last).min(MAX_STEP);
            self.waited = self.waited.saturating_add(step);
        }
        self.last = Some(at);
        if took_random_access {
            let found = self.reported.then_some(Change::Found { waited: self.waited });
            if found.is_some() {
                self.reportable = false;
                self.within_threshold = Duration::ZERO;
            } else if !self.reportable {
                self.rearm_after(self.waited, threshold);
            }
            self.restart(true);
            return found;
        }
        self.access_units += 1;
        self.gradual_refresh += u64::from(gradual_refresh);
        if !self.may_report() || self.waited < threshold {
            return None;
        }
        self.reported = true;
        Some(Change::Missing {
            waited: self.waited,
            access_units: self.access_units,
            gradual_refresh: self.gradual_refresh,
            without_sets: self.without_sets,
        })
    }

    /// One video access unit, which arrived `at`: a random-access point a
    /// seam's wait dropped (`VideoSegmenter::awaiting_past_a_seam`), only
    /// because it does not yet lie past the media the seam left. The source
    /// sent it, so it ends a wait not yet reported as one taken does: a
    /// seam on a long-GOP source is not a source sending none. It ends no
    /// reported wait, though, and turns no reporting off: it starts no
    /// segment, and the seam's wait may never let one through (a source
    /// sending no later point, an intra-refresh encoder after its one IDR),
    /// so "segments start from it" would be said of a point that started
    /// nothing, and the warning that stood true would be the last word no
    /// more. That wait runs on to a point taken.
    pub(super) fn held_random_access(
        &mut self,
        at: Instant,
        threshold: Duration,
    ) -> Option<Change> {
        let ends_the_wait = !self.reported;
        self.access_unit(at, ends_the_wait, false, threshold)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Leading pictures present before their random-access point, by at
    /// most the furthest a picture presents after it decodes, across the
    /// 33-bit wrap too; the next random-access point ends the rule, and a
    /// picture with no timestamp is not judged. (A picture further from the
    /// point than that ends the rule too: see the next test.)
    #[test]
    fn leading_pictures_are_those_presenting_before_the_point() {
        const WRAP: u64 = 1 << 33;
        for rap in [900_000, 1_800] {
            let mut leading = LeadingPictures::default();
            assert!(!leading.drops(false, Some(0)), "no rule yet");
            leading.start(rap);
            let before = |by: u64| Some(rap.wrapping_sub(by) & (WRAP - 1));
            assert!(leading.drops(false, before(3_600)), "{rap}: a frame before");
            assert!(leading.drops(false, before(MAX_COMPOSITION_OFFSET_90K)));
            assert!(!leading.drops(false, Some(rap)));
            assert!(!leading.drops(false, Some(rap + 3_600)), "a trailing picture");
            assert!(!leading.drops(false, None), "nothing to judge by");
            assert!(leading.drops(false, before(1_800)), "the rule holds to the next point");
            assert!(!leading.drops(true, before(1_800)), "a random-access point is never dropped");
            assert!(!leading.drops(false, before(1_800)), "and it ends the rule");
        }
    }

    /// A picture presenting further from the point than any leading picture
    /// can ends the rule without another random-access point, which a
    /// source may never send (an intra-refresh encoder after its one IDR):
    /// one after it, past which no picture presents before the point, or
    /// one before it, a source jumping back. Held to the next point, the
    /// rule dropped every picture within its reach before the point once a
    /// lap of the 33-bit clock later (26.5 h), or once a restart below the
    /// point climbed back to it.
    #[test]
    fn a_picture_past_any_leading_pictures_reach_ends_the_rule() {
        const WRAP: i64 = 1 << 33;
        const MAX: i64 = MAX_COMPOSITION_OFFSET_90K as i64;
        for rap in [900_000, WRAP - 1_800] {
            let at = |by: i64| Some((rap + by).rem_euclid(WRAP) as u64);
            let mut leading = LeadingPictures::default();
            leading.start(rap as u64);
            assert!(!leading.drops(false, at(MAX)), "{rap}: a trailing picture within the reach");
            assert!(leading.drops(false, at(-3_600)), "{rap}: the rule holds");
            assert!(!leading.drops(false, at(MAX + 1)), "{rap}: past the reach");
            assert!(!leading.drops(false, at(WRAP - 3_600)), "{rap}: a lap on, not leading it");
            let mut leading = LeadingPictures::default();
            leading.start(rap as u64);
            assert!(!leading.drops(false, at(-MAX - 1)), "{rap}: too far before to lead it");
            assert!(!leading.drops(false, at(-3_600)), "{rap}: the source jumped back");
        }
    }

    const T: Duration = Duration::from_secs(10);

    fn after(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    /// Access units every 40 ms from `from_ms` to before `to_ms`, a
    /// random-access point at each multiple of `rap_every_ms` if there is
    /// one, and what each reported.
    fn feed(
        w: &mut RandomAccessWatch,
        start: Instant,
        from_ms: u64,
        to_ms: u64,
        rap_every_ms: Option<u64>,
    ) -> Vec<Change> {
        (from_ms..to_ms)
            .step_by(40)
            .filter_map(|ms| {
                let rap = rap_every_ms.is_some_and(|every| ms % every == 0);
                w.access_unit(after(start, ms), rap, false, T)
            })
            .collect()
    }

    #[test]
    fn the_threshold_is_three_segments_and_never_under_ten_seconds() {
        assert_eq!(threshold(2.0), Duration::from_secs(10));
        assert_eq!(threshold(6.0), Duration::from_secs(18));
        assert_eq!(threshold(f64::NAN), MIN_THRESHOLD);
        assert_eq!(threshold(-1.0), MIN_THRESHOLD);
    }

    #[test]
    fn a_random_access_point_inside_the_threshold_reports_nothing() {
        let start = Instant::now();
        let mut w = RandomAccessWatch::new();
        for ms in (0..9_960).step_by(40) {
            assert_eq!(w.access_unit(after(start, ms), false, false, T), None);
        }
        assert_eq!(w.access_unit(after(start, 9_960), true, false, T), None);
        // Random-access points every second from there on: nothing.
        assert_eq!(feed(&mut w, start, 10_000, 60_000, Some(1_000)), []);
    }

    #[test]
    fn a_wait_past_the_threshold_is_reported_once_and_its_end_once() {
        let start = Instant::now();
        let mut w = RandomAccessWatch::new();
        let mut reports = Vec::new();
        for ms in (0..12_000).step_by(40) {
            reports.extend(w.access_unit(after(start, ms), false, ms % 1_000 == 0, T));
        }
        assert_eq!(
            reports,
            [Change::Missing { waited: T, access_units: 251, gradual_refresh: 11, without_sets: 0 }],
        );
        assert_eq!(
            w.access_unit(after(start, 12_000), true, false, T),
            Some(Change::Found { waited: Duration::from_secs(12) }),
        );
    }

    /// The first random-access point does not end the watch: a source that
    /// sends one and then none (an intra-refresh encoder's one IDR) holds
    /// the segment it opened open, and is reported.
    #[test]
    fn a_wait_after_a_random_access_point_is_reported() {
        let start = Instant::now();
        let mut w = RandomAccessWatch::new();
        assert_eq!(w.access_unit(start, true, false, T), None);
        let reports: Vec<_> = (40..12_000)
            .step_by(40)
            .filter_map(|ms| w.access_unit(after(start, ms), false, true, T))
            .collect();
        assert_eq!(
            reports,
            [Change::Missing { waited: T, access_units: 250, gradual_refresh: 250, without_sets: 0 }],
        );
    }

    /// A random-access point a seam's wait drops ends a wait not yet
    /// reported, as one taken does: the source sent it. It ends no reported
    /// wait, and leaves reporting on: the wait runs on to a point taken,
    /// whose end is reported then — or, if none ever comes, the warning
    /// stands. Taken as one taken, it raised "segments start from it" while
    /// the seam's wait held every picture back, and turned reporting off.
    #[test]
    fn a_point_a_seams_wait_drops_ends_only_a_wait_not_reported() {
        let start = Instant::now();
        let mut w = RandomAccessWatch::new();
        assert_eq!(w.access_unit(start, true, false, T), None);
        assert_eq!(feed(&mut w, start, 40, 9_000, None), []);
        assert_eq!(w.held_random_access(after(start, 9_000), T), None);
        assert_eq!(w.waited(), Duration::ZERO, "not reported: it ends the wait");
        assert_eq!(feed(&mut w, start, 9_040, 19_000, None), [], "the next one is under T");
        let reports = feed(&mut w, start, 19_000, 21_000, None);
        assert!(matches!(reports[..], [Change::Missing { .. }]), "{reports:?}");
        assert_eq!(w.held_random_access(after(start, 21_000), T), None, "not found");
        assert!(w.waited() > T, "the reported wait runs on");
        assert_eq!(feed(&mut w, start, 21_040, 40_000, None), [], "reported once");
        assert_eq!(
            w.access_unit(after(start, 40_000), true, false, T),
            Some(Change::Found { waited: Duration::from_secs(31) }),
            "a point taken ends it",
        );
    }

    /// Random-access points a little further apart than the threshold: one
    /// report and its end, for the run of the source, not one at each.
    #[test]
    fn a_source_whose_random_access_points_are_far_apart_is_reported_once() {
        let start = Instant::now();
        let mut w = RandomAccessWatch::new();
        assert_eq!(w.access_unit(start, true, false, T), None);
        let reports = feed(&mut w, start, 40, 60_000, Some(12_000));
        assert_eq!(
            reports,
            [
                Change::Missing { waited: T, access_units: 250, gradual_refresh: 0, without_sets: 0 },
                Change::Found { waited: Duration::from_secs(12) },
            ],
        );
        // A discontinuity: the next source's run may be reported again.
        w.discontinuity();
        let reports = feed(&mut w, start, 60_000, 74_000, Some(12_000));
        assert!(
            matches!(reports[..], [Change::Missing { .. }, Change::Found { .. }]),
            "{reports:?}",
        );
    }

    /// After a reported wait has ended, a source that shows five minutes of
    /// video with its random-access points within the threshold and then
    /// loses random access is reported again; a wait past the threshold in
    /// those five minutes starts them again.
    #[test]
    fn a_source_that_recovers_and_loses_random_access_again_is_reported_again() {
        let start = Instant::now();
        let mut w = RandomAccessWatch::new();
        assert_eq!(w.access_unit(start, true, false, T), None);
        // One 12 s GOP: reported, and its end.
        let reports = feed(&mut w, start, 40, 12_040, Some(12_000));
        assert!(
            matches!(reports[..], [Change::Missing { .. }, Change::Found { .. }]),
            "{reports:?}",
        );
        // 298 s of 2 s GOPs, then a 14 s wait: not reported, and it starts
        // the count again.
        assert_eq!(feed(&mut w, start, 12_040, 310_040, Some(2_000)), []);
        assert_eq!(feed(&mut w, start, 310_040, 324_000, None), []);
        // 10 s of 2 s GOPs and a 12 s wait: still not reported.
        assert_eq!(feed(&mut w, start, 324_000, 334_040, Some(2_000)), []);
        assert_eq!(feed(&mut w, start, 334_040, 346_000, None), []);
        // Five minutes of 2 s GOPs, then none: reported, and its end.
        assert_eq!(feed(&mut w, start, 346_000, 646_040, Some(2_000)), []);
        assert_eq!(
            feed(&mut w, start, 646_040, 658_000, None),
            [Change::Missing { waited: T, access_units: 250, gradual_refresh: 0, without_sets: 0 }],
        );
        assert_eq!(
            w.access_unit(after(start, 658_000), true, false, T),
            Some(Change::Found { waited: Duration::from_secs(12) }),
        );
    }

    /// An input that stops sending is not a source without random access:
    /// a gap between two access units counts a second at most.
    #[test]
    fn a_gap_in_the_input_is_not_counted() {
        let start = Instant::now();
        let mut w = RandomAccessWatch::new();
        // Joined mid-GOP: 0.4 s of video, then 15 s of nothing, then the
        // rest of the GOP.
        assert_eq!(feed(&mut w, start, 0, 400, None), []);
        assert_eq!(feed(&mut w, start, 15_400, 16_000, None), []);
        assert!(w.waited() < Duration::from_secs(2), "{:?}", w.waited());
        assert_eq!(w.access_unit(after(start, 16_000), true, false, T), None);
        // The same after a random-access point.
        assert_eq!(feed(&mut w, start, 40_000, 41_000, None), []);
        assert!(w.waited() < Duration::from_secs(2), "{:?}", w.waited());
    }

    #[test]
    fn a_discontinuity_starts_the_wait_again_after_a_random_access_point() {
        let start = Instant::now();
        let mut w = RandomAccessWatch::new();
        assert_eq!(w.access_unit(start, true, false, T), None);
        // Eight seconds of the old source's GOP, then a switch: the new
        // source is given the whole threshold.
        assert_eq!(feed(&mut w, start, 40, 8_000, None), []);
        w.discontinuity();
        assert_eq!(feed(&mut w, start, 8_000, 17_960, None), []);
        assert!(matches!(
            w.access_unit(after(start, 17_960), false, false, T),
            Some(Change::Missing { access_units: 250, .. }),
        ));
    }

    /// Two sources without random access, switched between faster than the
    /// threshold, are still reported: a wait carries on across a switch.
    #[test]
    fn a_running_wait_carries_on_across_a_discontinuity() {
        let start = Instant::now();
        let mut w = RandomAccessWatch::new();
        let mut reports = 0;
        for ms in (0..12_000).step_by(40) {
            if ms % 4_000 == 0 {
                w.discontinuity();
            }
            reports += w.access_unit(after(start, ms), false, false, T).is_some() as u32;
        }
        assert_eq!(reports, 1);
    }
}
