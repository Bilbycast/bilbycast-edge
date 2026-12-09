// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Whether a passthrough source gives the segmenter a random-access point to
//! start on (edge#212).
//!
//! A segment starts only on one: an H.264 IDR, an H.264 intra picture
//! carrying a recovery point with `recovery_frame_cnt` 0, or an HEVC IRAP.
//! A source with none of those — gradual decoding refresh alone, intra
//! pictures with no recovery-point message, or a feed whose random-access
//! points are further apart than a player waits — publishes `init.mp4` and
//! no segment, and until edge#212 it did so without a word. H.264 sources
//! whose only random-access points were recovery points (IDR-less DVB) were
//! the common case, and they now start segments; what is left is reported.
//!
//! [`RandomAccessWatch`] times the wait from the arrival of the first video
//! access unit of a wait to the first random-access point the segmenter
//! takes. A wait begins at the output's start and again at each stream
//! discontinuity (an input switch: the new source must bring its own); one
//! already running carries on across a discontinuity, so a flow switching
//! between two such sources faster than the threshold is still reported.
//! Past [`threshold`] it reports once; the random-access point that ends the
//! wait reports that, if the wait was reported.

use std::time::{Duration, Instant};

/// The least a wait runs before it is reported: past any GOP a broadcast
/// encoder sends, whatever the segment length.
const MIN_THRESHOLD: Duration = Duration::from_secs(10);

/// How long a wait runs before it is reported: three segments, and never
/// under [`MIN_THRESHOLD`].
pub(super) fn threshold(segment_duration_secs: f64) -> Duration {
    Duration::try_from_secs_f64(3.0 * segment_duration_secs)
        .unwrap_or(MIN_THRESHOLD)
        .max(MIN_THRESHOLD)
}

/// What a wait has come to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Change {
    /// No random-access point within the threshold.
    Missing {
        /// From the wait's first access unit to this one.
        waited: Duration,
        /// Video access units in the wait.
        access_units: u64,
        /// Among them, H.264 recovery points no segment starts on: gradual
        /// decoding refresh, on a P or B picture or with a count above 0.
        gradual_refresh: u64,
    },
    /// A random-access point ended a wait that had been reported.
    Found { waited: Duration },
}

/// One output's wait for a random-access point.
#[derive(Debug)]
pub(super) struct RandomAccessWatch {
    /// Waiting: from the start, and again from a stream discontinuity, until
    /// the segmenter takes a random-access point.
    armed: bool,
    /// When the wait's first access unit arrived.
    since: Option<Instant>,
    access_units: u64,
    gradual_refresh: u64,
    /// The wait has been reported.
    reported: bool,
}

impl RandomAccessWatch {
    pub(super) fn new() -> Self {
        Self { armed: true, since: None, access_units: 0, gradual_refresh: 0, reported: false }
    }

    /// Whether the output is waiting for a random-access point.
    pub(super) fn waiting(&self) -> bool {
        self.armed
    }

    /// A stream discontinuity: the source from here on must bring a
    /// random-access point of its own. A wait already running carries on.
    pub(super) fn rearm(&mut self) {
        if !self.armed {
            *self = Self::new();
        }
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
        if !self.armed {
            return None;
        }
        let waited = at.saturating_duration_since(*self.since.get_or_insert(at));
        if took_random_access {
            let reported = self.reported;
            *self = Self { armed: false, ..Self::new() };
            return reported.then_some(Change::Found { waited });
        }
        self.access_units += 1;
        self.gradual_refresh += u64::from(gradual_refresh);
        if self.reported || waited < threshold {
            return None;
        }
        self.reported = true;
        Some(Change::Missing {
            waited,
            access_units: self.access_units,
            gradual_refresh: self.gradual_refresh,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Duration = Duration::from_secs(10);

    fn after(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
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
        // Disarmed: nothing more until a discontinuity.
        assert_eq!(w.access_unit(after(start, 60_000), false, false, T), None);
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
            [Change::Missing { waited: T, access_units: 251, gradual_refresh: 11 }],
        );
        assert_eq!(
            w.access_unit(after(start, 12_000), true, false, T),
            Some(Change::Found { waited: Duration::from_secs(12) }),
        );
        assert_eq!(w.access_unit(after(start, 40_000), false, false, T), None);
    }

    #[test]
    fn a_discontinuity_rearms_the_watch() {
        let start = Instant::now();
        let mut w = RandomAccessWatch::new();
        assert_eq!(w.access_unit(start, true, false, T), None);
        w.rearm();
        assert_eq!(w.access_unit(after(start, 1_000), false, false, T), None);
        assert!(matches!(
            w.access_unit(after(start, 11_000), false, false, T),
            Some(Change::Missing { access_units: 2, .. }),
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
                w.rearm();
            }
            reports += w.access_unit(after(start, ms), false, false, T).is_some() as u32;
        }
        assert_eq!(reports, 1);
    }
}
