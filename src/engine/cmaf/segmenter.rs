// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! CMAF segmenter state machine.
//!
//! Phase 1: H.264 video passthrough only.
//! Phase 2: HEVC video passthrough; DASH MPD generator alongside HLS.
//! Phase 3: AAC audio passthrough/encode + H.264 video re-encode.
//!
//! # Coordination model
//!
//! Video drives segment boundaries. Each random-access point — an IDR, an
//! HEVC IRAP, or on passthrough an H.264 recovery point of count 0 (edge#212)
//! — at or after `last_cut_dts + target_duration_90k` opens a new segment. A
//! passthrough segment that none closes is closed at the open-segment cap
//! ([`OPEN_SEGMENT_CAP_90K`] or [`OPEN_SEGMENT_CAP_BYTES`]), and the video
//! dropped until a random-access point opens the next one, after the gap
//! (edge#212). Audio frames are buffered into the *current* video segment
//! as they arrive and flushed atomically when the video boundary fires.
//! This keeps audio and video PTS aligned to the segment without imposing
//! a second cut decision on the audio path.
//!
//! All codec work (audio decode/encode, video decode/encode) runs in
//! `tokio::task::spawn_blocking` workers fed by bounded mpsc channels.
//! Drop-on-full prevents the broadcast subscriber from being blocked.

use std::collections::VecDeque;

use super::fmp4::{AudioTrack, Sample, VideoCodec, VideoTrack};
use super::nalu::{filter_frame_nalus_h264, filter_frame_nalus_h265, to_length_prefixed};
use super::random_access::LeadingPictures;

/// Incremental 33-bit PTS unwrapper → 64-bit monotonic clock.
pub struct PtsUnwrap {
    last: Option<u64>,
    base_unwrapped: u64,
}

impl PtsUnwrap {
    pub fn new() -> Self {
        Self {
            last: None,
            base_unwrapped: 0,
        }
    }

    /// MPEG-TS PTS is 33 bits (mod 2^33). Unwrap to a monotonic 64-bit
    /// clock by detecting wraps and adding 2^33 each time.
    pub fn unwrap(&mut self, pts33: u64) -> u64 {
        const MASK: u64 = (1u64 << 33) - 1;
        const HALF: u64 = 1u64 << 32;
        let pts = pts33 & MASK;
        match self.last {
            None => {
                self.last = Some(pts);
                self.base_unwrapped = 0;
                pts
            }
            Some(prev) => {
                if prev > HALF && pts < (prev - HALF) {
                    self.base_unwrapped += 1u64 << 33;
                }
                self.last = Some(pts);
                self.base_unwrapped + pts
            }
        }
    }

    /// Where `pts33`, a step back from the last value of less than half a
    /// lap, sits on the unwrapped clock — a lap down when the step crosses
    /// the wrap. `None` before any value, for a step back of half a lap or
    /// more, or for one past the clock's start (the first lap's zero).
    pub fn peek_back(&self, pts33: u64) -> Option<u64> {
        const MASK: u64 = (1u64 << 33) - 1;
        const HALF: u64 = 1u64 << 32;
        let last = self.last?;
        let back = last.wrapping_sub(pts33 & MASK) & MASK;
        if back >= HALF {
            return None;
        }
        (self.base_unwrapped + last).checked_sub(back)
    }

    /// Step the clock back to `pts33` ([`Self::peek_back`]), so the next
    /// value unwraps from there. [`Self::unwrap`] counts a wrap only going
    /// forwards: a step back across the wrap, unwrapped by it, came out a
    /// whole lap ahead. Returns where `pts33` landed, or `None` (the clock
    /// left as it was) where `peek_back` has no place for it.
    pub fn rewind(&mut self, pts33: u64) -> Option<u64> {
        let at = self.peek_back(pts33)?;
        let pts = pts33 & ((1u64 << 33) - 1);
        self.last = Some(pts);
        self.base_unwrapped = at - pts;
        Some(at)
    }
}

impl Default for PtsUnwrap {
    fn default() -> Self {
        Self::new()
    }
}

/// The 33-bit clock unwrapped to the lap nearest the last value — for video
/// presentation times.
///
/// [`PtsUnwrap`] counts a wrap only on a step *forward* across it, which is
/// right for a clock that only moves forward. Video presentation times do
/// not: they swing back by the reorder depth, and a B-picture presenting just
/// before the wrap, decoded after a P-picture presenting just past it, was
/// taken a whole lap (26.5 hours) ahead. This takes either direction across
/// the wrap. It unwraps the presentation time rather than the decode time so
/// that video starts on the lap the audio's [`PtsUnwrap`] starts on: a first
/// picture presenting just past the wrap decodes just before it, and its
/// decode time, unwrapped first, put the whole video track a lap ahead of the
/// audio in every muxed fragment.
pub struct NearestLapUnwrap {
    last: Option<u64>,
}

impl NearestLapUnwrap {
    pub fn new() -> Self {
        Self { last: None }
    }

    pub fn unwrap(&mut self, ts33: u64) -> u64 {
        const LAP: i64 = 1 << 33;
        let ts = ts33 & (LAP as u64 - 1);
        let out = match self.last {
            None => ts,
            Some(last) => {
                // The step from the last value's place on the lap, taken the
                // short way round: within ±half a lap.
                let mut step = ts as i64 - (last as i64).rem_euclid(LAP);
                if step >= LAP / 2 {
                    step -= LAP;
                } else if step < -LAP / 2 {
                    step += LAP;
                }
                match u64::try_from(last as i64 + step) {
                    Ok(v) => v,
                    // Back past zero, with no lap before it to land on. A
                    // reorder's reach — a leading picture presenting before
                    // the first one — is held at zero; anything further is a
                    // jump, taken on the first lap as `PtsUnwrap` takes it.
                    Err(_) if -step <= REORDER_SLACK_90K as i64 => 0,
                    Err(_) => ts,
                }
            }
        };
        self.last = Some(out);
        out
    }
}

impl Default for NearestLapUnwrap {
    fn default() -> Self {
        Self::new()
    }
}

/// The largest composition offset (PTS − DTS, 90 kHz) a video sample may
/// carry: two seconds, far past any reorder an encoder uses (a few frames)
/// and well short of anything a broken or wrapped DTS would produce. The
/// demuxer's caller takes no larger offset from a source; [`VideoSegmenter::push`]
/// clamps to it besides, and sizes its reorder tolerance from it.
pub const MAX_COMPOSITION_OFFSET_90K: u64 = 2 * 90_000;

/// How far a timestamp may step back within one stream before it is taken
/// for a restart: the largest presentation swing a reorder can cause, plus a
/// second for a broken stamp. A random-access point stepping back by less is
/// a seam ([`VideoSegmenter::push`]), and a re-encoder drops a decoded
/// picture stepping back by less before its encoder
/// (`encode::VideoReencoder`).
pub(super) const REORDER_SLACK_90K: u64 = MAX_COMPOSITION_OFFSET_90K + 90_000;

/// How long (decode time) an open passthrough segment runs with no
/// random-access point to close on before it is closed regardless
/// ([`VideoSegmenter::cap_open_segments`], edge#212): six times x264's
/// default GOP (250 frames, 10 s at 25 fps), so a 250-frame GOP is cut only
/// below about 4.2 fps; and past the
/// 30 s that `random_access::threshold` reaches at most, so the
/// `cmaf_no_random_access` Warning always comes first.
pub(super) const OPEN_SEGMENT_CAP_90K: u64 = 60 * 90_000;

/// How much an open passthrough segment holds before it is closed regardless
/// (see [`OPEN_SEGMENT_CAP_90K`]), each sample charged its length-prefixed
/// bytes and [`SAMPLE_OVERHEAD_BYTES`]. A random-access point cuts early
/// where the next GOP, if it is like the last, would not fit
/// ([`VideoSegmenter::push`]), so a source with random-access points
/// reaches it only with a GOP bigger than this.
pub(super) const OPEN_SEGMENT_CAP_BYTES: u64 = 48 << 20;

/// How much further than [`OPEN_SEGMENT_CAP_BYTES`] an open segment may grow
/// while the cap looks for a picture to close it cleanly at. With it, a
/// capped segment's video is at most 56 MiB, and its muxed fragment — with
/// up to [`OPEN_SEGMENT_MAX_RUN_90K`] and a segment of AAC (2.5 MB at 320
/// kbit/s) and its `moof` — stays under the 64 MiB a bilbycast-relay origin
/// takes in one object (`MAX_OBJECT_BYTES`, bilbycast-relay
/// `src/distribution/origin.rs`; another repository, so nothing checks the
/// two agree).
const OPEN_SEGMENT_CUT_SLACK_BYTES: u64 = 8 << 20;

/// The longest an open passthrough segment runs: [`OPEN_SEGMENT_CAP_90K`],
/// and [`MAX_COMPOSITION_OFFSET_90K`] past it looking for a clean picture to
/// close it at — one presenting after every picture in the segment, so that
/// on a source with B-frames the closed segment presents with no hole —
/// past which the cut is made whatever the picture.
pub(super) const OPEN_SEGMENT_MAX_RUN_90K: u64 = OPEN_SEGMENT_CAP_90K + MAX_COMPOSITION_OFFSET_90K;

/// What one queued sample costs besides its bytes, charged against
/// [`OPEN_SEGMENT_CAP_BYTES`] so the cap bounds memory however small the
/// access units are.
const SAMPLE_OVERHEAD_BYTES: u64 = 64;

/// What a sample of `nalus` is charged against [`OPEN_SEGMENT_CAP_BYTES`]:
/// its length-prefixed NAL units, and [`SAMPLE_OVERHEAD_BYTES`].
fn sample_cost(nalus: &[Vec<u8>]) -> u64 {
    nalus.iter().map(|n| n.len() as u64 + 4).sum::<u64>() + SAMPLE_OVERHEAD_BYTES
}

/// The newer of `newest` and `now`, the newest timestamp of a stream so
/// far: one behind it by [`REORDER_SLACK_90K`] or more is a source
/// restarting below its old timeline, and is followed.
fn newest_of(newest: Option<u64>, now: u64) -> u64 {
    match newest {
        Some(n) if now + REORDER_SLACK_90K >= n => n.max(now),
        _ => now,
    }
}

/// The frame step learned from the source's own stamps is believed between
/// these (200 fps to 5 fps); outside them it is a gap, a splice or a restart,
/// and an unstamped picture placed by it would land seconds away. So too the
/// spacing of pictures placed between two stamps
/// ([`VideoSegmenter::push`]), and the frame the output's timeline places
/// them by, judging the stamp after them (`timeline::CmafTimeline::map`).
pub(super) const PLAUSIBLE_FRAME_STEP_90K: std::ops::RangeInclusive<u64> = 450..=18_000;

/// Where an unstamped picture goes before the source has shown a frame step:
/// one frame at 29.97 fps. Only for now: the source's next stamp places it
/// again, between the stamps either side of it ([`VideoSegmenter::push`]).
/// The output's timeline places such pictures alike
/// (`timeline::CmafTimeline::map`).
pub(super) const NOMINAL_FRAME_STEP_90K: u64 = 3_003;

/// One completed media segment to upload.
pub struct CompletedSegment {
    pub sequence_number: u64,
    pub duration_90k: u64,
    pub bytes: Vec<u8>,
    pub kind: SegmentKind,
    /// 90 kHz DTS of the first sample in the segment.
    pub base_dts_90k: u64,
    /// 90 kHz PTS of the first sample in the segment — how the flow clock
    /// recognises the segment across renditions. The date itself is taken
    /// from `base_dts_90k`, where a player anchors it (a fragment's `tfdt`);
    /// but with B-frames the first sample decodes a frame or two before it
    /// presents, so the decode time is not the number the all-intra proxy
    /// has for the same picture, and the presentation time is.
    pub base_pts_90k: u64,
    /// Which init this segment's samples decode against — see
    /// [`VideoSegmenter::generation`]. Stamped by the segmenter at the cut,
    /// not read off the output's state by the caller, because the segment
    /// that closes *at* a parameter-set change is the last of the old
    /// generation while the state, by the time the row is written, may
    /// already describe the new one.
    pub generation: u32,
    /// True for the first segment cut after the parameter sets changed. It
    /// is a decode discontinuity whatever the clock says, and the row that
    /// lists it has to say so.
    pub first_of_generation: bool,
    /// True for the segment a random-access point opened after a [`Gap`]:
    /// the open-segment cap closed the one before it and video was dropped
    /// until then ([`VideoSegmenter::cap_open_segments`]), or the source
    /// restarted below its old timeline ([`Restart`]). Its media does not
    /// follow on from the last segment's, and the row that lists it has to
    /// say so.
    pub after_gap: bool,
    /// The codec the samples were filtered and must be encrypted under —
    /// the track's at the cut, which a rotation applied by the same push
    /// has already replaced by the time the caller looks.
    pub codec: VideoCodec,
    /// 90 kHz DTS of the first sample still queued at the cut. The segment
    /// base on the plain path; on the low-latency path, where chunks have
    /// been drained as they filled, the start of the tail that closes the
    /// segment.
    pub first_pending_dts_90k: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentKind {
    Video,
    Audio,
    /// One fragment carrying both the video and the audio track, which is
    /// what a browser wants: a single MSE SourceBuffer, one timeline, no
    /// second playlist to keep aligned. Named like a video segment because
    /// it *is* the media segment the playlist lists.
    Muxed,
}

// ────────────────────────────────────────────────────────────────────────
//  Video segmenter (passthrough)
// ────────────────────────────────────────────────────────────────────────

pub struct VideoSegmenter {
    pub track: VideoTrack,
    target_duration_90k: u64,
    pts_unwrap: NearestLapUnwrap,
    samples: Vec<PendingVideoSample>,
    segment_base_dts: Option<u64>,
    /// The presentation time of the open segment's first sample.
    segment_base_pts: Option<u64>,
    next_seq: u64,
    /// How many times the parameter sets have changed under this stream,
    /// counting from whatever the restored window said. Zero is the ordinary
    /// life of a stream: one `init.mp4`, never renamed.
    generation: u32,
    /// A track to swap in at the next IDR. The source's SPS/PPS changed, so
    /// everything from that IDR on decodes against different parameter sets;
    /// the swap waits for the IDR because that is where the new sets take
    /// effect, and the segment open at that moment is cut first so no segment
    /// ever carries samples from both sides of the change.
    pending_track: Option<VideoTrack>,
    /// Set at the swap, carried onto the next segment to close.
    open_first_of_generation: bool,
    /// The newest presentation timestamp pushed, whether or not a segment is
    /// open — where the picture is (see [`Self::newest_pts_90k`]).
    newest_pts: Option<u64>,
    /// The decode time of the last sample pushed: where a picture whose PES
    /// carried no timestamp goes, a frame on.
    last_decode: Option<u64>,
    /// The last decode time the source stamped that moved its own forward,
    /// and the access units since: what the next such stamp learns the
    /// frame step from ([`Self::push`]). `None` after a wait, a seam or a
    /// restart, whose step from the last stamp spans what was dropped, or
    /// another source's or timeline's.
    stamp_anchor: Option<StampAnchor>,
    /// The newest decode and presentation times the source stamped itself:
    /// of pictures whose PES carried a timestamp, as it carried them, before
    /// any hold. A seam is judged against these ([`Self::seam_step`]), not
    /// against a picture placed without one, which is only where the
    /// segmenter guessed it to be: before a frame step has been learned it
    /// is placed the nominal frame on, ahead of a faster source's own frames
    /// (a 50 fps source stamping every third picture), and where a placed
    /// picture can no longer be placed again — drained as a low-latency
    /// part — and the source's frame rate has changed, at the learned step,
    /// which may run ahead of the source too. Judged against such pictures,
    /// the source's next random-access point would step back at every GOP
    /// and the source's own pictures be dropped as overlap.
    stamped_decode: Option<u64>,
    stamped_pts: Option<u64>,
    /// One frame of the source, learned from its own stamps: the span
    /// between two stamped decode times over the pictures it covers, so a
    /// source stamping one picture in a few, or only its random-access
    /// points, teaches it as one stamping every picture does — never from a
    /// placed or held decode time, which would teach it what it placed.
    /// Forgotten where a stream discontinuity's wait ends and at a restart,
    /// which may bring another frame rate.
    frame_step: Option<u64>,
    /// Set while every access unit is dropped until a random-access point
    /// ([`Self::await_random_access`], or a seam whose overlap reaches
    /// media already released — see [`Self::push`]).
    awaiting: Option<RandomAccessWait>,
    /// How far (90 kHz decode time) past the random-access point a seam
    /// dropped its wait runs before the first access unit past the media
    /// the seam left ends it, a random-access point or not:
    /// [`super::random_access::threshold`] of the segment duration.
    seam_wait_limit_90k: u64,
    /// The leading pictures of the random-access point the last wait or
    /// seam ended on, dropped too.
    leading: LeadingPictures,
    /// The newest presentation time among the samples that have left the
    /// queue — cut into a segment, or drained as a low-latency part — which
    /// a seam can no longer take back. Drained parts are published as they
    /// go, and the pictures still queued may present before them.
    released_pts: Option<u64>,
    /// The open segment is closed at [`OPEN_SEGMENT_CAP_90K`] or
    /// [`OPEN_SEGMENT_CAP_BYTES`] ([`Self::cap_open_segments`]).
    cap: bool,
    /// What the open segment's samples are charged against
    /// [`OPEN_SEGMENT_CAP_BYTES`] ([`sample_cost`]) — every one pushed into
    /// it, those drained as low-latency parts included, which are in the
    /// object the segment's PUT is writing all the same.
    open_bytes: u64,
    /// The part of `open_bytes` from the last random-access point on: at
    /// the next one, the GOP just ended.
    gop_bytes: u64,
    /// Set when the random-access point that opens the segment follows a
    /// [`Gap`] — it ended a wait the cap or a restart armed, or a restart
    /// closed the segment before it — carried onto it as
    /// `open_first_of_generation` is.
    open_after_gap: bool,
    /// Where the last segment to close ended (90 kHz decode time).
    last_closed_end_dts: Option<u64>,
}

/// A wait for a random-access point (see [`VideoSegmenter::await_random_access`]).
#[derive(Default)]
struct RandomAccessWait {
    /// The access units it has dropped.
    dropped: u32,
    /// A stream discontinuity armed it: the segment is cut where it ends.
    discontinuity: bool,
    /// A seam armed it, or met it: the decode and presentation times (90
    /// kHz) of the media already queued or released, which the random-access
    /// point that ends it must lie past.
    past: Option<(u64, u64)>,
    /// A seam armed it, or met it: the decode time (90 kHz) of the
    /// random-access point it dropped, from which its limit runs.
    seam_dts: Option<u64>,
    /// The open-segment cap armed it, or a restart met it: the segment was
    /// closed with no random-access point to close on, and the one the point
    /// that ends this wait opens follows a gap.
    gap: Option<Gap>,
}

/// The last stamp that moved the source's own decode time forward, and the
/// access units taken since (see [`VideoSegmenter::push`]).
#[derive(Clone, Copy)]
struct StampAnchor {
    /// Its decode time as the source stamped it, before any hold.
    own: u64,
    /// The access units after it: placed without a timestamp, stamped at or
    /// behind it, or dropped as a leading picture.
    since: u32,
}

impl RandomAccessWait {
    /// Whether a random-access point decoding at `dts` and presenting at
    /// `pts` ends the wait: past the media a seam left, if one did. One
    /// further back than [`REORDER_SLACK_90K`] is a source restarting below
    /// its old timeline, which the segmenter follows; no point of it would
    /// ever come past.
    fn ends_at(&self, dts: u64, pts: u64) -> bool {
        self.past.is_none_or(|(d, p)| (dts > d && pts > p) || dts + REORDER_SLACK_90K <= d)
    }

    /// Whether an access unit that is not a random-access point, decoding
    /// at `dts` and presenting at `pts`, ends a seam's wait all the same, and
    /// how: past the media the seam left, an H.264 gradual-refresh recovery
    /// point (`gradual_refresh`, asked only then), or any access unit once
    /// the wait has run `limit_90k` of decode time past the point the seam
    /// dropped. A source may send no random-access point after the one the
    /// seam dropped — an intra-refresh encoder restarted behind the picture
    /// published, sending nothing but gradual refresh after its one IDR —
    /// and waited on for one alone its video stopped for good. Never a wait
    /// a stream discontinuity armed or met: a segment is cut where that one
    /// ends, so it ends on a random-access point alone. Nor one after a
    /// [`Gap`] — the open-segment cap's, or a restart's — which a segment
    /// opens where it ends. The cap's bounds what an output holds of a
    /// source sending no random-access point: given way to, an
    /// intra-refresh source's segments would run to the cap one after
    /// another, each opening on a picture no decoder can start on, where
    /// waited on it publishes nothing after its first (edge#212).
    fn gives_way_at(
        &self,
        dts: u64,
        pts: u64,
        limit_90k: u64,
        gradual_refresh: impl FnOnce() -> bool,
    ) -> Option<WaitEnd> {
        if self.discontinuity || self.gap.is_some() {
            return None;
        }
        let (Some((d, p)), Some(since)) = (self.past, self.seam_dts) else {
            return None;
        };
        if dts <= d || pts <= p {
            return None;
        }
        if gradual_refresh() {
            Some(WaitEnd::GradualRefresh)
        } else {
            (dts >= since.saturating_add(limit_90k)).then_some(WaitEnd::Limit)
        }
    }
}

/// How a wait for a random-access point ended (see [`PushOutcome::waited`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Waited {
    /// The access units the wait dropped.
    pub access_units: u32,
    /// A stream discontinuity armed it ([`VideoSegmenter::await_random_access`]),
    /// and the segment was cut here; else a seam's overlap reached media
    /// already released, and the new source joins it here.
    pub discontinuity: bool,
    /// The open-segment cap armed it ([`VideoSegmenter::cap_open_segments`]),
    /// or a restart armed it or closed the segment it held open
    /// ([`Restart`]): the segment opening here follows that gap.
    pub gap: Option<Gap>,
    /// What the access unit that ended it was.
    pub ended_on: WaitEnd,
}

/// Why a segment closed with no random-access point to close on, the video
/// dropped until one opens the next after the gap
/// ([`CompletedSegment::after_gap`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gap {
    /// The open-segment cap ([`VideoSegmenter::cap_open_segments`]).
    Cap,
    /// The source restarted below its old timeline ([`Restart`]).
    Restart,
}

/// A stamped access unit [`REORDER_SLACK_90K`] or more behind the last
/// decode time: the source restarting below its old timeline (see
/// [`VideoSegmenter::push`]). The times are on the segmenter's unwrapped
/// clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Restart {
    /// How far it stepped back, behind the last decode time.
    pub step_90k: u64,
    /// Its decode time.
    pub dts_90k: u64,
    /// The decode time of the access unit pushed before it.
    pub last_dts_90k: u64,
}

/// What ended a wait for a random-access point (see [`Waited`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitEnd {
    /// A random-access point: past the media a seam left, if one did.
    RandomAccess,
    /// A seam's wait alone: an H.264 gradual-refresh recovery point past the
    /// media the seam left. The source's pictures come right within its
    /// refresh period, decoded until then against references the wait
    /// dropped.
    GradualRefresh,
    /// A seam's wait alone: no random-access point came past the media the
    /// seam left within the limit, and the first access unit past it ends
    /// the wait. The source's pictures may be wrong until it refreshes them.
    Limit,
}

/// A random-access point whose decode or presentation time stepped back:
/// a seam, where the new source wins (see [`VideoSegmenter::push`]). The
/// times are on the segmenter's unwrapped clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seam {
    /// How far it stepped back: behind the newest decode time or the newest
    /// presentation time the source stamped, whichever is further.
    pub step_90k: u64,
    /// Its decode and presentation times.
    pub dts_90k: u64,
    pub pts_90k: u64,
    /// The decode time of the access unit pushed before it.
    pub last_dts_90k: u64,
    pub resolved: SeamResolved,
}

/// What a [`Seam`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeamResolved {
    /// The outgoing source's queued pictures from the first one decoding or
    /// presenting at or after the random-access point were dropped — and any
    /// before them left under a quarter of a frame before the point — and
    /// the point taken.
    Trimmed { pictures: usize },
    /// The overlap reaches media already released, or the quarter-frame
    /// rule would drop the first queued picture: the point was dropped, and
    /// every access unit after it is until a random-access point past what
    /// was queued (or, a source sending none, until another picture past it
    /// ends the wait: see [`WaitEnd`]).
    Gated,
}

struct PendingVideoSample {
    dts: u64,
    pts: u64,
    nalus: Vec<Vec<u8>>,
    is_sync: bool,
    /// Its PES carried no timestamp: placed a frame after the sample before
    /// it, until the source's next stamp places it again between the two
    /// ([`VideoSegmenter::push`]).
    placed: bool,
}

/// What changed when a frame was pushed.
#[derive(Default)]
pub struct PushOutcome {
    /// Set if a previously-open video segment closed because of this
    /// frame's IDR (and the previous segment had reached the duration
    /// target, or a track rotation forced the cut) — or, with
    /// `new_segment_started` false, because the open segment reached its
    /// cap with no random-access point to close on, which drops this frame
    /// and every one after it until one ([`Self::closed_at_cap`]), or
    /// because the source restarted below its old timeline ([`Self::restart`]).
    /// The bytes inside are the *video-only* fMP4 segment; callers that want
    /// a muxed segment should drain the audio buffer concurrently.
    pub completed_video: Option<CompletedSegment>,
    /// True iff this frame opened a new segment. Callers use this to
    /// signal the audio segmenter to flush its buffered frames into
    /// the same segment number.
    pub new_segment_started: bool,
    /// CENC: the raw `Sample` list that built `completed_video`. The
    /// caller can re-mux it with encryption applied. `None` when no
    /// segment closed.
    pub completed_video_samples: Option<(u64, u64, Vec<Sample>)>,
    /// Set when this access unit ended a wait for a random-access point
    /// ([`VideoSegmenter::await_random_access`], or a seam's): how many
    /// access units the wait dropped, and what armed it.
    pub waited: Option<Waited>,
    /// Set when this access unit was a random-access point stepping back: a
    /// seam, and what it did.
    pub seam: Option<Seam>,
    /// Set when this access unit was stamped [`REORDER_SLACK_90K`] or more
    /// behind the last decode time: the source restarted below its old
    /// timeline. The open segment, if one was, closed where its own
    /// pictures end (`completed_video`), and the segment the next
    /// random-access point opens — this one, if it is one — follows a gap.
    pub restart: Option<Restart>,
}

impl PushOutcome {
    /// The open segment closed at the cap ([`VideoSegmenter::cap_open_segments`]):
    /// a segment closed and none opened, which otherwise only a restart on
    /// a picture that is no random-access point does — a random-access
    /// point that closes one opens the next.
    pub fn closed_at_cap(&self) -> bool {
        self.completed_video.is_some() && !self.new_segment_started && self.restart.is_none()
    }
}

impl VideoSegmenter {
    /// Continue an existing stream's numbering.
    ///
    /// A restart appends to an origin that already holds this stream's
    /// segments. Starting again at zero overwrites them from `seg-00000`
    /// onward, which is how a restart used to destroy the DVR history it was
    /// publishing into.
    pub fn new_from_seq(track: VideoTrack, target_duration_secs: f64, next_seq: u64) -> Self {
        let mut s = Self::new(track, target_duration_secs);
        s.next_seq = next_seq;
        s
    }

    pub fn new(track: VideoTrack, target_duration_secs: f64) -> Self {
        let target_duration_90k = (target_duration_secs * 90_000.0) as u64;
        Self {
            track,
            target_duration_90k,
            pts_unwrap: NearestLapUnwrap::new(),
            samples: Vec::new(),
            segment_base_dts: None,
            segment_base_pts: None,
            next_seq: 0,
            generation: 0,
            pending_track: None,
            open_first_of_generation: false,
            newest_pts: None,
            last_decode: None,
            stamp_anchor: None,
            stamped_decode: None,
            stamped_pts: None,
            frame_step: None,
            awaiting: None,
            seam_wait_limit_90k: (super::random_access::threshold(target_duration_secs)
                .as_secs_f64()
                * 90_000.0) as u64,
            leading: LeadingPictures::default(),
            released_pts: None,
            cap: false,
            open_bytes: 0,
            gop_bytes: 0,
            open_after_gap: false,
            last_closed_end_dts: None,
        }
    }

    /// Bound the open segment (edge#212): one that runs
    /// [`OPEN_SEGMENT_CAP_90K`] of decode time, or holds
    /// [`OPEN_SEGMENT_CAP_BYTES`], with no random-access point to close on
    /// is closed at the first picture from there that presents after every
    /// picture in it (or, finding none, [`OPEN_SEGMENT_MAX_RUN_90K`] or
    /// [`OPEN_SEGMENT_CUT_SLACK_BYTES`] further on, at whatever picture is
    /// there), and every access unit from that picture on is dropped until a
    /// random-access point, which opens the next segment after the gap
    /// ([`CompletedSegment::after_gap`]) and has its leading pictures dropped
    /// ([`LeadingPictures`]: they reference pictures the gap dropped). Every
    /// segment still opens on a random-access point. The wait gives way to
    /// nothing else — neither a gradual-refresh recovery point nor a limit,
    /// as a seam's does — so a source sending no random-access point (an
    /// intra-refresh encoder caught at its one IDR) publishes its first
    /// segment and nothing after it, and holds nothing meanwhile. Before
    /// the cap, such a source's segment grew at the source's bitrate for as
    /// long as it ran, unpublished; a low-latency one's parts were listed
    /// without end. A segment held open while a wait for a random-access
    /// point drops access units — after an input switch, or a seam's while a
    /// parameter-set change waits — is closed at [`OPEN_SEGMENT_CAP_90K`]
    /// past its start too, and the segment after that wait follows a gap.
    ///
    /// For passthrough only: a `video_encode` output's encoder sends a
    /// random-access point every `gop_size` frames, which the operator set.
    pub fn cap_open_segments(&mut self) {
        self.cap = true;
    }

    /// Whether the segment open now follows a gap the cap left — see
    /// [`CompletedSegment::after_gap`], which the low-latency path needs
    /// before the segment closes, as with
    /// [`Self::open_segment_first_of_generation`].
    pub fn open_segment_after_gap(&self) -> bool {
        self.open_after_gap
    }

    /// Where (90 kHz decode time) the last segment to close ended: the
    /// random-access point that cut it, or, at the cap, the first picture
    /// the cap dropped.
    pub fn closed_segment_end_dts_90k(&self) -> Option<u64> {
        self.last_closed_end_dts
    }

    /// The init generation the segments being cut now belong to.
    pub fn generation(&self) -> u32 {
        self.generation
    }

    /// Continue an existing stream's generation, as `new_from_seq` continues
    /// its numbering: a restart that finds rows naming `init-3.mp4` must not
    /// publish `init.mp4` over the object those rows decode against.
    pub fn set_generation(&mut self, generation: u32) {
        self.generation = generation;
    }

    /// Open a new generation without a track change. The restart path uses
    /// it when this run's init turns out not to describe the window it
    /// restored: rather than overwrite the previous run's init under rows
    /// that decode against it, this run publishes its own under a new name.
    ///
    /// The open segment is not marked first-of-generation: the join this
    /// bump makes is between the restored rows and this run's first row,
    /// which the restore's own discontinuity already tags, and the segment
    /// open now is continuous with whatever own rows precede it.
    pub fn bump_generation(&mut self) {
        self.generation = self.generation.saturating_add(1);
    }

    /// 90 kHz presentation timestamp of the newest sample pushed, if any —
    /// where the picture is, for a track that has to keep up with it.
    /// Monotonic but for a seam ([`Self::push`]), where it falls back to the
    /// newest picture kept, and then to the random-access point taken, and a
    /// restart, where it is the restarted picture's. A picture placed
    /// without a timestamp moves it only once the source's frame is known:
    /// before that it is placed a nominal frame on, ahead of a faster
    /// source's own frames, until the next stamp places it again. Its
    /// readers take a lower position as less to fill: the silence laid to
    /// the picture, and the picture's lead over the audio, which is the
    /// largest measured.
    pub fn newest_pts_90k(&self) -> Option<u64> {
        self.newest_pts
    }

    /// The source's parameter sets changed. Swap the track in at the next
    /// IDR, cutting whatever segment is open first.
    ///
    /// Nothing changes until that IDR: the samples already queued were coded
    /// against the track in force and stay with it.
    ///
    /// The IDR it was asked for at need not be the one it is applied at:
    /// [`Self::push`] drops a random-access point a wait or a seam's gate
    /// holds back, and the rotation waits on for the next. A later call
    /// replaces the track waiting, and [`Self::cancel_rotation`] withdraws
    /// it — the caller's, which compares the sets each random-access point
    /// brings, so the track swapped in is the one that point decodes
    /// against, not the one a point dropped before it — another source's,
    /// across a stream discontinuity.
    pub fn rotate_track(&mut self, track: VideoTrack) {
        self.pending_track = Some(track);
    }

    /// True while a rotation is waiting for its IDR.
    pub fn rotation_pending(&self) -> bool {
        self.pending_track.is_some()
    }

    /// The track a rotation is waiting to swap in ([`Self::rotate_track`]).
    pub fn pending_track(&self) -> Option<&VideoTrack> {
        self.pending_track.as_ref()
    }

    /// Withdraw a rotation still waiting for its IDR
    /// ([`Self::rotate_track`]): the sets the source now sends are the
    /// track's own again.
    pub fn cancel_rotation(&mut self) {
        self.pending_track = None;
    }

    /// Drop every access unit from here until a random-access point that
    /// carries a presentation time of its own; cut the open segment there,
    /// whatever its length and whether or not the parameter sets changed,
    /// and drop that point's leading pictures ([`LeadingPictures`]).
    ///
    /// An input switch arms it (`DemuxedFrame::Discontinuity`, edge#212):
    /// what the new source sends before its first random-access point
    /// references pictures it sent before the switch, which this output
    /// never had, and appended to the segment the old source opened it
    /// decoded against the old source's pictures — garbage until the next
    /// random-access point. The caller takes a random-access point only once
    /// the new source's parameter sets are complete, so the wait does not
    /// end on one no decoder could start on.
    ///
    /// A dropped access unit leaves the segmenter as it was: nothing is
    /// queued, and the decode and presentation times, the learned frame step
    /// and a pending track rotation wait for the access unit that ends the
    /// wait, which forgets the frame step: the new source's is learned from
    /// its own stamps. The segment open meanwhile stays open, until the wait ends or,
    /// on a capped segmenter, the access units dropped run
    /// [`OPEN_SEGMENT_CAP_90K`] past its start ([`Self::cap_open_segments`]);
    /// on the low-latency path it publishes no part until then. A rotation waiting can be
    /// the old source's — asked for at a random-access point the segmenter
    /// dropped before the switch — until the caller compares the sets of the
    /// next random-access point and replaces or withdraws it
    /// ([`Self::rotate_track`]).
    ///
    /// A seam's wait ([`Self::push`]) running at the discontinuity carries
    /// on as this one, its random-access point still to come past the media
    /// the seam left, and the segment cut there.
    pub fn await_random_access(&mut self) {
        self.awaiting.get_or_insert_with(RandomAccessWait::default).discontinuity = true;
    }

    /// True while access units are dropped until a random-access point:
    /// after [`Self::await_random_access`], or a seam whose overlap reached
    /// media already released ([`Self::push`]).
    pub fn awaiting_random_access(&self) -> bool {
        self.awaiting.is_some()
    }

    /// True while the wait running is a seam's, or one a seam met
    /// ([`Self::push`]): the random-access points it drops are the source's
    /// own, dropped only until one lies past the media the seam left — not a
    /// source without random access.
    pub fn awaiting_past_a_seam(&self) -> bool {
        self.awaiting.as_ref().is_some_and(|w| w.past.is_some())
    }

    /// True while the wait running is a seam's alone, which gives way past
    /// the media the seam left to an H.264 gradual-refresh recovery point,
    /// or to any picture once the seam's limit has run
    /// (`RandomAccessWait::gives_way_at`) — not one a stream discontinuity
    /// or a gap armed, nor while a rotation waits.
    pub fn awaiting_past_a_seam_alone(&self) -> bool {
        self.pending_track.is_none()
            && self
                .awaiting
                .as_ref()
                .is_some_and(|w| w.past.is_some() && !w.discontinuity && w.gap.is_none())
    }

    /// Whether the segment open now is the first of its generation — the
    /// low-latency path advertises a segment before it closes, so it needs
    /// the answer `CompletedSegment` will carry before that exists.
    pub fn open_segment_first_of_generation(&self) -> bool {
        self.open_first_of_generation
    }

    /// Push one access unit, in decode order. Returns `PushOutcome`
    /// describing any segment that closed and whether a new segment started.
    ///
    /// `pts90k` is the picture's presentation time on the 33-bit clock and
    /// `composition_offset_90k` how far it presents after it decodes
    /// (PTS − DTS: 0 without B-frames). Samples are written at their decode
    /// time with that offset, which is what a source with B-frames needs: at
    /// DTS = PTS, as before edge#156, its samples stepped back in decode
    /// order and every reordered picture decoded as an error. A picture whose
    /// PES carried no timestamp (`None`) is placed one frame after the last,
    /// presenting as it decodes; before any timestamp has been seen it is
    /// dropped, there being nowhere to put it.
    ///
    /// **A source stamping one picture in a few is published on its own
    /// frames** (edge#212). The frame is learned from the span between two
    /// stamps over the pictures it covers (`StampAnchor`) — every third
    /// picture at 50 fps, every second at 59.94, or only the random-access
    /// points — and each stamp places the pictures placed since the last
    /// sample queued with a timestamp again, evenly between the two, where
    /// that spacing is a plausible frame ([`PLAUSIBLE_FRAME_STEP_90K`]): a
    /// placement stands only until the next stamp, so the nominal frame a
    /// source's first pictures are placed by costs nothing, nor, on the plain
    /// path, a learned one the source has since left — on the low-latency
    /// path a placed picture already sent as a part stays where it went, and
    /// the next stamp is held past it. Before the frame is known, a low-latency
    /// part takes no placed picture, nor the one before it
    /// ([`Self::take_pending_chunk`]), and the picture's position
    /// ([`Self::newest_pts_90k`]) does not move with one. The frame used to be
    /// learned from two consecutive stamps alone, which such a source never
    /// sends: placed 3 003 ticks apart, its pictures ran ahead of a faster
    /// source's own, each stamp was held a tick past them, and the drift grew
    /// a GOP at a time until a stamp landed three seconds behind and was
    /// taken for a restart; behind a slower source's, the picture before each
    /// stamp ran on to it.
    ///
    /// `is_keyframe` is the access unit's random-access flag, which the
    /// segmenter calls an IDR throughout: passthrough also sets it on an H.264
    /// recovery point of count 0, an open-GOP I picture like an HEVC CRA,
    /// whose leading pictures follow it into its segment (edge#212) — except
    /// after a wait for a random-access point ([`Self::await_random_access`]),
    /// which drops them.
    ///
    /// **A random-access point stepping back is a seam, and the new source
    /// wins** (edge#212). Its decode time at or behind the newest the source
    /// stamped, or its presentation time at or behind the newest it
    /// stamped, by less than [`REORDER_SLACK_90K`] (a picture placed without
    /// a timestamp does not count, see [`Self::seam_step`]; one that far
    /// behind the last decode time is a restart, below): an input switch
    /// to a source whose video lead is shorter, a splice or loop stepping
    /// back, landing within the output timeline's own window
    /// (`timeline::CmafTimeline` keeps a video step back of up to 1 s behind
    /// the pictures before it — placed ones counted as here — on its
    /// offset, and takes a longer one as a jump, which reaches here
    /// continuous). Pictures overlap there, and only one source's can be
    /// published: the queued pictures of the outgoing one from the first
    /// decoding or presenting at or after the point are dropped (a
    /// decode-order tail, so every picture kept keeps its references), and
    /// with them any kept picture left under a quarter of a frame before the
    /// point; the point is taken at its own times, and its leading pictures
    /// are dropped ([`LeadingPictures`]: they reference, or present among,
    /// the outgoing source's). No timestamp moves, so the audio and every
    /// other rendition stay where the output timeline put them. When the
    /// overlap reaches media already released — the first queued picture
    /// (the segment's first, or the first not drained as a part), or a
    /// drained part's presentation — nothing is dropped from the queue: the
    /// point is, and every access unit after it until a
    /// random-access point past what is queued, the outgoing source's last
    /// picture held meanwhile (a wait as [`Self::await_random_access`]'s,
    /// without its cut). A source may send none past it — an intra-refresh
    /// encoder restarted behind the picture published, whose only IDR is the
    /// one dropped — so that wait also ends, appending with no cut, on an
    /// H.264 gradual-refresh recovery point past what is queued, or on the
    /// first access unit past it once the source's decode time has run
    /// [`super::random_access::threshold`] of the segment duration past the
    /// point dropped ([`WaitEnd`]); not while a parameter-set change waits
    /// for a random-access point, which no other picture can open. Its
    /// pictures may be wrong until the source refreshes them; waited on for
    /// a random-access point alone, its video stopped for good. Until
    /// edge#212 the point and every picture after it were held a tick past
    /// the last decode time, presenting there, until the source's own decode
    /// times climbed past it: runs of 1-tick samples, presentation stepping
    /// back, `non monotonically increasing dts`. A picture that is not a
    /// random-access point stepping back — a lone broken stamp — is still
    /// held a tick on, and so is a random-access point stepping back behind
    /// placed pictures alone.
    ///
    /// **A stamp [`REORDER_SLACK_90K`] or more behind the last decode time is
    /// a restart** ([`PushOutcome::restart`]): the source restarting below
    /// its old timeline. The open segment closes where its own pictures end,
    /// its last running a frame ([`Self::frame_for_remainder`]); on the
    /// low-latency path the tail its parts left. The old timeline is
    /// forgotten — decode times, the source's stamps, the frame, what was
    /// released — and the segment the next random-access point opens follows
    /// a gap ([`CompletedSegment::after_gap`]): the restart itself if it is
    /// one, its leading pictures dropped; else the access unit and every one
    /// after it are dropped until one, as after the cap ([`Gap::Restart`]).
    /// So too in a wait that drops what comes: the segment it holds open
    /// closes the same way, and the random-access point that ends it opens
    /// the next after the gap. With no segment open nothing closes, and none
    /// follows a gap. The restarted picture used to go into the open segment
    /// behind the last, whose sample ran 0 ticks, and the segment, closed at
    /// a random-access point of the restarted timeline, behind its start,
    /// was listed 0 ticks long — as was one a wait held open, cut where the
    /// restarted source's random-access point ended it; the next segment's
    /// `tfdt` stepped back over media already published, with nothing in
    /// the playlist to say so. The output's timeline places pictures with
    /// no timestamp as this does and takes a step back past its own window
    /// behind them as a jump, so a restart reaches here only where the two
    /// placed them seconds apart (this one's frame forgotten, the
    /// timeline's not; low-latency parts placed ahead of the source).
    ///
    /// **A capped segment ([`Self::cap_open_segments`]) closes at the cap**
    /// when no random-access point has closed it: `completed_video` with
    /// `new_segment_started` false ([`PushOutcome::closed_at_cap`]), the
    /// access unit pushed and every one after it dropped until a
    /// random-access point opens the next segment, after the gap. It is
    /// judged after the hold above, on the decode time held, and after the
    /// cut at a random-access point, which a point past the cap always
    /// makes. A segment open while a wait drops access units is closed the
    /// same way once they run [`OPEN_SEGMENT_CAP_90K`] past its start
    /// (nothing is added to it meanwhile, so on the time alone), at the
    /// first of them, and the wait goes on as the cap's: the segment its
    /// random-access point opens follows a gap.
    pub fn push(
        &mut self,
        nalus: &[Vec<u8>],
        pts90k: Option<u64>,
        composition_offset_90k: u64,
        is_keyframe: bool,
    ) -> PushOutcome {
        // The presentation time is unwrapped to its nearest lap — see
        // `NearestLapUnwrap` — and the decode time is the offset before it,
        // on the same lap by construction. One that would fall before zero
        // (the stream's first pictures presenting within their offset of it)
        // is taken at zero, and the hold below keeps the next ones moving.
        let offset = composition_offset_90k.min(MAX_COMPOSITION_OFFSET_90K);
        let (unwrapped, dts) = match pts90k {
            Some(p) => {
                let pts = self.pts_unwrap.unwrap(p);
                (pts, pts.saturating_sub(offset))
            }
            None => match self.last_decode {
                Some(last) => {
                    let dts = last + self.frame_step.unwrap_or(NOMINAL_FRAME_STEP_90K);
                    (dts, dts)
                }
                None => return PushOutcome::default(),
            },
        };
        // A wait for a random-access point drops everything up to one with a
        // timestamp of its own — a placed one would put the new source's
        // first picture on the old one's frame cadence — past the media a
        // seam left, if one armed it, and, after it, that point's leading
        // pictures. A seam's wait gives way to other pictures past that
        // media too (see above, and `RandomAccessWait::gives_way_at`) — not
        // while a rotation waits, whose new sets they would decode against
        // under the old track. Nothing below runs for a dropped access unit:
        // it is not on the timeline at all — but for a restart, which ends
        // the timeline the wait holds a segment open on.
        let mut waited = None;
        if let Some(wait) = self.awaiting.as_mut() {
            let ended_on = if pts90k.is_none() {
                None
            } else if is_keyframe {
                wait.ends_at(dts, unwrapped).then_some(WaitEnd::RandomAccess)
            } else if self.pending_track.is_none() {
                let codec = self.track.codec;
                wait.gives_way_at(dts, unwrapped, self.seam_wait_limit_90k, || {
                    codec == VideoCodec::H264 && super::nalu::h264_is_gradual_refresh(nalus)
                })
            } else {
                None
            };
            let Some(ended_on) = ended_on else {
                wait.dropped = wait.dropped.saturating_add(1);
                // A restart while the wait drops what comes (see above): the
                // segment the wait holds open closes where its own pictures
                // end, and the random-access point that ends the wait opens
                // the next after the gap — one of the restarted timeline, past
                // no media a seam left on the old one.
                if let Some(restart) = pts90k.and_then(|_| self.restart_at(dts)) {
                    let closed = self.restart();
                    if let Some(wait) = self.awaiting.as_mut() {
                        wait.past = None;
                        wait.seam_dts = None;
                        if closed.is_some() {
                            wait.gap.get_or_insert(Gap::Restart);
                        }
                    }
                    let (completed_video, completed_video_samples) = closed.unzip();
                    return PushOutcome {
                        completed_video,
                        completed_video_samples,
                        restart: Some(restart),
                        ..PushOutcome::default()
                    };
                }
                // The cap holds across a wait as well: a segment open when it
                // began — the old source's, across an input switch to one that
                // sends no random-access point — is closed once the access units
                // dropped have run the cap's time past its start, its last
                // picture running to them, and the wait goes on as the cap's.
                if pts90k.is_some() && self.wait_reaches_cap(dts) {
                    let (segment, samples) = self.close_open_segment(dts);
                    if let Some(wait) = self.awaiting.as_mut() {
                        wait.gap = Some(Gap::Cap);
                    }
                    return PushOutcome {
                        completed_video: Some(segment),
                        completed_video_samples: Some(samples),
                        ..PushOutcome::default()
                    };
                }
                return PushOutcome::default();
            };
            waited = self.awaiting.take().map(|w| (w, ended_on));
            // A stream discontinuity may bring another frame rate.
            if waited.as_ref().is_some_and(|(w, _)| w.discontinuity) {
                self.frame_step = None;
            }
        }
        if self.leading.drops(is_keyframe, pts90k.map(|_| unwrapped)) {
            // A picture of the source all the same: the next stamp's step
            // from the last spans it.
            if let Some(a) = self.stamp_anchor.as_mut() {
                a.since = a.since.saturating_add(1);
            }
            return PushOutcome::default();
        }
        // A stamp teaches the source's frame and places again the pictures
        // placed since the last sample queued with one (see above) — not
        // one a wait ended on, whose step from the last stamp spans what the
        // wait dropped, nor a random-access point at or behind what the
        // source stamped: a seam or a restart, whose step runs from another
        // source, or another timeline. Before the restart and the seam are
        // judged: on the pictures where the stamp puts them, not where they
        // were guessed to be.
        if pts90k.is_some() && waited.is_none() && !(is_keyframe && self.behind_stamps(dts, unwrapped)) {
            self.learn_frame_step(dts);
            self.place_since_stamp(dts);
        }
        // A restart (see above): the open segment closes where its pictures
        // end, and the old timeline is forgotten.
        let restart = pts90k.and_then(|_| self.restart_at(dts));
        let mut completed = restart.and_then(|_| self.restart());
        // A random-access point stepping back is a seam (see above): the
        // outgoing source's overlapping tail is dropped, or, where that
        // reaches media already released, the point itself and what follows
        // until one past it.
        let mut seam = None;
        if is_keyframe
            && pts90k.is_some()
            && let Some(step) = self.seam_step(dts, unwrapped)
        {
            match self.resolve_seam(dts, unwrapped, step) {
                None => {}
                Some(s) if s.resolved == SeamResolved::Gated => {
                    let mut wait = waited.map(|(w, _)| w).unwrap_or_default();
                    wait.dropped = wait.dropped.saturating_add(1);
                    wait.past =
                        Some((self.last_decode.unwrap_or(0), self.newest_pts.unwrap_or(0)));
                    wait.seam_dts = Some(dts);
                    self.awaiting = Some(wait);
                    return PushOutcome { seam: Some(s), ..PushOutcome::default() };
                }
                Some(s) => seam = Some(s),
            }
        }
        if waited.is_some() || seam.is_some() || restart.is_some() {
            self.leading.start(unwrapped);
            // The step from the last stamp spans what the wait or the seam
            // dropped, or another timeline: not a frame to learn.
            self.stamp_anchor = None;
        }
        if pts90k.is_some() {
            self.stamped_decode = Some(newest_of(self.stamped_decode, dts));
            self.stamped_pts = Some(newest_of(self.stamped_pts, unwrapped));
        }
        // The frame is learned from the stamps that move the source's own
        // decode time forward, before any hold; the access units between two
        // are counted.
        match (pts90k, self.stamp_anchor.as_mut()) {
            (Some(_), Some(a)) if dts <= a.own => a.since = a.since.saturating_add(1),
            (Some(_), _) => self.stamp_anchor = Some(StampAnchor { own: dts, since: 0 }),
            (None, Some(a)) => a.since = a.since.saturating_add(1),
            (None, None) => {}
        }
        // Decode times only move forward within a stream; one that does not
        // — a restart aside, above — is, on a picture that is not a
        // random-access point (one that is is a seam, above), a broken stamp
        // within a reorder's reach of the last, which is held one tick on so
        // no sample ends before it starts. So too a random-access point
        // stepping back behind pictures placed without a timestamp alone, not
        // behind the source's own: the placement ran ahead of the source, and
        // nothing says two sources overlap.
        let held = matches!(self.last_decode, Some(last) if dts <= last);
        let (unwrapped, dts) = match self.last_decode {
            Some(last) if held => (unwrapped.max(last + 1), last + 1),
            _ => (unwrapped, dts),
        };
        self.last_decode = Some(dts);
        // The newest, not the last: presentation timestamps swing by the
        // reorder depth, and a track measured against them would swing with
        // them. A step back further than any reorder — a source restarting
        // below its old timeline, short of a wrap — is followed, or the
        // picture's position would stay stale until it climbed past the old
        // maximum. A picture placed before the source's frame is known moves
        // it not: it is placed a nominal frame on, ahead of a faster
        // source's own frames, until the next stamp places it again.
        let newest_before = self.newest_pts;
        if pts90k.is_some() || self.frame_step.is_some() {
            self.newest_pts = Some(newest_of(self.newest_pts, unwrapped));
        }

        let mut new_segment_started = false;
        // The segment this access unit opens follows a gap: a restart closed
        // the one before it (see above).
        let after_restart = completed.is_some();
        if is_keyframe {
            // A pending rotation cuts here whatever the elapsed time says:
            // the samples queued so far decode against the old parameter
            // sets and this IDR is the first that does not, so they cannot
            // share a segment. A short segment is legal; a segment whose
            // second half needs a different SPS is not decodable. The end
            // of a wait after a stream discontinuity cuts too, with the sets
            // unchanged: the samples queued are the old source's, and the
            // segment starting here the new one's. A seam cuts only as the
            // target says: the source is the same, or its sets say if not.
            let rotating = self.pending_track.is_some()
                || waited.as_ref().is_some_and(|(w, _)| w.discontinuity);
            if let Some(base) = self.segment_base_dts {
                let elapsed = dts.saturating_sub(base);
                // Within a frame of the target counts as at it: an IDR less
                // than one frame short closes the segment. A source whose
                // timeline lost part of a frame — a loop splice 20 ms short
                // of frame-contiguous — put the re-encode's tiling IDR just
                // under the target, and the segment ran on to the next one:
                // 3.98 s at a 29.97 fps loop, two GOPs in one segment.
                let frame = self.frame_step_90k();
                // A capped segment is cut here too, short of the target,
                // when the next GOP, if it is as big as the last, would take
                // it past the byte cap: a source with random-access points
                // is then cut at one rather than closed at the cap mid-GOP
                // and its video dropped to the next.
                let reached = elapsed + frame > self.target_duration_90k
                    || (self.cap && self.open_bytes + self.gop_bytes > OPEN_SEGMENT_CAP_BYTES);
                if (reached || rotating) && !self.samples.is_empty() {
                    completed = Some(self.close_open_segment(dts));
                }
            }
            if self.segment_base_dts.is_none() {
                self.segment_base_dts = Some(dts);
                self.segment_base_pts = Some(unwrapped);
                self.open_after_gap =
                    after_restart || waited.as_ref().is_some_and(|(w, _)| w.gap.is_some());
                new_segment_started = true;
            }
            if let Some(track) = self.pending_track.take() {
                self.track = track;
                self.generation = self.generation.saturating_add(1);
                self.open_first_of_generation = true;
            }
        }

        if self.segment_base_dts.is_none() {
            // No segment open: before the first random-access point, or a
            // restart on a picture that is no random-access point closed the
            // one that was, and the source's video is dropped until one,
            // which opens the next after the gap.
            if after_restart {
                self.awaiting = Some(RandomAccessWait {
                    dropped: 1,
                    gap: Some(Gap::Restart),
                    ..RandomAccessWait::default()
                });
            }
            let (completed_video, completed_video_samples) = completed.unzip();
            return PushOutcome {
                completed_video,
                completed_video_samples,
                restart,
                ..PushOutcome::default()
            };
        }

        let filtered = match self.track.codec {
            VideoCodec::H264 => filter_frame_nalus_h264(nalus),
            VideoCodec::H265 => filter_frame_nalus_h265(nalus),
        };
        let cost = sample_cost(&filtered);
        let waited = waited.map(|(w, ended_on)| Waited {
            access_units: w.dropped,
            discontinuity: w.discontinuity,
            gap: w.gap,
            ended_on,
        });
        // The cap (see `cap_open_segments`): a random-access point past it
        // has cut the segment above, which nothing else here can.
        if !is_keyframe && self.reaches_cap(dts, unwrapped, newest_before, cost) {
            let (segment, samples) = self.close_open_segment(dts);
            // This access unit is the first the wait drops.
            self.awaiting =
                Some(RandomAccessWait { dropped: 1, gap: Some(Gap::Cap), ..RandomAccessWait::default() });
            return PushOutcome {
                completed_video: Some(segment),
                new_segment_started: false,
                completed_video_samples: Some(samples),
                waited,
                seam,
                restart,
            };
        }
        self.open_bytes += cost;
        self.gop_bytes = if is_keyframe { cost } else { self.gop_bytes + cost };
        self.samples.push(PendingVideoSample {
            dts,
            pts: unwrapped,
            nalus: filtered,
            is_sync: is_keyframe,
            placed: pts90k.is_none(),
        });

        let (completed_video, completed_video_samples) = completed.unzip();
        PushOutcome {
            completed_video,
            new_segment_started,
            completed_video_samples,
            waited,
            seam,
            restart,
        }
    }

    /// Whether a random-access point decoding at `dts` and presenting at
    /// `pts` lies at or behind what the source stamped: a seam's point, or a
    /// restart's.
    fn behind_stamps(&self, dts: u64, pts: u64) -> bool {
        self.stamped_decode.is_some_and(|d| dts <= d) || self.stamped_pts.is_some_and(|p| pts <= p)
    }

    /// Learn the source's frame from a stamp decoding at `dts`: the span
    /// from the last stamp that moved its decode time forward
    /// ([`StampAnchor`]) over the access units it covers, where that is a
    /// plausible frame ([`PLAUSIBLE_FRAME_STEP_90K`]) — not a gap, a splice
    /// or a restart. A source stamping every picture teaches it from each
    /// step; one stamping one picture in a few, or only its random-access
    /// points, from each span.
    fn learn_frame_step(&mut self, dts: u64) {
        if let Some(a) = self.stamp_anchor
            && dts > a.own
        {
            let step = (dts - a.own) / (u64::from(a.since) + 1);
            if PLAUSIBLE_FRAME_STEP_90K.contains(&step) {
                self.frame_step = Some(step);
            }
        }
    }

    /// Place the pictures placed without a timestamp since the last sample
    /// queued with one again, evenly between it and a stamp decoding at
    /// `dts`, where that spacing is a plausible frame
    /// ([`PLAUSIBLE_FRAME_STEP_90K`]) — not across a gap — and that sample
    /// is still queued: a placed picture drained as a low-latency part has
    /// been published, and the part before it ends where the next queued
    /// picture is ([`Self::take_pending_chunk`], which keeps both queued
    /// until the frame is known). Each presents as it decodes, as placed.
    fn place_since_stamp(&mut self, dts: u64) {
        let run = self.samples.iter().rev().take_while(|s| s.placed).count();
        let Some(from) = self.samples.len().checked_sub(run + 1).map(|i| self.samples[i].dts) else {
            return;
        };
        let pictures = run as u64 + 1;
        if run == 0 || dts <= from || !PLAUSIBLE_FRAME_STEP_90K.contains(&((dts - from) / pictures)) {
            return;
        }
        let first = self.samples.len() - run;
        for (k, s) in (1..).zip(&mut self.samples[first..]) {
            s.dts = from + (dts - from) * k / pictures;
            s.pts = s.dts;
        }
        self.last_decode = self.samples.last().map(|s| s.dts);
    }

    /// The restart a stamp decoding at `dts` makes: [`REORDER_SLACK_90K`] or
    /// more behind the last decode time.
    fn restart_at(&self, dts: u64) -> Option<Restart> {
        let last = self.last_decode?;
        (dts + REORDER_SLACK_90K <= last).then(|| Restart {
            step_90k: last - dts,
            dts_90k: dts,
            last_dts_90k: last,
        })
    }

    /// A restart (see [`Self::push`]): close the open segment, if one is,
    /// where its own pictures end — its last sample running a frame
    /// ([`Self::frame_for_remainder`]) — and forget the timeline the source
    /// left: the decode times, its stamps and frame, the presentation
    /// released and the picture's position, which the restarted picture
    /// takes up.
    fn restart(&mut self) -> Option<(CompletedSegment, (u64, u64, Vec<Sample>))> {
        let last = self.samples.last().map(|s| s.dts);
        let closed = match (self.segment_base_dts, last) {
            (Some(_), Some(last)) => {
                let end = last + self.frame_for_remainder();
                Some(self.close_open_segment(end))
            }
            _ => None,
        };
        self.last_decode = None;
        self.stamp_anchor = None;
        self.frame_step = None;
        self.stamped_decode = None;
        self.stamped_pts = None;
        self.released_pts = None;
        self.newest_pts = None;
        closed
    }

    /// Whether the open segment closes at the cap ahead of an access unit
    /// that is not a random-access point — decoding at `dts`, presenting at
    /// `pts`, costing `cost` ([`sample_cost`]) — with `newest` the newest
    /// presentation time pushed before it: once the segment has run
    /// [`OPEN_SEGMENT_CAP_90K`], or would hold more than
    /// [`OPEN_SEGMENT_CAP_BYTES`] with it, at the first picture presenting
    /// after every one before it, so the segment closed presents with no
    /// hole where a source with B-frames sends a reordered picture after it;
    /// past [`OPEN_SEGMENT_MAX_RUN_90K`] or [`OPEN_SEGMENT_CUT_SLACK_BYTES`]
    /// more, at whatever picture is there.
    fn reaches_cap(&self, dts: u64, pts: u64, newest: Option<u64>, cost: u64) -> bool {
        let Some(base) = self.segment_base_dts.filter(|_| self.cap && !self.samples.is_empty()) else {
            return false;
        };
        let elapsed = dts.saturating_sub(base);
        let bytes = self.open_bytes + cost;
        let over = elapsed >= OPEN_SEGMENT_CAP_90K || bytes > OPEN_SEGMENT_CAP_BYTES;
        let forced = elapsed >= OPEN_SEGMENT_MAX_RUN_90K
            || bytes > OPEN_SEGMENT_CAP_BYTES + OPEN_SEGMENT_CUT_SLACK_BYTES;
        over && (forced || newest.is_none_or(|n| pts > n))
    }

    /// Whether the segment open while a wait drops access units closes at
    /// the cap ahead of one decoding at `dts`: [`OPEN_SEGMENT_CAP_90K`] past
    /// its start, and past its last picture. Nothing is added to it while the
    /// wait runs, so neither its bytes nor a clean picture count: what is in
    /// it already passed [`Self::reaches_cap`]. Judged only as a picture was
    /// added, the cap left it open for as long as the wait ran: an input
    /// switch to a source whose first random-access point was minutes away
    /// held the old source's segment unpublished, its low-latency PUT cut at
    /// its deadline, then published it as long as the wait, its last picture
    /// held all that time and `#EXT-X-TARGETDURATION` raised to it for the
    /// output's life.
    fn wait_reaches_cap(&self, dts: u64) -> bool {
        self.cap
            && self.segment_base_dts.is_some_and(|base| dts >= base + OPEN_SEGMENT_CAP_90K)
            && self.samples.last().is_some_and(|last| dts > last.dts)
    }

    /// Close the open segment, its last sample running to `end_dts`, and
    /// return it with the samples that built it (for a CENC or muxed
    /// rebuild). No segment is open after it: a random-access point opens
    /// the next. Every cut — at a random-access point, at the cap — goes
    /// through here, so the two build their segments alike.
    fn close_open_segment(&mut self, end_dts: u64) -> (CompletedSegment, (u64, u64, Vec<Sample>)) {
        let first_pending_dts_90k = self.samples.first().map_or(end_dts, |s| s.dts);
        self.release_pts(self.samples.len());
        let (seq, sb, samples) = self.snapshot_samples(end_dts);
        let segment = CompletedSegment {
            sequence_number: seq,
            duration_90k: end_dts.saturating_sub(sb),
            bytes: super::fmp4::build_video_segment(seq as u32, sb, &samples),
            kind: SegmentKind::Video,
            base_dts_90k: sb,
            base_pts_90k: self.segment_base_pts.unwrap_or(sb),
            generation: self.generation,
            first_of_generation: std::mem::take(&mut self.open_first_of_generation),
            after_gap: std::mem::take(&mut self.open_after_gap),
            codec: self.track.codec,
            first_pending_dts_90k,
        };
        self.samples.clear();
        self.segment_base_dts = None;
        self.segment_base_pts = None;
        self.open_bytes = 0;
        self.gop_bytes = 0;
        self.last_closed_end_dts = Some(end_dts);
        (segment, (seq, sb, samples))
    }

    /// How far a random-access point decoding at `dts` and presenting at
    /// `pts` steps back — behind the newest decode time, or the newest
    /// presentation time, the source stamped itself, whichever is further —
    /// when it does by less than [`REORDER_SLACK_90K`]: a seam. `None` when
    /// it does not. A picture placed without a timestamp does not count: on
    /// a source stamping one picture in a few, placed a nominal frame apart
    /// before the source's own frame is learned, such pictures run ahead of
    /// the source, and its next random-access point steps back behind them
    /// with no other source in sight.
    ///
    /// A point [`REORDER_SLACK_90K`] or more behind the last decode time,
    /// placed pictures included, is a restart, as the end of a seam's wait
    /// (`RandomAccessWait::ends_at`) judges it: [`Self::push`] takes it as
    /// one before a seam is judged, forgetting the stamps it would be judged
    /// against. Judged a seam against the source's stamps alone, where its
    /// placed pictures had run that far ahead of them, such a point was
    /// taken by the end of a wait as a restart and waited on again as a
    /// seam, until the source's points passed its old stamps.
    fn seam_step(&self, dts: u64, pts: u64) -> Option<u64> {
        let back = |last: Option<u64>, now: u64| {
            last.filter(|&l| now <= l && now + REORDER_SLACK_90K > l).map(|l| l - now)
        };
        match (back(self.stamped_decode, dts), back(self.stamped_pts, pts)) {
            (None, None) => None,
            (d, p) => Some(d.unwrap_or(0).max(p.unwrap_or(0))),
        }
    }

    /// A seam at a random-access point decoding at `dts` and presenting at
    /// `pts`, `step` behind: drop the queued pictures it overlaps, or, when
    /// the overlap reaches media already released, say it waits. `None` when
    /// no segment is open: nothing was queued, and what was pushed before is
    /// forgotten.
    fn resolve_seam(&mut self, dts: u64, pts: u64, step: u64) -> Option<Seam> {
        let last_dts_90k = self.last_decode.unwrap_or(dts);
        if self.segment_base_dts.is_none() {
            self.last_decode = None;
            self.stamp_anchor = None;
            self.newest_pts = None;
            self.stamped_decode = None;
            self.stamped_pts = None;
            return None;
        }
        let seam = |resolved| Seam {
            step_90k: step,
            dts_90k: dts,
            pts_90k: pts,
            last_dts_90k,
            resolved,
        };
        // The first picture of the outgoing source the point overlaps, in
        // decode order: decoding at or after it, or presenting at or after
        // it. Every picture before it decodes and presents before the point.
        let first = self
            .samples
            .iter()
            .position(|s| s.dts >= dts || s.pts >= pts)
            .unwrap_or(self.samples.len());
        // Within the slack only: one further back is a timeline this
        // segmenter has since followed a restart away from.
        let released = self.released_pts.filter(|&r| pts + REORDER_SLACK_90K > r);
        if released.is_some_and(|r| pts <= r) {
            return Some(seam(SeamResolved::Gated));
        }
        // The last picture kept runs up to the point: whatever is left of
        // its frame where the two sources' frame grids do not line up, down
        // to a tick. Under a quarter of a frame, it goes too — the
        // decode-order last of what is kept, so nothing kept references it —
        // and the picture before it runs that much over a frame. Where that
        // is the first queued picture, the overlap reaches released media
        // after all.
        let quarter = self.frame_for_remainder() / 4;
        let mut keep = first;
        while keep > 0 && dts - self.samples[keep - 1].dts < quarter {
            keep -= 1;
        }
        if keep == 0 {
            return Some(seam(SeamResolved::Gated));
        }
        let pictures = self.samples.len() - keep;
        let removed: u64 = self.samples[keep..].iter().map(|s| sample_cost(&s.nalus)).sum();
        self.open_bytes = self.open_bytes.saturating_sub(removed);
        self.gop_bytes = self.gop_bytes.saturating_sub(removed);
        self.samples.truncate(keep);
        // The pictures kept: the last decode time is theirs, and the newest
        // presentation time theirs or a released picture's. Each decodes
        // and presents before the point, which the source stamped: the
        // newest it stamped are the point's own times from here.
        self.last_decode = self.samples.last().map(|s| s.dts);
        self.newest_pts = self.samples.iter().map(|s| s.pts).chain(released).max();
        self.stamped_decode = None;
        self.stamped_pts = None;
        Some(seam(SeamResolved::Trimmed { pictures }))
    }

    /// The outgoing source's frame, which a trimmed seam's remainder is
    /// measured against: the step learned from its stamps, else the open
    /// segment's median step, else the nominal frame.
    fn frame_for_remainder(&self) -> u64 {
        self.frame_step
            .or_else(|| Some(self.frame_step_90k()).filter(|&f| f > 0))
            .unwrap_or(NOMINAL_FRAME_STEP_90K)
    }

    /// The first `n` queued samples leave the queue: their presentation is
    /// released, beyond a seam's reach.
    fn release_pts(&mut self, n: usize) {
        let newest = self.samples.iter().take(n).map(|s| s.pts).max();
        self.released_pts = match (self.released_pts, newest) {
            // Not behind one further back than the slack: a timeline the
            // segmenter has since followed a restart away from.
            (Some(r), Some(n)) if n + REORDER_SLACK_90K > r => Some(r.max(n)),
            (r, None) => r,
            (_, n) => n,
        };
    }

    /// One frame of the open segment (90 kHz): the median step between its
    /// samples' timestamps — robust to the one short step a splice leaves —
    /// 0 before it has two.
    fn frame_step_90k(&self) -> u64 {
        let mut steps: Vec<u64> = self
            .samples
            .windows(2)
            .map(|w| w[1].dts.saturating_sub(w[0].dts))
            .filter(|d| *d > 0)
            .collect();
        if steps.is_empty() {
            return 0;
        }
        let mid = steps.len() / 2;
        *steps.select_nth_unstable(mid).1
    }

    /// Build the `Sample` vector for the current pending samples
    /// without flushing the segmenter state. The caller owns the
    /// snapshot for CENC re-muxing.
    fn snapshot_samples(&mut self, next_seg_start_dts: u64) -> (u64, u64, Vec<Sample>) {
        let base = self.segment_base_dts.unwrap_or(0);
        let samples_out: Vec<Sample> = self
            .samples
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let next_dts = self
                    .samples
                    .get(i + 1)
                    .map(|n| n.dts)
                    .unwrap_or(next_seg_start_dts);
                Sample {
                    duration: next_dts.saturating_sub(s.dts) as u32,
                    data: to_length_prefixed(&s.nalus),
                    composition_time_offset: s.pts.saturating_sub(s.dts) as i32,
                    is_sync: s.is_sync,
                }
            })
            .collect();
        let seq = self.next_seq;
        self.next_seq += 1;
        (seq, base, samples_out)
    }

    pub fn next_segment_number(&self) -> u64 {
        self.next_seq
    }

    /// 90 kHz DTS the currently-open segment starts at, if one is open.
    ///
    /// The low-latency path advertises a segment while it is still being
    /// written, so it needs the segment's position on the media timeline
    /// before `CompletedSegment` exists to carry it.
    pub fn open_segment_base_dts_90k(&self) -> Option<u64> {
        self.segment_base_dts
    }

    /// 90 kHz PTS of the currently-open segment's first sample — how the
    /// segment is recognised across renditions (see
    /// [`CompletedSegment::base_pts_90k`]).
    pub fn open_segment_base_pts_90k(&self) -> Option<u64> {
        self.segment_base_pts
    }

    /// LL-CMAF: take *a subset* of the pending samples that span at
    /// least `chunk_duration_90k` ticks from the current chunk anchor,
    /// and rebuild them as a standalone moof+mdat chunk. Returns the
    /// byte blob or `None` if not enough samples have accumulated.
    ///
    /// Chunks are numbered within a segment starting at 0. The first
    /// chunk of a segment is always a sync chunk (starts with IDR).
    ///
    /// Before the source's frame is known, a picture placed without a
    /// timestamp is only where the segmenter guessed it to be, until the
    /// next stamp places it again ([`Self::push`]): no chunk is taken that
    /// would hold one, or the picture before it, whose duration in the chunk
    /// would be the step to the guess.
    pub fn take_pending_chunk(
        &mut self,
        sequence_number: u32,
        chunk_duration_90k: u64,
        chunk_index_within_seg: u32,
    ) -> Option<Vec<u8>> {
        if self.samples.is_empty() {
            return None;
        }
        let first_dts = self.samples.first()?.dts;
        // Accumulate samples until we've met the chunk duration target.
        let mut included = 0usize;
        for (i, s) in self.samples.iter().enumerate() {
            if s.dts.saturating_sub(first_dts) >= chunk_duration_90k && i > 0 {
                included = i;
                break;
            }
        }
        if self.frame_step.is_none()
            && self.samples.iter().position(|s| s.placed).is_some_and(|p| included >= p)
        {
            return None;
        }
        if included == 0 {
            // Not enough data yet.
            return None;
        }
        // Estimate the next sample's DTS for the last-sample duration.
        let next_dts = self.samples.get(included)
            .map(|n| n.dts)
            .unwrap_or(first_dts + chunk_duration_90k);

        let chunk_samples: Vec<Sample> = self.samples[..included]
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let nd = if i + 1 < included {
                    self.samples[i + 1].dts
                } else {
                    next_dts
                };
                Sample {
                    duration: nd.saturating_sub(s.dts) as u32,
                    data: to_length_prefixed(&s.nalus),
                    composition_time_offset: s.pts.saturating_sub(s.dts) as i32,
                    is_sync: s.is_sync,
                }
            })
            .collect();

        // Drain consumed samples from the pending buffer: published as they
        // go, out of a seam's reach.
        self.release_pts(included);
        self.samples.drain(..included);

        // Build a standalone moof+mdat chunk (no styp on subsequent
        // chunks — styp opens the segment on the first chunk only).
        let include_styp = chunk_index_within_seg == 0;
        Some(super::fmp4::build_segment_chunk(
            super::fmp4::VIDEO_TRACK_ID,
            sequence_number,
            first_dts,
            &chunk_samples,
            include_styp,
        ))
    }
}


// ────────────────────────────────────────────────────────────────────────
//  Audio segmenter — frame buffer that flushes on external signal
// ────────────────────────────────────────────────────────────────────────

pub struct AudioSegmenter {
    pub track: AudioTrack,
    /// Target duration in the track's timescale (== sample_rate).
    target_duration_ts: u64,
    pts_unwrap: PtsUnwrap,
    samples: VecDeque<PendingAudioSample>,
    segment_base_dts: Option<u64>,
    next_seq: u64,
    /// Where the audio handed out for a muxed fragment ends, in the track's
    /// timescale ([`Self::take_pending_samples`]): what [`Self::trim_from`]
    /// may not reach back into. `None` until a fragment has been taken.
    published_end: Option<u64>,
}

/// What [`AudioSegmenter::trim_from`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trim {
    /// The buffered audio from the cut on is gone — how much, 90 kHz — and
    /// a frame at the cut goes in next.
    Trimmed { removed_90k: u64 },
    /// The cut falls in audio already handed out for a fragment (or before
    /// the clock's start): nothing removed, and a frame there must not go in.
    BehindPublished,
}

struct PendingAudioSample {
    dts_ts: u64,
    data: Vec<u8>,
}

/// How much audio (90 kHz) may accumulate before frames are shed, besides
/// one segment target: the longest an open passthrough video segment runs
/// before the cap closes it ([`OPEN_SEGMENT_MAX_RUN_90K`]).
///
/// The muxed fragment drains the buffer every time a video segment closes,
/// and the cap closes one at least that often, so running this far means
/// video has stopped closing segments — no video, or video dropped until a
/// random-access point after the cap. Nothing is being published in that
/// state, so the oldest audio is dead weight; shedding it is what keeps a
/// stalled video track from growing the buffer without bound. It is
/// reported, not silent: `push` hands the shed audio back to the caller.
///
/// It was four segment targets until edge#212, which shed most of a long
/// GOP's audio before its segment closed: a 10 s GOP (x264's and OBS's
/// default 250 frames at 25 fps) against the default 2 s target lost 8 s
/// of every segment's audio, and a capped 60 s segment would have carried
/// its last 8 s alone. A `video_encode` output, whose segments the cap does
/// not close, still sheds a GOP longer than this.
const MAX_PENDING_AUDIO_90K: u64 = OPEN_SEGMENT_MAX_RUN_90K;

/// The last-resort stride, in track ticks, for a frame with nothing after
/// it: a fragment drained with nothing queued behind it, or the shed path.
///
/// An AAC-LC frame is 1024 samples and an HE-AAC (SBR) frame 2048 at the
/// output rate, which is why the observed spacing is preferred whenever two
/// frames have been seen — this is only for the first frame of a stream.
const AAC_FRAME_SAMPLES: u64 = 1024;

impl AudioSegmenter {
    /// Continue an existing stream's numbering — see
    /// [`VideoSegmenter::new_from_seq`].
    pub fn new_from_seq(track: AudioTrack, target_duration_secs: f64, next_seq: u64) -> Self {
        let mut s = Self::new(track, target_duration_secs);
        s.next_seq = next_seq;
        s
    }

    pub fn new(track: AudioTrack, target_duration_secs: f64) -> Self {
        let target_duration_ts = (target_duration_secs * track.sample_rate as f64) as u64;
        Self {
            track,
            target_duration_ts,
            pts_unwrap: PtsUnwrap::new(),
            samples: VecDeque::new(),
            segment_base_dts: None,
            next_seq: 0,
            published_end: None,
        }
    }

    /// One AAC frame (1024 samples at the track's rate, the core rate of an
    /// HE-AAC track), 90 kHz.
    pub fn frame_90k(&self) -> u64 {
        AAC_FRAME_SAMPLES * 90_000 / u64::from(self.track.sample_rate.max(1))
    }

    /// Where the audio handed out for a fragment ends, as a source 90 kHz
    /// value (33 bits): the first at which [`Self::trim_from`] cuts, rather
    /// than refusing. `None` until a fragment has been taken.
    pub fn published_end_90k(&self) -> Option<u64> {
        let end = self.published_end?;
        let rate = u64::from(self.track.sample_rate.max(1));
        Some((end * 90_000).div_ceil(rate) & ((1u64 << 33) - 1))
    }

    /// The decode time (track ticks) a fragment taken now must stop short of
    /// for a later cut at `pts90k` (a source 90 kHz value at or behind the
    /// last one pushed) to remove nothing published: that of the pending
    /// frame the cut falls in — whose stated duration the cut shortens — or
    /// the cut itself when no pending frame starts at or before it. `None`
    /// for a value ahead of the last one pushed, past which nothing pending
    /// lies.
    pub fn hold_from(&self, pts90k: u64) -> Option<u64> {
        let at = self.pts_unwrap.peek_back(pts90k)?;
        let cut = at * u64::from(self.track.sample_rate.max(1)) / 90_000;
        Some(self.samples.iter().map(|f| f.dts_ts).take_while(|&dts| dts <= cut).last().unwrap_or(cut))
    }

    /// Remove the buffered audio from `pts90k` (a source 90 kHz value at or
    /// behind the last one pushed, by less than half a lap) on, so a frame
    /// there goes in next: the new source's audio at an input switch,
    /// replacing what the old source sent past it. Every frame whose decode
    /// time is at or after the cut goes; the one before it then runs to the
    /// frame pushed next (its stated duration up to a frame short of its
    /// samples, an overlap, never a gap). Audio already handed out for a
    /// fragment cannot be taken back: a cut inside it removes nothing.
    pub fn trim_from(&mut self, pts90k: u64) -> Trim {
        let Some(at) = self.pts_unwrap.peek_back(pts90k) else {
            return Trim::BehindPublished;
        };
        let rate = u64::from(self.track.sample_rate.max(1));
        let cut = at * rate / 90_000;
        if self.published_end.is_some_and(|end| cut < end) {
            return Trim::BehindPublished;
        }
        let keep = self.samples.iter().take_while(|f| f.dts_ts < cut).count();
        let removed = if keep < self.samples.len() {
            let stride = Self::frame_stride(self.samples.make_contiguous());
            let first = self.samples[keep].dts_ts;
            let end = self.samples.back().map_or(first, |f| f.dts_ts) + stride;
            self.samples.truncate(keep);
            end - first
        } else {
            0
        };
        self.segment_base_dts = self.samples.front().map(|f| f.dts_ts);
        self.pts_unwrap.rewind(pts90k);
        Trim::Trimmed { removed_90k: removed * 90_000 / rate }
    }

    /// Remove the buffered frames decoding before `boundary_ts` (the
    /// track's ticks, on the clock [`Self::take_pending_samples`] takes its
    /// boundary on): the audio of a stretch whose video was dropped — after
    /// the open-segment cap, up to the random-access point that opens the
    /// next segment at `boundary_ts` ([`VideoSegmenter::cap_open_segments`])
    /// — or that came before the output's first picture, at `boundary_ts`.
    /// Kept, it went into that segment's fragment, ahead of its first
    /// picture by as much as the gap. At `u64::MAX`, everything buffered: a
    /// video-only output's, and the old timeline's at a restart. How much
    /// was removed, 90 kHz.
    pub fn discard_before(&mut self, boundary_ts: u64) -> u64 {
        let n = self.samples.iter().take_while(|f| f.dts_ts < boundary_ts).count();
        if n == 0 {
            return 0;
        }
        let first = self.samples[0].dts_ts;
        let end = match self.samples.get(n) {
            Some(next) => next.dts_ts,
            None => self.samples[n - 1].dts_ts + Self::frame_stride(self.samples.make_contiguous()),
        };
        self.samples.drain(..n);
        self.segment_base_dts = self.samples.front().map(|f| f.dts_ts);
        (end - first) * 90_000 / u64::from(self.track.sample_rate.max(1))
    }

    /// Append one AAC frame. PTS is the source 90 kHz value; we
    /// convert into the audio track timescale.
    ///
    /// Returns a segment only when audio has been **shed** — see
    /// [`MAX_PENDING_AUDIO_90K`]. In normal operation this is `None` and
    /// the buffer is drained by [`Self::take_pending_samples`] when the video
    /// segment closes.
    pub fn push(&mut self, frame: &[u8], pts90k: u64) -> Option<CompletedSegment> {
        let unwrapped = self.pts_unwrap.unwrap(pts90k);
        let dts_ts = unwrapped * self.track.sample_rate as u64 / 90_000;

        self.segment_base_dts.get_or_insert(dts_ts);
        self.samples.push_back(PendingAudioSample {
            dts_ts,
            data: frame.to_vec(),
        });

        // Deliberately NOT cut at the segment target. The muxed fragment is
        // built from these frames when the *video* segment closes, and video
        // closes on the first IDR at or after its own target — which is at or
        // after this one, and usually after. Cutting here handed the caller a
        // segment it discards while draining the buffer the muxed fragment
        // was about to read: measured at 3 of 98 frames surviving, i.e. 65 ms
        // of audio carried per 2 s segment, silently.
        //
        // The buffer still has to be bounded, because a video track that has
        // stopped closing segments never drains it.
        if let Some(base) = self.segment_base_dts {
            let elapsed = dts_ts.saturating_sub(base);
            let bound = MAX_PENDING_AUDIO_90K * u64::from(self.track.sample_rate) / 90_000
                + self.target_duration_ts;
            if elapsed >= bound {
                let stride = Self::frame_stride(self.samples.make_contiguous());
                return self.flush_current_segment(dts_ts + stride);
            }
        }
        None
    }

    /// Take the audio frames belonging to a segment that ends at
    /// `boundary_dts_ts`, as a `Sample` vector for a muxed fragment.
    /// Returns `(sequence_number, base_dts_ts, samples)`.
    ///
    /// Frames at or past the boundary stay queued for the next fragment. They
    /// are routinely present: a TS audio PES carries several ADTS frames at
    /// once and a video PES is only released when the next PUSI arrives, so at
    /// the moment a video segment closes the buffer normally holds audio from
    /// after the cut.
    ///
    /// `base_dts_ts` is the first taken frame's own DTS, not the boundary.
    /// The video traf's `base_media_decode_time` is likewise its first
    /// sample's exact DTS, and the two trafs share one moof: anchoring audio
    /// on the boundary instead declares it starting earlier than it does, by
    /// however far the buffer ran past the previous cut — a fixed A/V offset
    /// for the life of the flow, plus a zero-duration sample at each junction.
    pub fn take_pending_samples(
        &mut self,
        boundary_dts_ts: u64,
    ) -> Option<(u64, u64, Vec<Sample>)> {
        let taken = self
            .samples
            .iter()
            .take_while(|f| f.dts_ts < boundary_dts_ts)
            .count();
        if taken == 0 {
            return None;
        }
        let frames: Vec<PendingAudioSample> = self.samples.drain(..taken).collect();
        let base = frames[0].dts_ts;

        // Where the LAST frame of this fragment ends.
        //
        // It must be the successor's own DTS, never the video boundary. The
        // next fragment anchors on the successor (see the doc comment above),
        // so ending this one at the boundary leaves a hole between the two of
        // however far the audio grid overshot the video cut — up to one frame.
        //
        // That hole is not cosmetic. Chrome's MSE declares a discontinuity
        // when the next decode timestamp jumps more than **twice the previous
        // frame's duration**, and truncating makes the previous frame short
        // exactly when the following gap is large, so the test trips on
        // roughly every other segment. A discontinuity sets "need random
        // access point" on every track buffer sharing the source buffer — the
        // VIDEO track included — and Chrome then discards frames until the
        // next IDR. On a 2 s GOP that is the entire next segment of picture,
        // while the audio plays on untouched: a still image and continuing
        // sound, every four seconds or so. An all-intra rendition loses a
        // single frame to the same fault, which is why the proxy looked clean
        // and only the full-resolution feed appeared broken.
        //
        // Audio may therefore end up to one frame past the video boundary in
        // a fragment. That is allowed and is what ffmpeg's own muxer does;
        // its seams measure zero, and this one now does too.
        let successor = self.samples.front().map(|f| f.dts_ts);
        // `taken > 0`, so `frames` is not empty.
        let last_end = successor.unwrap_or(frames[taken - 1].dts_ts + Self::frame_stride(&frames));
        self.published_end = Some(last_end);

        let samples_out: Vec<Sample> = frames
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let next = frames.get(i + 1).map(|n| n.dts_ts).unwrap_or(last_end);
                Sample {
                    duration: next.saturating_sub(f.dts_ts) as u32,
                    data: f.data.clone(),
                    composition_time_offset: 0,
                    is_sync: true,
                }
            })
            .collect();
        let seq = self.next_seq;
        self.next_seq += 1;
        // Anchor the shed-cap clock on what is actually still buffered. Left
        // as `None` it would be re-anchored by `push` on the next *new* frame,
        // which is later than the frames already queued.
        self.segment_base_dts = self.samples.front().map(|f| f.dts_ts);
        Some((seq, base, samples_out))
    }

    /// The stride one frame runs when nothing follows it to say.
    ///
    /// The middle spacing seen between the frames given (the lower of two),
    /// not the last: a source gap in the final pair — a dropped PES, a
    /// splice — would otherwise be copied onto the last frame as its
    /// duration, extending it past where the audio actually ends. Nor the
    /// smallest, which it was: a junction where one source's audio meets
    /// another's — an input switch's cut ([`Self::trim_from`]) or a rate
    /// rebuild's (`encode::Splice`) — states its frame up to a frame short,
    /// and copied onto the last frame that left a hole as long before the
    /// next fragment, which Chrome reads as a discontinuity once it is more
    /// than the frame's stated duration. The middle is a real frame's length
    /// or one tick short of it from the 90 kHz → sample-rate rounding.
    fn frame_stride(frames: &[PendingAudioSample]) -> u64 {
        let mut spacings: Vec<u64> = frames
            .windows(2)
            .map(|w| w[1].dts_ts.saturating_sub(w[0].dts_ts))
            .filter(|d| *d > 0)
            .collect();
        if spacings.is_empty() {
            return AAC_FRAME_SAMPLES;
        }
        spacings.sort_unstable();
        spacings[(spacings.len() - 1) / 2]
    }

    fn flush_current_segment(&mut self, next_seg_start_dts: u64) -> Option<CompletedSegment> {
        if self.samples.is_empty() {
            return None;
        }
        let base = self.segment_base_dts?;
        let frames: Vec<PendingAudioSample> = self.samples.drain(..).collect();
        let samples_out: Vec<Sample> = frames
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let next = frames
                    .get(i + 1)
                    .map(|n| n.dts_ts)
                    .unwrap_or(next_seg_start_dts);
                Sample {
                    duration: next.saturating_sub(f.dts_ts) as u32,
                    data: f.data.clone(),
                    composition_time_offset: 0,
                    is_sync: true,
                }
            })
            .collect();
        let seq = self.next_seq;
        self.next_seq += 1;
        let bytes = super::fmp4::build_audio_segment(seq as u32, base, &samples_out);
        let duration_ts = next_seg_start_dts.saturating_sub(base);

        self.segment_base_dts = Some(next_seg_start_dts);

        Some(CompletedSegment {
            sequence_number: seq,
            duration_90k: duration_ts * 90_000 / self.track.sample_rate as u64,
            bytes,
            kind: SegmentKind::Audio,
            base_dts_90k: base * 90_000 / self.track.sample_rate as u64,
            base_pts_90k: base * 90_000 / self.track.sample_rate as u64,
            // Audio-only segments are cut on the video's signal and never
            // rotate: the audio track is committed at the first init and the
            // audio-only segment path has no init generation of its own.
            generation: 0,
            first_of_generation: false,
            after_gap: false,
            // Audio is never encrypted and never chunked, so neither field
            // is read for this kind; the codec is a placeholder.
            codec: VideoCodec::H264,
            first_pending_dts_90k: base * 90_000 / self.track.sample_rate as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pts_unwrap_handles_33bit_wrap() {
        let mut u = PtsUnwrap::new();
        let top = (1u64 << 33) - 1_000;
        assert_eq!(u.unwrap(top), top);
        let wrapped = 1_000u64;
        let expected = (1u64 << 33) + 1_000;
        assert_eq!(u.unwrap(wrapped), expected);
    }

    #[test]
    fn video_segmenter_drops_until_first_idr() {
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 2.0);
        let p_frame = vec![vec![0x41, 0x00]];
        let outcome = s.push(&p_frame, Some(0), 0, false);
        assert!(outcome.completed_video.is_none());
        assert!(!outcome.new_segment_started);
        assert!(s.samples.is_empty());
        let idr = vec![vec![0x65, 0xB8]];
        let outcome = s.push(&idr, Some(3000), 0, true);
        assert!(outcome.completed_video.is_none());
        assert!(outcome.new_segment_started);
        assert_eq!(s.samples.len(), 1);
    }

    /// edge#156: a source with B-frames is written in decode order. Each
    /// sample sits at its DTS — one frame after the last — and carries its
    /// presentation offset. At DTS = PTS, as before, the reordered pictures
    /// stepped back and every B-picture decoded as an error.
    #[test]
    fn a_b_frame_gop_is_written_in_decode_order_with_its_offsets() {
        const F: u64 = 3_600;
        let base = 900_000u64;
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 0.2);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        // Decode order I0 P3 B1 B2 P6 B4 B5, then the next IDR: display index
        // d presents at base + (d + 1)·F, decode position k at base + k·F.
        let gop: [(u64, bool); 8] =
            [(0, true), (3, false), (1, false), (2, false), (6, false), (4, false), (5, false), (7, true)];
        let mut cut = None;
        for (k, (d, key)) in gop.into_iter().enumerate() {
            let pts = base + (d + 1) * F;
            let dts = base + k as u64 * F;
            let out = s.push(if key { &idr } else { &p }, Some(pts), pts - dts, key);
            if let Some(samples) = out.completed_video_samples {
                cut = Some(samples);
            }
        }
        let (_seq, seg_base, samples) = cut.expect("the second IDR closes the segment");
        assert_eq!(seg_base, base, "the segment starts at the IDR's decode time");
        assert!(samples.iter().all(|x| x.duration == F as u32), "one frame each, in decode order");
        let offsets: Vec<i32> = samples.iter().map(|x| x.composition_time_offset).collect();
        assert_eq!(offsets, [F as i32, 3 * F as i32, 0, 0, 3 * F as i32, 0, 0]);
        assert_eq!(s.newest_pts_90k(), Some(base + 8 * F), "where the picture is: the newest PTS");
    }

    /// Timestamps unwrap to the nearest lap, in either direction: a step
    /// back across the wrap stays on its lap rather than jumping a whole one
    /// ahead. Back past zero there is no lap: a reorder's reach is held at
    /// zero, a jump is taken on the first lap.
    #[test]
    fn nearest_lap_unwrap_takes_the_nearest_lap() {
        const LAP: u64 = 1 << 33;
        let mut u = NearestLapUnwrap::new();
        assert_eq!(u.unwrap(LAP - 3_600), LAP - 3_600);
        assert_eq!(u.unwrap(0), LAP, "forward across the wrap");
        assert_eq!(u.unwrap(LAP - 1_800), LAP - 1_800, "back across it, on its lap");
        assert_eq!(u.unwrap(7_200), LAP + 7_200);
        let mut u = NearestLapUnwrap::new();
        assert_eq!(u.unwrap(1_000), 1_000);
        assert_eq!(u.unwrap(LAP - 500), 0, "a leading picture before zero: held at zero");
        let mut u = NearestLapUnwrap::new();
        assert_eq!(u.unwrap(1_000), 1_000);
        assert_eq!(u.unwrap(LAP - 900_000), LAP - 900_000, "ten seconds back: a jump, first lap");
    }

    /// A stream whose first picture presents just past the wrap decodes just
    /// before it. Its video must start on the lap its audio starts on —
    /// unwrapping the decode time first put the video a whole lap ahead.
    #[test]
    fn a_first_picture_just_past_the_wrap_starts_on_the_first_lap() {
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 60.0);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        // PTS 1000, DTS 2^33 − 2003.
        s.push(&idr, Some(1_000), 3_003, true);
        s.push(&p, Some(1_000 + 3 * 3_003), 3 * 3_003, false);
        s.push(&p, Some(1_000 + 3_003), 0, false);
        assert_eq!(s.newest_pts_90k(), Some(1_000 + 3 * 3_003));
        let d: Vec<u64> = s.samples.iter().map(|x| x.dts).collect();
        assert!(d.iter().all(|t| *t < 90_000), "first lap: {d:?}");
        assert!(d.windows(2).all(|w| w[1] > w[0]), "decode times move forward: {d:?}");
        assert!(s.samples.iter().all(|x| x.pts >= x.dts));
    }

    /// edge#156 at the 33-bit wrap: a B-frame GOP straddling it, at every
    /// position in the GOP, on a stream that began a GOP earlier.
    /// Presentation times swing back by the reorder, and a forward-only
    /// unwrap of them took a B-picture presenting just before the wrap,
    /// after a P-picture just past it, for a whole lap ahead. Every sample
    /// stays one frame on, its offset intact.
    #[test]
    fn a_b_frame_gop_straddling_the_wrap_stays_continuous() {
        const F: u64 = 3_600;
        const MASK: u64 = (1 << 33) - 1;
        // Display index of each decode position: I0 P3 B1 B2 P6 B4 B5.
        const ORDER: [u64; 7] = [0, 3, 1, 2, 6, 4, 5];
        for at in 0..7u64 {
            // Decode position `at` of the second GOP is the first past the wrap.
            let start = (1u64 << 33) - (7 + at) * F;
            let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
            let mut s = VideoSegmenter::new(v, 0.1);
            let idr = vec![vec![0x65, 0xB8]];
            let p = vec![vec![0x41, 0x00]];
            let mut cuts = Vec::new();
            let mut newest = 0;
            for n in 0..15u64 {
                let (gop, k) = (n / 7, n % 7);
                let d = if n == 14 { 0 } else { ORDER[k as usize] };
                let key = k == 0;
                let dts = start + n * F;
                let pts = start + (gop * 7 + d + 1) * F;
                let out = s.push(if key { &idr } else { &p }, Some(pts & MASK), pts - dts, key);
                if let Some(c) = out.completed_video_samples {
                    cuts.push(c);
                }
                let now = s.newest_pts_90k().expect("pushed");
                assert!(now >= newest && now <= start + 15 * F, "wrap at {at}: newest {now}");
                newest = now;
            }
            let (_, seg_base, samples) = cuts.pop().unwrap_or_else(|| panic!("wrap at {at}: no cut"));
            assert_eq!(seg_base, start + 7 * F, "wrap at {at}");
            assert!(samples.iter().all(|x| x.duration == F as u32), "wrap at {at}");
            let offsets: Vec<i32> = samples.iter().map(|x| x.composition_time_offset).collect();
            assert_eq!(offsets, [F as i32, 3 * F as i32, 0, 0, 3 * F as i32, 0, 0], "wrap at {at}");
        }
    }

    /// A segment carries its first sample's presentation time beside its
    /// decode time: the flow clock recognises a segment across renditions by
    /// it, and with B-frames the IDR decodes a frame before it presents, so
    /// the decode time differs from the all-intra proxy's.
    #[test]
    fn a_segment_carries_its_first_presentation_time() {
        const F: u64 = 3_600;
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 0.2);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        let base = 900_000u64;
        // I0 P3 B1 B2 P6 B4 B5, then the next IDR.
        let gop: [(u64, bool); 8] =
            [(0, true), (3, false), (1, false), (2, false), (6, false), (4, false), (5, false), (7, true)];
        let mut done = None;
        for (k, (d, key)) in gop.into_iter().enumerate() {
            let pts = base + (d + 1) * F;
            let dts = base + k as u64 * F;
            s.push(if key { &idr } else { &p }, Some(pts), pts - dts, key);
            if k == 0 {
                assert_eq!(s.open_segment_base_dts_90k(), Some(base));
                assert_eq!(s.open_segment_base_pts_90k(), Some(base + F));
            }
            if key && k > 0 {
                done = s.open_segment_base_pts_90k();
            }
        }
        assert_eq!(done, Some(base + 8 * F), "the next segment opens at its IDR's presentation");
        // And the closed one carries both.
        let mut s2 = VideoSegmenter::new(
            VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]),
            0.2,
        );
        let mut seg = None;
        for (k, (d, key)) in gop.into_iter().enumerate() {
            let pts = base + (d + 1) * F;
            let dts = base + k as u64 * F;
            if let Some(c) = s2.push(if key { &idr } else { &p }, Some(pts), pts - dts, key).completed_video {
                seg = Some(c);
            }
        }
        let seg = seg.expect("cut");
        assert_eq!(seg.base_dts_90k, base);
        assert_eq!(seg.base_pts_90k, base + F);
    }

    /// The step an unstamped picture is placed by is learned from the
    /// source's own stamps alone — the span between two over the pictures
    /// it covers: not from a held sample's one tick, not from a jump of
    /// seconds, and not from a picture it placed itself. A placement a jump
    /// would spread over seconds is left where it is.
    #[test]
    fn an_unstamped_picture_steps_by_a_learned_frame_only() {
        const F: u64 = 3_600;
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 60.0);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        s.push(&idr, Some(90_000), 0, true);
        // Nothing learned yet: one nominal frame.
        s.push(&p, None, 0, false);
        assert_eq!(s.samples.last().unwrap().dts, 90_000 + NOMINAL_FRAME_STEP_90K);
        // A stamp 1.2 s on: neither a frame learned nor the placed picture
        // spread over the gap.
        s.push(&p, Some(200_000), 0, false);
        assert_eq!(s.samples[1].dts, 90_000 + NOMINAL_FRAME_STEP_90K);
        assert_eq!(s.frame_step, None);
        s.push(&p, Some(200_000 + F), 0, false);
        // A held stamp (one tick on) and then a jump of ten seconds teach
        // nothing: the step stays one frame.
        s.push(&p, Some(200_000), 0, false);
        s.push(&p, Some(200_000 + 10 * 90_000), 0, false);
        s.push(&p, None, 0, false);
        let d: Vec<u64> = s.samples.iter().rev().take(2).map(|x| x.dts).collect();
        assert_eq!(d[0] - d[1], F, "{d:?}");
        // Placed pictures place the next by the same step.
        s.push(&p, None, 0, false);
        let d: Vec<u64> = s.samples.iter().rev().take(2).map(|x| x.dts).collect();
        assert_eq!(d[0] - d[1], F);
    }

    /// An offset past two seconds is clamped, so a sample never presents
    /// further from its decode time than the reorder tolerance allows for.
    #[test]
    fn a_composition_offset_is_clamped() {
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 60.0);
        s.push(&[vec![0x65, 0xB8]], Some(9_000_000), 10 * 90_000, true);
        let x = s.samples.last().unwrap();
        assert_eq!(x.pts - x.dts, MAX_COMPOSITION_OFFSET_90K);
        assert_eq!(x.pts, 9_000_000);
    }

    /// A picture whose PES carried no timestamp is placed a frame after the
    /// last decode time; fed its 0 it used to be a sample stepping back to
    /// the epoch. Before any timestamp there is nowhere to put it.
    #[test]
    fn an_unstamped_picture_follows_the_last_one() {
        const F: u64 = 3_600;
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 0.1);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        assert!(!s.push(&idr, None, 0, true).new_segment_started, "nowhere to put it yet");
        s.push(&idr, Some(90_000), 0, true);
        s.push(&p, Some(90_000 + F), 0, false);
        s.push(&p, None, 0, false);
        s.push(&p, None, 0, false);
        let out = s.push(&idr, Some(90_000 + 4 * F), 0, true);
        let (_, base, samples) = out.completed_video_samples.expect("the IDR cuts");
        assert_eq!(base, 90_000);
        assert_eq!(samples.len(), 4);
        assert!(samples.iter().all(|x| x.duration == F as u32), "{:?}", samples.iter().map(|x| x.duration).collect::<Vec<_>>());
    }

    /// A decode time that steps back within a reorder's reach — a broken
    /// stamp — is held one tick past the last, so no sample ends before it
    /// starts; a step back past that is a restart: the open segment closes,
    /// and the picture, which is no random-access point, waits for one
    /// (see `a_restart_closes_the_open_segment_and_the_next_opens_after_a_gap`).
    /// It used to go into the segment behind the held one, which ran 0
    /// ticks.
    #[test]
    fn decode_times_never_step_back_within_a_stream() {
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 10.0);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        s.push(&idr, Some(9_000_000), 0, true);
        s.push(&p, Some(9_003_600), 0, false);
        // DTS 9_000_000 again: held to 9_003_601.
        s.push(&p, Some(9_007_200), 7_200, false);
        let dts: Vec<u64> = s.samples.iter().map(|x| x.dts).collect();
        assert_eq!(dts, [9_000_000, 9_003_600, 9_003_601]);
        // A step back of a minute is a restart: the segment closes, its
        // last picture running a frame, and the picture waits.
        let out = s.push(&p, Some(9_000_000 - 5_400_000), 0, false);
        let restart = out.restart.expect("a restart");
        assert_eq!((restart.dts_90k, restart.last_dts_90k), (9_000_000 - 5_400_000, 9_003_601));
        assert!(!out.closed_at_cap());
        let (_, _, samples) = out.completed_video_samples.expect("the segment closes");
        let durations: Vec<u32> = samples.iter().map(|x| x.duration).collect();
        assert_eq!(durations, [3_600, 1, 3_600]);
        assert!(s.samples.is_empty() && s.awaiting_random_access());
    }

    #[test]
    fn video_segmenter_cuts_on_next_idr_after_target() {
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 2.0);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        s.push(&idr, Some(0), 0, true);
        for i in 1..60 {
            let pts = (i * 3000) as u64;
            assert!(s.push(&p, Some(pts), 0, false).completed_video.is_none(), "frame {i}");
        }
        let boundary_pts = 2 * 90_000;
        let outcome = s.push(&idr, Some(boundary_pts), 0, true);
        let seg = outcome.completed_video.expect("segment should cut here");
        assert_eq!(seg.sequence_number, 0);
        assert!(seg.duration_90k > 0);
        assert!(outcome.new_segment_started);
        assert_eq!(seg.kind, SegmentKind::Video);
        assert_eq!(s.samples.len(), 1);
    }

    /// An IDR less than a frame short of the target closes the segment: a
    /// 29.97 fps re-encode whose timeline lost 20 ms at a loop splice put its
    /// 60-frame tiling IDR 1 809 ticks under 2 s, and the segment ran on to
    /// the next — 3.98 s. An IDR a whole frame or more short still does not
    /// cut (25 fps: the 49th frame of a 2 s segment).
    #[test]
    fn an_idr_within_a_frame_of_the_target_closes_the_segment() {
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        let mut s = VideoSegmenter::new(v, 2.0);
        s.push(&idr, Some(0), 0, true);
        for i in 1..60u64 {
            // Frame 20 came 1 809 ticks early: the splice.
            let pts = i * 3_003 - if i >= 20 { 1_809 } else { 0 };
            assert!(s.push(&p, Some(pts), 0, false).completed_video.is_none(), "frame {i}");
        }
        let seg = s.push(&idr, Some(60 * 3_003 - 1_809), 0, true).completed_video.expect("cut at the tiling IDR");
        assert_eq!(seg.duration_90k, 178_371);

        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 2.0);
        s.push(&idr, Some(0), 0, true);
        for i in 1..49u64 {
            s.push(&p, Some(i * 3_600), 0, false);
        }
        assert!(s.push(&idr, Some(49 * 3_600), 0, true).completed_video.is_none(), "a frame short: no cut");
    }

    /// A track rotation cuts the open segment at the IDR that carries the new
    /// parameter sets, before that IDR is queued — so the segment that closes
    /// is all old-generation samples, stamped with the old generation, and
    /// the segment that opens is the first of the new one.
    ///
    /// Without the forced cut the samples either side of the change shared a
    /// segment, and the row that listed it named whichever init the output
    /// had adopted by the time it was written — the new one, so a player
    /// re-initialised its decoder from the new SPS and was fed the old
    /// slices. Reproduced the very fault the rotation exists to fix, on
    /// every rotation.
    #[test]
    fn a_rotation_cuts_at_its_idr_and_stamps_both_sides() {
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 2.0);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        s.push(&idr, Some(0), 0, true);
        for i in 1..10 {
            s.push(&p, Some((i * 3000) as u64), 0, false);
        }
        assert_eq!(s.generation(), 0);
        assert!(!s.open_segment_first_of_generation());

        // The change is noticed on a P-frame's worth of lookahead; nothing
        // happens until an IDR.
        s.rotate_track(VideoTrack::from_h264(vec![0x67, 0x64, 0x00, 0x1F], vec![0x68, 0xEE]));
        assert!(s.rotation_pending());
        let out = s.push(&p, Some(30_000), 0, false);
        assert!(out.completed_video.is_none());
        assert_eq!(s.generation(), 0);

        // Well short of the 2 s target, the IDR still cuts.
        let out = s.push(&idr, Some(33_000), 0, true);
        let seg = out.completed_video.expect("the rotation forces a cut");
        assert_eq!(seg.generation, 0, "the closed segment is the old generation");
        assert!(!seg.first_of_generation);
        assert_eq!(seg.duration_90k, 33_000);
        assert!(out.new_segment_started);
        assert!(!s.rotation_pending());
        assert_eq!(s.generation(), 1);
        assert_eq!(s.track.sps(), &[0x67, 0x64, 0x00, 0x1F]);
        assert!(s.open_segment_first_of_generation(), "the open segment is the first of the new one");
        assert_eq!(s.samples.len(), 1, "the IDR itself opens the new segment");

        // The next ordinary cut carries the mark, and only that one does.
        for i in 1..61 {
            s.push(&p, Some(33_000 + (i * 3000) as u64), 0, false);
        }
        let out = s.push(&idr, Some(33_000 + 2 * 90_000), 0, true);
        let seg = out.completed_video.expect("an ordinary cut");
        assert_eq!(seg.generation, 1);
        assert!(seg.first_of_generation);
        assert!(!s.open_segment_first_of_generation());
    }

    /// A wait for a random-access point (an input switch, edge#212) drops
    /// every access unit up to one with a timestamp of its own — a P
    /// picture, a random-access point with none — leaving the segmenter as
    /// it was, then cuts the open segment there although it is well short
    /// of the target and the track has not changed, and says how many it
    /// dropped. The segment it cuts holds the old pictures alone, the last
    /// running up to the random-access point.
    #[test]
    fn a_wait_drops_up_to_a_stamped_random_access_point_and_cuts_there() {
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 2.0);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        s.push(&idr, Some(0), 0, true);
        for i in 1..10 {
            s.push(&p, Some(i * 3_600), 0, false);
        }
        s.await_random_access();
        assert!(s.awaiting_random_access());
        let before = (s.samples.len(), s.last_decode, s.newest_pts, s.frame_step);
        for i in 10..20 {
            let out = s.push(&p, Some(i * 3_600), 0, false);
            assert!(out.completed_video.is_none() && !out.new_segment_started);
        }
        let out = s.push(&idr, None, 0, true);
        assert!(out.completed_video.is_none() && !out.new_segment_started, "no timestamp of its own");
        assert_eq!((s.samples.len(), s.last_decode, s.newest_pts, s.frame_step), before, "nothing moved");

        let out = s.push(&idr, Some(20 * 3_600), 0, true);
        assert_eq!(out.waited, Some(on_a_point(11, true)));
        let seg = out.completed_video.expect("the end of the wait cuts");
        assert_eq!(seg.duration_90k, 20 * 3_600, "the old pictures, the last running to the cut");
        let (_, _, samples) = out.completed_video_samples.unwrap();
        assert_eq!(samples.len(), 10);
        assert!(out.new_segment_started);
        assert_eq!(s.generation(), 0, "the same sets: no new generation");
        assert!(!s.awaiting_random_access());
        assert_eq!(s.samples.len(), 1, "the random-access point opens the new segment");
        let out = s.push(&p, Some(21 * 3_600), 0, false);
        assert_eq!(out.waited, None);
        assert_eq!(s.samples.len(), 2);
    }

    /// The random-access point a wait ended on keeps none of its leading
    /// pictures — those after it in decode order presenting before it — up
    /// to the next one, which keeps its own as ever; nor does an open-GOP
    /// point taken in the ordinary run of the stream lose its.
    #[test]
    fn the_leading_pictures_of_the_point_a_wait_ended_on_are_dropped() {
        const F: u64 = 3_600;
        let track = || VideoTrack::from_h265(vec![0x40, 0x01], vec![0x42, 0x01], vec![0x44, 0x01]);
        let cra = vec![vec![0x2A, 0x01]];
        let rasl = vec![vec![0x10, 0x01]];
        let trail = vec![vec![0x02, 0x01]];
        // An open GOP of six pictures presenting from frame `at` on, in
        // decode order: the CRA presenting two frames on, its two leading
        // pictures, then trailing pictures; each decodes a frame after the
        // last. How many of them it kept.
        let gop = |s: &mut VideoSegmenter, at: u64| {
            let mut kept = 0;
            for d in 0..6 {
                let (nalus, pts, key) = match d {
                    0 => (&cra, at + 2, true),
                    1 | 2 => (&rasl, at + d - 1, false),
                    _ => (&trail, at + d, false),
                };
                let before = s.last_decode;
                s.push(nalus, Some(pts * F), (pts + 2 - at - d) * F, key);
                kept += usize::from(s.last_decode != before);
            }
            kept
        };
        for waited in [false, true] {
            let mut s = VideoSegmenter::new(track(), 0.2);
            assert_eq!(gop(&mut s, 10), 6, "the first GOP: its leading pictures are its own");
            if waited {
                s.await_random_access();
            }
            let kept = if waited { 4 } else { 6 };
            assert_eq!(gop(&mut s, 16), kept, "waited {waited}: the GOP after the cut");
            assert_eq!(gop(&mut s, 22), 6, "waited {waited}: the next GOP keeps its own");
        }
    }

    // ── Seams: a random-access point stepping back (edge#212) ──────────

    /// A wait that ended on a random-access point, having dropped
    /// `access_units`.
    fn on_a_point(access_units: u32, discontinuity: bool) -> Waited {
        Waited { access_units, discontinuity, gap: None, ended_on: WaitEnd::RandomAccess }
    }

    fn h264_track() -> VideoTrack {
        VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE])
    }

    /// The decode and presentation times queued.
    fn queued(s: &VideoSegmenter) -> Vec<(u64, u64)> {
        s.samples.iter().map(|x| (x.dts, x.pts)).collect()
    }

    /// A random-access point stepping back — a splice, a switch to a source
    /// whose video lead is shorter, within the output timeline's own window —
    /// is a seam where the new source wins: the outgoing source's queued
    /// pictures from the first at or past it are dropped, it is taken at its
    /// own decode and presentation times, and the segment it closes ends at
    /// it, every sample a frame long. It and the pictures after it used to be
    /// held a tick past the last decode time until the source's own climbed
    /// past it: the segment ended on a 1-tick sample, and five more followed.
    #[test]
    fn a_random_access_point_stepping_back_trims_the_outgoing_tail() {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        let mut s = VideoSegmenter::new(h264_track(), 0.1);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        s.push(&idr, Some(BASE), 0, true);
        for i in 1..10 {
            s.push(&p, Some(BASE + i * F), 0, false);
        }
        // Back to frame 5: frames 5 to 9 of the outgoing source overlap it.
        let out = s.push(&idr, Some(BASE + 5 * F), 0, true);
        assert_eq!(
            out.seam,
            Some(Seam {
                step_90k: 4 * F,
                dts_90k: BASE + 5 * F,
                pts_90k: BASE + 5 * F,
                last_dts_90k: BASE + 9 * F,
                resolved: SeamResolved::Trimmed { pictures: 5 },
            })
        );
        let (_, base, samples) = out.completed_video_samples.expect("the target has passed: a cut");
        assert_eq!(base, BASE);
        assert_eq!(samples.len(), 5, "frames 0 to 4 of the outgoing source");
        assert!(samples.iter().all(|x| x.duration == F as u32), "the last runs to the point");
        assert_eq!(queued(&s), [(BASE + 5 * F, BASE + 5 * F)], "the point, at its own times");
        assert_eq!(s.newest_pts_90k(), Some(BASE + 5 * F), "where the picture is now");
        for i in 6..11 {
            assert!(s.push(&p, Some(BASE + i * F), 0, false).seam.is_none());
        }
        let out = s.push(&idr, Some(BASE + 11 * F), 0, true);
        let (_, base, samples) = out.completed_video_samples.expect("a cut");
        assert_eq!(base, BASE + 5 * F);
        assert_eq!(samples.len(), 6);
        assert!(samples.iter().all(|x| x.duration == F as u32), "no sample of one tick");
        assert!(samples[0].is_sync && samples[0].composition_time_offset == 0);
    }

    /// The pictures kept at a seam are a decode-order prefix, so each keeps
    /// the pictures it references, and every one of them decodes and
    /// presents before the random-access point, which keeps its own
    /// composition offset — here a larger one than the outgoing source's, so
    /// it steps back three frames in decode order and one in presentation.
    /// Held, it was written a tick past the last decode time with its
    /// presentation raised to match: an offset of one tick.
    #[test]
    fn a_seam_into_b_frames_keeps_a_decodable_prefix() {
        const F: u64 = 3_600;
        let base = 900_000u64;
        let mut s = VideoSegmenter::new(h264_track(), 60.0);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        // I0 P3 B1 B2 P6 B4 B5: the display index of each decode position.
        for (k, d) in [0u64, 3, 1, 2, 6, 4, 5].into_iter().enumerate() {
            let (pts, dts) = (base + (d + 1) * F, base + k as u64 * F);
            s.push(if k == 0 { &idr } else { &p }, Some(pts), pts - dts, k == 0);
        }
        let (pts, dts) = (base + 6 * F, base + 3 * F);
        let out = s.push(&idr, Some(pts), pts - dts, true);
        let seam = out.seam.expect("a seam");
        assert_eq!(seam.resolved, SeamResolved::Trimmed { pictures: 4 }, "B2 P6 B4 B5");
        assert_eq!(seam.step_90k, 3 * F);
        let kept = queued(&s);
        let want = [(base, base + F), (base + F, base + 4 * F), (base + 2 * F, base + 2 * F)];
        assert_eq!(kept[..3], want, "I0 P3 B1");
        assert_eq!(kept[3], (dts, pts), "the point, at its own times");
        assert!(kept[..3].iter().all(|&(d, p)| d < dts && p < pts));
        s.push(&p, Some(base + 7 * F), 0, false);
        let d: Vec<u64> = s.samples.iter().map(|x| x.dts).collect();
        assert!(d.windows(2).all(|w| w[1] > w[0]), "{d:?}");
    }

    /// Where the overlap reaches media already released — a low-latency part
    /// drained, or the open segment's first picture, where the segment
    /// before it ends — nothing queued is dropped. The random-access point
    /// is, and every access unit after it until a random-access point past
    /// everything queued, which ends the wait without a cut and drops its
    /// own leading pictures. The outgoing source's last picture runs up to
    /// it: held, not a tick.
    #[test]
    fn a_seam_reaching_released_media_waits_for_a_random_access_point_past_it() {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        // Low latency: frames 0 to 4 drained as a part.
        let mut s = VideoSegmenter::new(h264_track(), 60.0);
        s.push(&idr, Some(BASE), 0, true);
        for i in 1..10 {
            s.push(&p, Some(BASE + i * F), 0, false);
        }
        assert!(s.take_pending_chunk(0, 5 * F, 0).is_some());
        let before = queued(&s);
        assert_eq!(before.len(), 5);
        let out = s.push(&idr, Some(BASE + 3 * F), 0, true);
        assert_eq!(out.seam.map(|x| x.resolved), Some(SeamResolved::Gated));
        assert!(s.awaiting_random_access());
        for i in 4..9 {
            s.push(&p, Some(BASE + i * F), 0, false);
        }
        let out = s.push(&idr, Some(BASE + 9 * F), 0, true);
        assert!(out.seam.is_none() && out.waited.is_none(), "not past the newest picture");
        assert_eq!(queued(&s), before, "nothing of the new source, nothing of the old dropped");
        assert_eq!(s.newest_pts_90k(), Some(BASE + 9 * F));
        // Past it, presenting two frames after it decodes; then a leading
        // picture, presenting before it, and a trailing one.
        let out = s.push(&idr, Some(BASE + 14 * F), 2 * F, true);
        assert_eq!(out.waited, Some(on_a_point(7, false)));
        assert!(!out.new_segment_started, "a seam's wait cuts nothing");
        s.push(&p, Some(BASE + 13 * F), 0, false);
        s.push(&p, Some(BASE + 15 * F), F, false);
        let after = [(BASE + 12 * F, BASE + 14 * F), (BASE + 14 * F, BASE + 15 * F)];
        assert_eq!(&queued(&s)[5..], after, "the point and its trailing picture");
        s.rotate_track(h264_track());
        let out = s.push(&idr, Some(BASE + 20 * F), 0, true);
        let (_, _, samples) = out.completed_video_samples.expect("the rotation cuts");
        let durations: Vec<u32> = samples.iter().map(|x| x.duration).collect();
        let f = F as u32;
        assert_eq!(durations, [f, f, f, f, 3 * f, 2 * f, 6 * f], "frame 9 held to the point");

        // Standard: the segment open since frame 5, which the one before it
        // ends at.
        let mut s = VideoSegmenter::new(h264_track(), 0.1);
        s.push(&idr, Some(BASE), 0, true);
        for i in 1..5 {
            s.push(&p, Some(BASE + i * F), 0, false);
        }
        assert!(s.push(&idr, Some(BASE + 5 * F), 0, true).completed_video.is_some());
        for i in 6..10 {
            s.push(&p, Some(BASE + i * F), 0, false);
        }
        let out = s.push(&idr, Some(BASE + 4 * F), 0, true);
        assert_eq!(out.seam.map(|x| x.resolved), Some(SeamResolved::Gated));
        assert!(out.completed_video.is_none());
        assert_eq!(queued(&s).len(), 5);
    }

    /// A picture drained as a part stays published whatever the pictures
    /// still queued present at: a random-access point decoding past all of
    /// them but presenting before a drained one waits too, rather than
    /// present before a picture a player already has.
    #[test]
    fn a_seam_behind_a_drained_picture_waits() {
        const F: u64 = 3_600;
        let base = 900_000u64;
        let mut s = VideoSegmenter::new(h264_track(), 60.0);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        // I0 P3 B1 B2 P6 B4 B5.
        for (k, d) in [0u64, 3, 1, 2, 6, 4, 5].into_iter().enumerate() {
            let (pts, dts) = (base + (d + 1) * F, base + k as u64 * F);
            s.push(if k == 0 { &idr } else { &p }, Some(pts), pts - dts, k == 0);
        }
        // The part takes I0 to P6; B4 and B5, presenting before P6, stay.
        assert!(s.take_pending_chunk(0, 5 * F, 0).is_some());
        assert_eq!(queued(&s).len(), 2);
        // Decoding after B5, presenting between B5 and the drained P6.
        let (pts, dts) = (base + 6 * F + F / 2, base + 6 * F + F / 4);
        let out = s.push(&idr, Some(pts), pts - dts, true);
        assert_eq!(out.seam.map(|x| x.resolved), Some(SeamResolved::Gated));
        assert_eq!(queued(&s).len(), 2, "not queued: it would present before P6");
    }

    /// The step from the outgoing source's last picture to the random-access
    /// point that ends a seam's wait spans what the wait dropped: it is not
    /// learned as a frame, and an unstamped picture after the point is placed
    /// a frame of the source's own on, not that step.
    #[test]
    fn the_step_across_a_seams_wait_is_not_learned_as_a_frame() {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        let mut s = VideoSegmenter::new(h264_track(), 60.0);
        s.push(&idr, Some(BASE), 0, true);
        for i in 1..10 {
            s.push(&p, Some(BASE + i * F), 0, false);
        }
        assert!(s.take_pending_chunk(0, 5 * F, 0).is_some());
        s.push(&idr, Some(BASE + 3 * F), 0, true);
        assert!(s.awaiting_random_access());
        let out = s.push(&idr, Some(BASE + 11 * F), 0, true);
        assert!(out.waited.is_some());
        s.push(&p, None, 0, false);
        assert_eq!(queued(&s).last(), Some(&(BASE + 12 * F, BASE + 12 * F)));
    }

    /// A seam's random-access point drops its leading pictures — an HEVC
    /// CRA's RASL pictures, which reference the outgoing source's pictures,
    /// or pictures the source sent before it — and keeps its trailing ones.
    /// A random-access point in the ordinary run of the stream after it
    /// keeps its own.
    #[test]
    fn the_leading_pictures_of_a_seam_random_access_point_are_dropped() {
        const F: u64 = 3_600;
        let base = 900_000u64;
        let track = VideoTrack::from_h265(vec![0x40, 0x01], vec![0x42, 0x01], vec![0x44, 0x01]);
        let mut s = VideoSegmenter::new(track, 60.0);
        let cra = vec![vec![0x2A, 0x01]];
        let rasl = vec![vec![0x10, 0x01]];
        let trail = vec![vec![0x02, 0x01]];
        s.push(&cra, Some(base), 0, true);
        for i in 1..10 {
            s.push(&trail, Some(base + i * F), 0, false);
        }
        // Decoding at frame 5, presenting at 8: two leading pictures, then
        // trailing ones.
        let at = |d: u64, p: u64| (Some(base + p * F), (p - d) * F);
        let gop = |s: &mut VideoSegmenter, from: u64| {
            for (k, (d, p)) in [(0, 3), (1, 1), (2, 2), (3, 4), (4, 5)].into_iter().enumerate() {
                let (pts, off) = at(from + d, from + p);
                let au = match k {
                    0 => &cra,
                    1 | 2 => &rasl,
                    _ => &trail,
                };
                s.push(au, pts, off, k == 0);
            }
        };
        gop(&mut s, 5);
        let presented: Vec<u64> = s.samples.iter().map(|x| (x.pts - base) / F).collect();
        assert_eq!(presented, [0, 1, 2, 3, 4, 8, 9, 10], "5 to 9 trimmed, the leading two dropped");
        gop(&mut s, 11);
        let presented: Vec<u64> = s.samples.iter().skip(8).map(|x| (x.pts - base) / F).collect();
        assert_eq!(presented, [14, 12, 13, 15, 16], "the next point keeps its own");
    }

    /// A rotation pending at a seam that waits is not taken by the point
    /// dropped: it waits for the random-access point that ends the wait,
    /// which cuts there and opens the new generation.
    #[test]
    fn a_rotation_waits_for_the_random_access_point_a_seam_accepts() {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        let mut s = VideoSegmenter::new(h264_track(), 0.1);
        s.push(&idr, Some(BASE), 0, true);
        for i in 1..5 {
            s.push(&p, Some(BASE + i * F), 0, false);
        }
        s.push(&idr, Some(BASE + 5 * F), 0, true);
        for i in 6..10 {
            s.push(&p, Some(BASE + i * F), 0, false);
        }
        s.rotate_track(VideoTrack::from_h264(vec![0x67, 0x64, 0x00, 0x1F], vec![0x68, 0xEE]));
        let out = s.push(&idr, Some(BASE + 4 * F), 0, true);
        assert_eq!(out.seam.map(|x| x.resolved), Some(SeamResolved::Gated));
        assert!(out.completed_video.is_none());
        assert!(s.rotation_pending());
        assert_eq!(s.generation(), 0);
        for i in 5..12 {
            s.push(&p, Some(BASE + i * F), 0, false);
        }
        let out = s.push(&idr, Some(BASE + 12 * F), 0, true);
        let seg = out.completed_video.expect("the rotation cuts at the point the wait ends on");
        assert_eq!(seg.generation, 0);
        assert_eq!(seg.duration_90k, 7 * F, "frames 5 to 9, the last held to the point");
        assert_eq!(s.generation(), 1);
        assert!(s.open_segment_first_of_generation());
    }

    /// A picture that is not a random-access point stepping back — a lone
    /// broken stamp — is still held a tick past the last, after a seam as
    /// before it.
    #[test]
    fn a_broken_stamp_on_a_non_random_access_picture_is_still_held() {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        let mut s = VideoSegmenter::new(h264_track(), 60.0);
        s.push(&idr, Some(BASE), 0, true);
        for i in 1..10 {
            s.push(&p, Some(BASE + i * F), 0, false);
        }
        let out = s.push(&idr, Some(BASE + 5 * F), 0, true);
        assert!(matches!(out.seam.map(|x| x.resolved), Some(SeamResolved::Trimmed { .. })));
        s.push(&p, Some(BASE + 6 * F), 0, false);
        // Presenting after the point (one before it would be a leading
        // picture of it, dropped), decoding behind the last.
        let out = s.push(&p, Some(BASE + 7 * F), 2 * F, false);
        assert!(out.seam.is_none());
        assert_eq!(queued(&s).last(), Some(&(BASE + 6 * F + 1, BASE + 7 * F)));
        assert_eq!(s.samples.len(), 8);
    }

    /// A stream discontinuity's wait that ends on a random-access point
    /// stepping back trims as any seam and cuts there; one whose point steps
    /// back behind released media waits on for a point past it, and cuts
    /// there, the access units dropped counted across both.
    #[test]
    fn a_wait_after_a_discontinuity_meets_a_seam() {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        for behind_the_segment in [false, true] {
            let mut s = VideoSegmenter::new(h264_track(), 60.0);
            s.push(&idr, Some(BASE), 0, true);
            for i in 1..10 {
                s.push(&p, Some(BASE + i * F), 0, false);
            }
            s.await_random_access();
            s.push(&p, Some(BASE + 2 * F), 0, false);
            let at = if behind_the_segment { BASE - 2 * F } else { BASE + 3 * F };
            let out = s.push(&idr, Some(at), 0, true);
            if !behind_the_segment {
                assert_eq!(out.waited, Some(on_a_point(1, true)));
                let trimmed = Some(SeamResolved::Trimmed { pictures: 7 });
                assert_eq!(out.seam.map(|x| x.resolved), trimmed);
                let (_, _, samples) = out.completed_video_samples.expect("the wait's cut");
                assert_eq!(samples.len(), 3);
                assert!(samples.iter().all(|x| x.duration == F as u32));
                continue;
            }
            assert_eq!(out.seam.map(|x| x.resolved), Some(SeamResolved::Gated));
            assert!(out.waited.is_none() && s.awaiting_random_access());
            s.push(&idr, Some(BASE + 8 * F), 0, true);
            let out = s.push(&idr, Some(BASE + 11 * F), 0, true);
            assert_eq!(out.waited, Some(on_a_point(3, true)));
            let (_, _, samples) = out.completed_video_samples.expect("the wait's cut");
            assert_eq!(samples.len(), 10);
            assert_eq!(samples[9].duration, 2 * F as u32, "frame 9 held to the point");
        }
    }

    /// A seam whose two frame grids do not line up leaves the last picture
    /// kept whatever is left of its frame before the point. Under a quarter
    /// of a frame it goes too, and the picture before it runs that much
    /// over a frame; a quarter or more stays. Kept, it was a sample down to
    /// one tick. Where the picture to go is the first queued, the overlap
    /// reaches released media after all, and the point waits.
    #[test]
    fn a_seam_leaves_no_sample_under_a_quarter_of_a_frame() {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        let f = F as u32;
        for (extra, trimmed, durations) in [
            (100, 6, vec![f, f, f, f + 100]),
            (1, 6, vec![f, f, f, f + 1]),
            (899, 6, vec![f, f, f, f + 899]),
            (900, 5, vec![f, f, f, f, 900]),
            (1_800, 5, vec![f, f, f, f, 1_800]),
        ] {
            let mut s = VideoSegmenter::new(h264_track(), 0.1);
            s.push(&idr, Some(BASE), 0, true);
            for i in 1..10 {
                s.push(&p, Some(BASE + i * F), 0, false);
            }
            let out = s.push(&idr, Some(BASE + 4 * F + extra), 0, true);
            let seam = out.seam.expect("a seam");
            assert_eq!(seam.resolved, SeamResolved::Trimmed { pictures: trimmed }, "{extra}");
            let (_, _, samples) = out.completed_video_samples.expect("a cut");
            let got: Vec<u32> = samples.iter().map(|x| x.duration).collect();
            assert_eq!(got, durations, "{extra}");
        }
        // The segment open since frame 5: the picture to go is its first.
        let mut s = VideoSegmenter::new(h264_track(), 0.1);
        s.push(&idr, Some(BASE), 0, true);
        for i in 1..5 {
            s.push(&p, Some(BASE + i * F), 0, false);
        }
        assert!(s.push(&idr, Some(BASE + 5 * F), 0, true).completed_video.is_some());
        for i in 6..10 {
            s.push(&p, Some(BASE + i * F), 0, false);
        }
        let before = queued(&s);
        let out = s.push(&idr, Some(BASE + 5 * F + 100), 0, true);
        assert_eq!(out.seam.map(|x| x.resolved), Some(SeamResolved::Gated));
        assert_eq!(queued(&s), before);
    }

    /// A source stamping one picture in a few (here its random-access points
    /// alone, or every third picture) at 50 fps: the pictures between its
    /// stamps are placed the nominal frame apart, ahead of its own, until
    /// its next stamp places them again, and its next random-access point is
    /// no seam — no picture is dropped, and on the low-latency path no wait
    /// either. Judged against the placed pictures, before they were placed
    /// again, every point was a seam that dropped up to 40 % of the source's
    /// pictures, and on the low-latency path every other GOP whole
    /// (edge#212's first seam rule); see
    /// `a_point_behind_pictures_placed_by_a_frame_the_source_left_is_no_seam`
    /// for pictures no stamp can place again.
    #[test]
    fn placed_pictures_running_ahead_of_a_source_make_no_seam() {
        const F: u64 = 1_800;
        const GOP: u64 = 50;
        const BASE: u64 = 9_000_000;
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        for stamp_every in [GOP, 3] {
            for low_latency in [false, true] {
                let mut s = VideoSegmenter::new(h264_track(), 60.0);
                let mut drained = 0;
                for g in 0..8 {
                    for i in 0..GOP {
                        let frame = g * GOP + i;
                        let pts = (i % stamp_every == 0).then_some(BASE + frame * F);
                        let out = s.push(if i == 0 { &idr } else { &p }, pts, 0, i == 0);
                        assert!(out.seam.is_none(), "{stamp_every} {low_latency}: frame {frame}");
                        assert!(out.waited.is_none() && !s.awaiting_random_access());
                        if low_latency && i % 10 == 9 {
                            let n = s.samples.len();
                            if s.take_pending_chunk(0, 8 * F, 1).is_some() {
                                drained += n - s.samples.len();
                            }
                        }
                    }
                }
                let published_or_queued = drained + s.samples.len();
                assert_eq!(published_or_queued, 8 * GOP as usize, "{stamp_every} {low_latency}");
            }
        }
    }

    /// Pictures placed by a frame the source has since left — faster now,
    /// stamping only its random-access points — and drained as low-latency
    /// parts, so no stamp can place them again, run ahead of the source, and
    /// its next random-access point lands behind them. That is the placement
    /// running ahead, not a seam: the point is judged against what the
    /// source stamped, held past the placed pictures, and nothing is
    /// dropped. Judged against the placed pictures, it was a seam, and the
    /// source's video waited (edge#212's first seam rule).
    #[test]
    fn a_point_behind_pictures_placed_by_a_frame_the_source_left_is_no_seam() {
        const BASE: u64 = 9_000_000;
        let (idr, p) = (unit(true, 2), unit(false, 2));
        let mut s = VideoSegmenter::new(h264_track(), 60.0);
        // 25 fps, every picture stamped: a frame of 3 600 ticks.
        s.push(&idr, Some(BASE), 0, true);
        s.push(&p, Some(BASE + 3_600), 0, false);
        // Then 50 fps, its random-access points alone stamped: eight placed
        // 3 600 apart, all but the last two drained.
        for _ in 0..8 {
            s.push(&p, None, 0, false);
        }
        assert!(s.take_pending_chunk(0, 8 * 3_600, 0).is_some());
        assert_eq!(queued(&s), [(BASE + 28_800, BASE + 28_800), (BASE + 32_400, BASE + 32_400)]);
        let at = BASE + 3_600 + 9 * 1_800;
        let out = s.push(&idr, Some(at), 0, true);
        assert!(out.seam.is_none() && out.restart.is_none() && !s.awaiting_random_access());
        assert_eq!(queued(&s).last(), Some(&(BASE + 32_401, BASE + 32_401)), "held past them");
        assert_eq!(s.frame_step, Some(1_800), "the source's new frame, from its stamps");
    }

    /// A low-latency segmenter whose frames 0 to 4 have gone out as a part,
    /// 5 to 9 queued, and a seam at frame 3 waiting for a point past frame 9.
    fn waiting_past_a_seam(target_duration_secs: f64) -> VideoSegmenter {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        let mut s = VideoSegmenter::new(h264_track(), target_duration_secs);
        s.push(&[vec![0x65, 0xB8]], Some(BASE), 0, true);
        for i in 1..10 {
            s.push(&[vec![0x41, 0x00]], Some(BASE + i * F), 0, false);
        }
        assert!(s.take_pending_chunk(0, 5 * F, 0).is_some());
        let out = s.push(&[vec![0x65, 0xB8]], Some(BASE + 3 * F), 0, true);
        assert_eq!(out.seam.map(|x| x.resolved), Some(SeamResolved::Gated));
        assert!(s.awaiting_past_a_seam());
        s
    }

    /// An H.264 picture carrying a gradual-refresh recovery point (count 4),
    /// as an intra-refresh encoder sends one each refresh period.
    fn gradual_refresh() -> Vec<Vec<u8>> {
        vec![vec![0x09, 0xF0], vec![0x06, 0x06, 0x02, 0x28, 0x40, 0x80], vec![0x41, 0x00]]
    }

    /// A seam's wait ends on an H.264 gradual-refresh recovery point past
    /// the media the seam left, appended to the open segment with no cut:
    /// an intra-refresh encoder restarted behind the picture published sends
    /// no random-access point after the IDR the seam dropped, and waited on
    /// for one alone its video stopped for good. Not one short of that
    /// media; not a wait a stream discontinuity met, which cuts where it
    /// ends; not while a rotation waits for a random-access point to apply
    /// its sets at.
    #[test]
    fn a_seams_wait_ends_on_a_gradual_refresh_point_past_it() {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        let p = vec![vec![0x41, 0x00]];
        assert!(super::super::nalu::h264_is_gradual_refresh(&gradual_refresh()));
        let mut s = waiting_past_a_seam(60.0);
        let before = queued(&s);
        assert!(s.push(&gradual_refresh(), Some(BASE + 8 * F), 0, false).waited.is_none());
        assert!(s.push(&p, Some(BASE + 10 * F), 0, false).waited.is_none(), "no recovery point");
        let out = s.push(&gradual_refresh(), Some(BASE + 11 * F), 0, false);
        let ended = Waited {
            access_units: 3,
            discontinuity: false,
            gap: None,
            ended_on: WaitEnd::GradualRefresh,
        };
        assert_eq!(out.waited, Some(ended));
        assert!(!out.new_segment_started && !s.awaiting_random_access());
        s.push(&p, Some(BASE + 12 * F), 0, false);
        let after = [(BASE + 11 * F, BASE + 11 * F), (BASE + 12 * F, BASE + 12 * F)];
        assert_eq!(queued(&s), [before.as_slice(), after.as_slice()].concat());
        assert!(!s.samples[5].is_sync, "not a sync sample");
        s.rotate_track(h264_track());
        let out = s.push(&[vec![0x65, 0xB8]], Some(BASE + 13 * F), 0, true);
        let (_, _, samples) = out.completed_video_samples.expect("the rotation cuts");
        let durations: Vec<u32> = samples.iter().map(|x| x.duration).collect();
        let f = F as u32;
        assert_eq!(durations, [f, f, f, f, 2 * f, f, f], "frame 9 held to the point");

        // A stream discontinuity met the wait: a random-access point alone.
        let mut s = waiting_past_a_seam(60.0);
        s.await_random_access();
        assert!(s.push(&gradual_refresh(), Some(BASE + 11 * F), 0, false).waited.is_none());
        let out = s.push(&[vec![0x65, 0xB8]], Some(BASE + 12 * F), 0, true);
        assert_eq!(out.waited, Some(on_a_point(2, true)));

        // A rotation waits: a random-access point alone.
        let mut s = waiting_past_a_seam(60.0);
        s.rotate_track(h264_track());
        assert!(s.push(&gradual_refresh(), Some(BASE + 11 * F), 0, false).waited.is_none());
        let out = s.push(&[vec![0x65, 0xB8]], Some(BASE + 12 * F), 0, true);
        assert_eq!(out.waited, Some(on_a_point(2, false)));
        assert!(out.completed_video.is_some(), "the rotation cuts there");
    }

    /// A seam's wait on a source that sends neither a random-access point
    /// nor a gradual-refresh recovery point past the media the seam left —
    /// an HEVC intra-refresh encoder, or one sending no recovery-point
    /// message — ends on the first picture once the source's decode time has
    /// run the random-access watch's threshold (max(10 s, three segments))
    /// past the point the seam dropped, appended with no cut. A wait a
    /// stream discontinuity met does not.
    #[test]
    fn a_seams_wait_ends_on_any_picture_past_its_limit() {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        let p = vec![vec![0x41, 0x00]];
        // One-second segments: a ten-second limit, 250 frames past frame 3.
        for discontinuity in [false, true] {
            let mut s = waiting_past_a_seam(1.0);
            if discontinuity {
                s.await_random_access();
            }
            for i in 10..253 {
                let out = s.push(&p, Some(BASE + i * F), 0, false);
                assert!(out.waited.is_none(), "{discontinuity}: frame {i}");
            }
            let out = s.push(&p, Some(BASE + 253 * F), 0, false);
            if discontinuity {
                assert!(out.waited.is_none() && s.awaiting_random_access());
                continue;
            }
            let ended = Waited {
                access_units: 244,
                discontinuity: false,
                gap: None,
                ended_on: WaitEnd::Limit,
            };
            assert_eq!(out.waited, Some(ended));
            assert!(!out.new_segment_started);
            assert_eq!(queued(&s).last(), Some(&(BASE + 253 * F, BASE + 253 * F)));
        }
    }

    /// A random-access point three seconds or more behind the last decode
    /// time is a restart, as the end of a seam's wait takes it — though it
    /// is less than that behind the newest time the source stamped, its
    /// pictures placed without one having run ahead: the segment they are in
    /// closes, and the point opens the next at its own times, after a gap.
    /// Judged a seam against the stamps alone, it waited, and the wait's end
    /// took the next point as a restart only for the seam rule to wait on it
    /// again. Less than that behind the placed pictures it is still a seam.
    #[test]
    fn a_point_a_restart_behind_placed_pictures_is_not_a_seam() {
        const BASE: u64 = 9_000_000;
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        for (placed, seam) in [(100, false), (20, true)] {
            let mut s = VideoSegmenter::new(h264_track(), 60.0);
            s.push(&idr, Some(BASE), 0, true);
            for _ in 0..placed {
                s.push(&p, None, 0, false);
            }
            // Half a second behind the stamp; 300 300 or 60 060 ticks more
            // behind the last picture placed.
            let out = s.push(&idr, Some(BASE - 45_000), 0, true);
            assert_eq!(out.seam.is_some(), seam, "{placed}");
            assert_eq!(out.restart.is_some(), !seam, "{placed}");
            assert_eq!(s.awaiting_random_access(), seam, "{placed}");
            if !seam {
                let closed = out.completed_video.expect("the restart closes the segment");
                assert_eq!(closed.duration_90k, (placed + 1) * NOMINAL_FRAME_STEP_90K);
                assert!(out.new_segment_started && s.open_segment_after_gap());
                assert_eq!(queued(&s), [(BASE - 45_000, BASE - 45_000)]);
            }
        }
    }

    /// The leading-picture rule a seam arms ends once a picture presents
    /// past any leading picture's reach, not only at the next random-access
    /// point, which a source may never send (an intra-refresh encoder after
    /// its one IDR). Held to the next point, the rule dropped every picture
    /// presenting within two seconds before the seam's point a lap of the
    /// 33-bit clock later.
    #[test]
    fn the_leading_picture_rule_ends_past_its_reach_without_another_point() {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        const LAP: u64 = 1 << 33;
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        let mut s = VideoSegmenter::new(h264_track(), 60.0);
        s.push(&idr, Some(BASE), 0, true);
        for i in 1..10 {
            s.push(&p, Some(BASE + i * F), 0, false);
        }
        let rap = BASE + 5 * F;
        let out = s.push(&idr, Some(rap), 0, true);
        assert!(matches!(out.seam.map(|x| x.resolved), Some(SeamResolved::Trimmed { .. })));
        // Three seconds of pictures after the point, then the clock run on
        // round its lap in jumps, to a frame before the point.
        let mut at = rap;
        for _ in 0..75 {
            at += F;
            s.push(&p, Some(at), 0, false);
        }
        let target = rap + LAP - F;
        while at < target {
            at = (at + (1 << 30)).min(target);
            s.push(&p, Some(at & (LAP - 1)), 0, false);
        }
        let last = s.samples.last().map(|x| x.pts);
        assert_eq!(last, Some(target), "not dropped as a leading picture");
    }

    /// A restart's generation bump marks nothing: the join to the restored
    /// rows is the restore discontinuity's to tag, and the segment open at
    /// the bump continues whatever own rows precede it.
    #[test]
    fn a_restart_bump_does_not_mark_the_open_segment() {
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 2.0);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        s.push(&idr, Some(0), 0, true);
        // 59 frames after each IDR, so the next IDR is the 60th: one more
        // would share the IDR's timestamp.
        for i in 1..60 {
            s.push(&p, Some((i * 3000) as u64), 0, false);
        }
        let a = s.push(&idr, Some(2 * 90_000), 0, true).completed_video.expect("A");
        assert_eq!(a.generation, 0);
        s.bump_generation();
        assert!(!s.open_segment_first_of_generation());
        for i in 1..60 {
            s.push(&p, Some(2 * 90_000 + (i * 3000) as u64), 0, false);
        }
        let b = s.push(&idr, Some(4 * 90_000), 0, true).completed_video.expect("B");
        assert_eq!(b.generation, 1);
        assert!(!b.first_of_generation);
        assert_eq!(b.codec, VideoCodec::H264);
        assert_eq!(b.first_pending_dts_90k, 2 * 90_000, "nothing was drained: the tail is the segment");
        assert_eq!(s.newest_pts_90k(), Some(4 * 90_000));
    }

    /// On the low-latency path chunks are drained as they fill, so what the
    /// cut carries is the tail — and its own first DTS, which is where the
    /// final chunk's `tfdt` has to point.
    #[test]
    fn the_cut_carries_the_tails_own_first_dts() {
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 2.0);
        let idr = vec![vec![0x65, 0xB8]];
        let p = vec![vec![0x41, 0x00]];
        s.push(&idr, Some(0), 0, true);
        for i in 1..50 {
            s.push(&p, Some((i * 3600) as u64), 0, false); // 25 fps
        }
        // 500 ms chunks: three go out, at frames 0..13, 13..26, 26..39.
        let mut drained = 0;
        while s.take_pending_chunk(0, 45_000, drained).is_some() {
            drained += 1;
        }
        assert_eq!(drained, 3);
        let tail_first = s.samples[0].dts;
        assert_eq!(tail_first, 39 * 3600);
        let seg = s.push(&idr, Some(50 * 3600), 0, true).completed_video.expect("the cut");
        assert_eq!(seg.first_pending_dts_90k, tail_first);
        assert_eq!(seg.base_dts_90k, 0, "the segment still starts where it started");
        let tail: u64 = seg.duration_90k;
        assert_eq!(tail, 50 * 3600);
    }

    /// A rotation requested before any segment is open has nothing to cut:
    /// the first IDR opens generation 1 directly.
    #[test]
    fn a_rotation_before_the_first_idr_opens_the_new_generation() {
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 2.0);
        s.rotate_track(VideoTrack::from_h264(vec![0x67, 0x64, 0x00, 0x1F], vec![0x68, 0xEE]));
        let out = s.push(&[vec![0x65, 0xB8]], Some(0), 0, true);
        assert!(out.completed_video.is_none());
        assert!(out.new_segment_started);
        assert_eq!(s.generation(), 1);
    }

    /// The segment that just closed ends exactly where the open one begins.
    ///
    /// This identity is what dates a closed low-latency row: the row is built
    /// after `push()` has already moved the segmenter on, so the length it
    /// advertises — and the length the flow clock is steered with — is
    /// `open_segment_base_dts_90k()` minus the closed segment's own base. It
    /// had no test caller anywhere, on either side of the subtraction, while
    /// the whole of `closed_ll_entry` rested on it.
    ///
    /// A 1.5 s GOP against a 2 s target is the case that matters: the
    /// segmenter cuts on the first IDR at or *past* the target, so the segment
    /// runs 3 s and the configured 2 s is not its length. Passing the nominal
    /// figure instead dated every row a second early, permanently.
    #[test]
    fn the_open_segment_begins_where_the_closed_one_ended() {
        let v = VideoTrack::from_h264(vec![0x67, 0x42, 0xC0, 0x1E], vec![0x68, 0xCE]);
        let mut s = VideoSegmenter::new(v, 2.0);
        let idr = vec![vec![0x65, 0xB8]];

        // Nothing is open before the first IDR, and the caller must be able to
        // tell that apart from a segment that starts at zero.
        assert_eq!(s.open_segment_base_dts_90k(), None);

        let gop = 90_000 + 45_000; // 1.5 s
        s.push(&idr, Some(0), 0, true);
        assert_eq!(s.open_segment_base_dts_90k(), Some(0));
        // 1.5 s in: past a GOP, short of the 2 s target, so no cut.
        assert!(s.push(&idr, Some(gop), 0, true).completed_video.is_none());
        assert_eq!(s.open_segment_base_dts_90k(), Some(0));

        // 3 s in: the first IDR at or past the target closes the segment.
        let seg = s
            .push(&idr, Some(2 * gop), 0, true)
            .completed_video
            .expect("the second IDR past the target closes the segment");
        assert_eq!(seg.base_dts_90k, 0);
        assert_eq!(seg.duration_90k, 2 * gop, "a 1.5 s GOP gives 3 s segments");
        assert_eq!(
            s.open_segment_base_dts_90k(),
            Some(seg.base_dts_90k + seg.duration_90k),
            "the open segment does not begin where the closed one ended, so a \
             row dated by the difference is dated by a fiction"
        );

        // And it holds for the second segment too, where the base is not zero
        // and an off-by-one in either direction would still land somewhere
        // plausible.
        let seg = s
            .push(&idr, Some(4 * gop), 0, true)
            .completed_video
            .expect("segment two closes on the same rule");
        assert_eq!(seg.base_dts_90k, 2 * gop);
        assert_eq!(
            s.open_segment_base_dts_90k(),
            Some(seg.base_dts_90k + seg.duration_90k)
        );
    }

    // ── The open-segment cap (edge#212) ─────────────────────────────────

    const CAP_F: u64 = 3_600;
    const CAP_BASE: u64 = 9_000_000;

    /// A passthrough segmenter, its open segments capped, with a 2 s target.
    fn capped() -> VideoSegmenter {
        let mut s = VideoSegmenter::new(h264_track(), 2.0);
        s.cap_open_segments();
        s
    }

    /// An access unit of `len` bytes: an IDR slice, or a P slice.
    fn unit(idr: bool, len: usize) -> Vec<Vec<u8>> {
        let mut nal = vec![0u8; len.max(2)];
        nal[0] = if idr { 0x65 } else { 0x41 };
        vec![nal]
    }

    /// What the samples still queued are charged against the cap.
    fn held_bytes(s: &VideoSegmenter) -> u64 {
        s.samples.iter().map(|x| sample_cost(&x.nalus)).sum()
    }

    /// A closed segment's presentation times, from its samples.
    fn presentation(base: u64, samples: &[Sample]) -> Vec<u64> {
        let mut dts = base;
        samples
            .iter()
            .map(|x| {
                let pts = dts + x.composition_time_offset as u64;
                dts += u64::from(x.duration);
                pts
            })
            .collect()
    }

    /// The `cmaf_no_random_access` Warning (`random_access::threshold`, at
    /// most 30 s) always comes before the cap closes the segment it is about.
    #[test]
    fn the_cap_lies_past_the_no_random_access_warning() {
        let longest = super::super::random_access::threshold(10.0);
        assert!(OPEN_SEGMENT_CAP_90K > (longest.as_secs_f64() * 90_000.0) as u64);
    }

    /// A segment no random-access point closes — an intra-refresh encoder
    /// caught at its one IDR — is closed at the first picture 60 s on, its
    /// first sample the IDR and no other sync, and nothing after it is kept
    /// until a random-access point. It grew without bound, unpublished: two
    /// minutes of such a source held 3001 samples.
    #[test]
    fn an_open_segment_no_random_access_point_closes_is_cut_at_the_cap() {
        let (idr, p) = (unit(true, 2), unit(false, 2));
        let mut s = capped();
        s.push(&idr, Some(CAP_BASE), 0, true);
        let mut closed = Vec::new();
        for i in 1..3_000u64 {
            let out = s.push(&p, Some(CAP_BASE + i * CAP_F), 0, false);
            assert!(!out.new_segment_started, "frame {i}");
            let at_cap = out.closed_at_cap();
            if let Some(seg) = out.completed_video {
                assert!(at_cap);
                closed.push((i, seg, out.completed_video_samples.expect("its samples").2));
            }
            if !closed.is_empty() {
                assert!(s.samples.is_empty(), "frame {i}: nothing held");
                assert_eq!(s.open_segment_base_dts_90k(), None, "frame {i}: no segment open");
            }
        }
        assert_eq!(closed.len(), 1);
        let (at, seg, samples) = &closed[0];
        assert_eq!(*at, 1_500, "closed at the first picture 60 s on, which it drops");
        assert_eq!((seg.sequence_number, seg.base_dts_90k), (0, CAP_BASE));
        assert_eq!(seg.duration_90k, OPEN_SEGMENT_CAP_90K);
        assert!(!seg.after_gap);
        assert_eq!(samples.len(), 1_500);
        assert!(samples[0].is_sync && samples[1..].iter().all(|x| !x.is_sync));
        assert_eq!(s.closed_segment_end_dts_90k(), Some(CAP_BASE + OPEN_SEGMENT_CAP_90K));
        assert!(s.awaiting_random_access());
    }

    /// The random-access point that ends the drop opens a segment after the
    /// gap: the segment it opens says so when it closes, the one after it
    /// does not, and the sequence numbers run on.
    #[test]
    fn the_next_random_access_point_after_the_cap_opens_a_segment_after_a_gap() {
        let (idr, p) = (unit(true, 2), unit(false, 2));
        let mut s = capped();
        s.push(&idr, Some(CAP_BASE), 0, true);
        for i in 1..3_000u64 {
            s.push(&p, Some(CAP_BASE + i * CAP_F), 0, false);
        }
        let out = s.push(&idr, Some(CAP_BASE + 3_000 * CAP_F), 0, true);
        let ended = Waited {
            access_units: 1_500,
            discontinuity: false,
            gap: Some(Gap::Cap),
            ended_on: WaitEnd::RandomAccess,
        };
        assert_eq!(out.waited, Some(ended), "the dropped pictures, the one the cap closed at included");
        assert!(out.new_segment_started && out.completed_video.is_none() && !out.closed_at_cap());
        assert!(s.open_segment_after_gap());
        assert_eq!(s.open_segment_base_dts_90k(), Some(CAP_BASE + 3_000 * CAP_F));
        let mut cuts = Vec::new();
        for gop in 1..=2u64 {
            let at = 3_000 + gop * 50;
            for i in at - 49..at {
                s.push(&p, Some(CAP_BASE + i * CAP_F), 0, false);
            }
            let out = s.push(&idr, Some(CAP_BASE + at * CAP_F), 0, true);
            let seg = out.completed_video.expect("a 2 s segment closes at its IDR");
            assert!(out.new_segment_started);
            cuts.push((seg.sequence_number, seg.after_gap));
            assert!(!s.open_segment_after_gap());
        }
        assert_eq!(cuts, [(1, true), (2, false)]);
    }

    /// On a source with B-frames the cap closes the segment before a picture
    /// presenting after every picture in it, so the segment presents frame
    /// after frame with no hole: closed at the B-picture that first passes
    /// 60 s, the P-picture before it in decode order would have been in the
    /// segment and the B-picture presenting just before that P-picture not.
    #[test]
    fn the_cap_cuts_where_the_closed_segment_presents_without_a_hole() {
        // Decode order I0 P3 B1 B2 P6 B4 B5 …: display index `d` presents at
        // BASE + (d + 1)·F, decode position `k` at BASE + k·F.
        let display = |k: u64| match k {
            0 => 0,
            _ => match (k - 1) % 3 {
                0 => k + 2,
                1 => k - 1,
                _ => k - 1,
            },
        };
        let (idr, p) = (unit(true, 2), unit(false, 2));
        let mut s = capped();
        let mut closed = None;
        for k in 0..1_600u64 {
            let pts = CAP_BASE + (display(k) + 1) * CAP_F;
            let out = s.push(if k == 0 { &idr } else { &p }, Some(pts), pts - (CAP_BASE + k * CAP_F), k == 0);
            if let Some(seg) = out.completed_video {
                closed = Some((k, pts, seg, out.completed_video_samples.expect("its samples").2));
                break;
            }
        }
        let (k, cut_pts, seg, samples) = closed.expect("the cap closed the segment");
        assert_eq!(k, 1_501, "not the B-picture at 1500, which presents before the P at 1498");
        let mut shown = presentation(seg.base_dts_90k, &samples);
        assert!(shown.iter().all(|&x| x < cut_pts));
        shown.sort_unstable();
        assert!(shown.windows(2).all(|w| w[1] - w[0] == CAP_F), "no hole in the closed segment");
        assert_eq!(shown.len(), 1_501);
    }

    /// A cap the segment reaches with no picture presenting after every one
    /// in it is not held open for one past the cut slack: the segment closes
    /// at whatever picture is there, holding at most the cap and its slack.
    /// Here each 2 MiB picture presents before the IDR, which presents 2 s
    /// after it decodes.
    #[test]
    fn a_cut_that_finds_no_clean_picture_is_forced() {
        const MIB2: usize = 2 << 20;
        let mut s = capped();
        s.push(&unit(true, MIB2), Some(CAP_BASE + MAX_COMPOSITION_OFFSET_90K), MAX_COMPOSITION_OFFSET_90K, true);
        let p = unit(false, MIB2);
        let mut closed = None;
        for k in 1..50u64 {
            let out = s.push(&p, Some(CAP_BASE + k * CAP_F), 0, false);
            assert!(held_bytes(&s) <= OPEN_SEGMENT_CAP_BYTES + OPEN_SEGMENT_CUT_SLACK_BYTES);
            if let Some(seg) = out.completed_video {
                closed = Some((k, out.completed_video_samples.expect("its samples").2, seg));
                break;
            }
        }
        let (k, samples, seg) = closed.expect("forced closed");
        let charged = samples.len() as u64 * (MIB2 as u64 + 4 + SAMPLE_OVERHEAD_BYTES);
        assert!(charged > OPEN_SEGMENT_CAP_BYTES, "held open past the cap for a clean picture");
        assert!(charged <= OPEN_SEGMENT_CAP_BYTES + OPEN_SEGMENT_CUT_SLACK_BYTES);
        assert_eq!(k, 27);
        assert_eq!(seg.duration_90k, 27 * CAP_F);
    }

    /// The cap holds on bytes as well as time: 1 MiB pictures close the
    /// segment before it holds 48 MiB, short of 2 s of media.
    #[test]
    fn the_cap_holds_on_bytes_too() {
        const MIB: usize = 1 << 20;
        let mut s = capped();
        s.push(&unit(true, MIB), Some(CAP_BASE), 0, true);
        let p = unit(false, MIB);
        let mut closed = None;
        for k in 1..100u64 {
            let out = s.push(&p, Some(CAP_BASE + k * CAP_F), 0, false);
            if out.completed_video.is_some() {
                closed = Some((k, out));
                break;
            }
        }
        let (k, out) = closed.expect("closed at the byte cap");
        assert!(out.closed_at_cap());
        let samples = out.completed_video_samples.expect("its samples").2;
        let charged = samples.len() as u64 * (MIB as u64 + 4 + SAMPLE_OVERHEAD_BYTES);
        assert!(charged <= OPEN_SEGMENT_CAP_BYTES);
        assert_eq!(k, 47);
        assert!(k * CAP_F < 2 * 90_000, "short of the target");
    }

    /// However big and however reordered the pictures, the open segment
    /// never holds more than the cap and its slack — what low-latency parts
    /// drained from it counted with what is still queued — and nothing is
    /// queued while the drop after the cap runs, for minutes of it.
    #[test]
    fn the_open_segment_never_holds_more_than_the_cap_and_its_slack() {
        let mut s = capped();
        let mut lcg = 0x2545_F491u64;
        let mut next = move || {
            lcg = lcg.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            lcg >> 33
        };
        let mut caps = 0;
        // Big pictures to 60 s, a random-access point every 4 s; then small
        // ones, a random-access point at 60 s and none after it.
        for k in 0..4_500u64 {
            let big = k < 1_500;
            let key = if big { k % 100 == 0 } else { k == 1_500 };
            let len = if big { (64 << 10) + (next() % (3 << 20)) } else { 4 + next() % 8 };
            // Reordered by up to three frames; a random-access point presents
            // after every picture before it, so no seam takes any back.
            let offset = if key { 3 } else { next() % 4 } * CAP_F;
            let pts = CAP_BASE + k * CAP_F + offset;
            let out = s.push(&unit(key, len as usize), Some(pts), offset, key);
            caps += usize::from(out.closed_at_cap());
            if k % 7 == 0 {
                s.take_pending_chunk(0, 5 * CAP_F, 1);
            }
            assert!(s.open_bytes >= held_bytes(&s), "frame {k}: drained parts still count");
            assert!(s.open_bytes <= OPEN_SEGMENT_CAP_BYTES + OPEN_SEGMENT_CUT_SLACK_BYTES, "frame {k}");
            if s.awaiting_random_access() {
                assert!(s.samples.is_empty() && s.open_bytes == 0, "frame {k}: held while dropped");
            }
        }
        assert!(caps >= 2, "the big pictures reach the byte cap, the small ones the time cap");
    }

    /// A GOP under the cap is cut at its random-access points as ever,
    /// however far past the target: 50 s GOPs against a 2 s target give 50 s
    /// segments, none after a gap, with every picture in one.
    #[test]
    fn a_long_gop_under_the_cap_is_unchanged() {
        let (idr, p) = (unit(true, 2), unit(false, 2));
        let mut s = capped();
        let mut kept = 0;
        for k in 0..3 * 1_250 + 1 {
            let key = k % 1_250 == 0;
            let out = s.push(if key { &idr } else { &p }, Some(CAP_BASE + k * CAP_F), 0, key);
            if let Some(seg) = out.completed_video {
                assert!(out.new_segment_started && !seg.after_gap);
                assert_eq!(seg.duration_90k, 1_250 * CAP_F);
                kept += out.completed_video_samples.expect("its samples").2.len();
            }
        }
        assert_eq!(kept, 3 * 1_250);
        assert!(!s.awaiting_random_access());
    }

    /// A rotation pending when the cap closes the segment waits for the
    /// random-access point that ends the drop: the segment closed is the
    /// old generation's, and the one that point opens is the first of the
    /// new one and after a gap — one discontinuity for both.
    #[test]
    fn a_rotation_pending_at_the_cap_waits_for_the_random_access_point() {
        let (idr, p) = (unit(true, 2), unit(false, 2));
        let mut s = capped();
        s.push(&idr, Some(CAP_BASE), 0, true);
        let mut capped_seg = None;
        for k in 1..1_600u64 {
            if k == 100 {
                s.rotate_track(VideoTrack::from_h264(vec![0x67, 0x64, 0x00, 0x1F], vec![0x68, 0xEE]));
            }
            let out = s.push(&p, Some(CAP_BASE + k * CAP_F), 0, false);
            if out.closed_at_cap() {
                capped_seg = out.completed_video;
            }
        }
        let seg = capped_seg.expect("the cap closed the segment");
        assert_eq!(seg.generation, 0);
        assert!(s.rotation_pending() && s.generation() == 0, "the cap applies no rotation");
        let out = s.push(&idr, Some(CAP_BASE + 1_600 * CAP_F), 0, true);
        assert!(out.new_segment_started);
        assert_eq!(s.generation(), 1);
        assert!(s.open_segment_first_of_generation() && s.open_segment_after_gap());
        for k in 1_601..1_650u64 {
            s.push(&p, Some(CAP_BASE + k * CAP_F), 0, false);
        }
        let seg = s.push(&idr, Some(CAP_BASE + 1_650 * CAP_F), 0, true).completed_video.expect("a cut");
        assert_eq!(seg.generation, 1);
        assert!(seg.first_of_generation && seg.after_gap);
    }

    /// A `video_encode` output's segmenter is not capped: its encoder's GOP
    /// is the operator's, and a 120 s one is one 120 s segment.
    #[test]
    fn a_re_encode_segmenter_is_not_capped() {
        let (idr, p) = (unit(true, 2), unit(false, 2));
        let mut s = VideoSegmenter::new(h264_track(), 2.0);
        s.push(&idr, Some(CAP_BASE), 0, true);
        for k in 1..3_000u64 {
            assert!(s.push(&p, Some(CAP_BASE + k * CAP_F), 0, false).completed_video.is_none());
        }
        let seg = s.push(&idr, Some(CAP_BASE + 3_000 * CAP_F), 0, true).completed_video.expect("a cut");
        assert_eq!(seg.duration_90k, 3_000 * CAP_F);
        assert!(!seg.after_gap);
    }

    /// A source with random-access points whose two GOPs would not fit under
    /// the byte cap is cut at the random-access point between them, short of
    /// the target, rather than closed at the cap part-way through the second
    /// and its video dropped to the next: 30 MiB GOPs a second apart against
    /// a 2 s target give 1 s segments, and no picture is dropped.
    #[test]
    fn a_high_bitrate_source_cuts_at_its_next_random_access_point_past_the_byte_cap() {
        const LEN: usize = 30 * (1 << 20) / 25;
        let mut s = capped();
        let mut kept = 0;
        for k in 0..25 * 5 + 1 {
            let key = k % 25 == 0;
            let out = s.push(&unit(key, LEN), Some(CAP_BASE + k * CAP_F), 0, key);
            assert!(!out.closed_at_cap(), "frame {k}: closed at the cap");
            if let Some(seg) = out.completed_video {
                assert_eq!(seg.duration_90k, 25 * CAP_F, "a GOP a segment");
                kept += out.completed_video_samples.expect("its samples").2.len();
            }
        }
        assert_eq!(kept, 25 * 5, "nothing dropped");
    }

    /// The wait the cap arms ends on a random-access point alone — never on
    /// an H.264 gradual-refresh recovery point or at a limit, as a seam's
    /// does: an intra-refresh source publishes nothing after its first
    /// segment rather than segments opening on a picture no decoder can
    /// start on, and the segment the random-access point opens follows the
    /// gap. Not even past the media a seam left, which a seam's wait gives
    /// way at: no seam meets the cap's wait today (nothing is open for one
    /// to overlap while it runs), and should one, it is still the cap's.
    #[test]
    fn the_caps_wait_gives_way_to_nothing_but_a_random_access_point() {
        let (idr, p) = (unit(true, 2), unit(false, 2));
        let mut s = capped();
        s.push(&idr, Some(CAP_BASE), 0, true);
        for k in 1..=1_500u64 {
            s.push(&p, Some(CAP_BASE + k * CAP_F), 0, false);
        }
        assert!(s.awaiting_random_access(), "the cap closed the segment");
        // Recovery points and pictures for over twice a seam's limit (10 s
        // at a 2 s target).
        for k in 1_501..2_200u64 {
            let nalus = if k % 25 == 0 { gradual_refresh() } else { p.clone() };
            let out = s.push(&nalus, Some(CAP_BASE + k * CAP_F), 0, false);
            assert_eq!(out.waited, None, "frame {k}: the wait gave way");
            assert!(s.samples.is_empty() && s.awaiting_random_access());
        }
        let out = s.push(&idr, Some(CAP_BASE + 2_200 * CAP_F), 0, true);
        assert_eq!(out.waited.map(|w| (w.gap, w.ended_on)), Some((Some(Gap::Cap), WaitEnd::RandomAccess)));
        assert!(out.new_segment_started && s.open_segment_after_gap());

        // The rule itself, past a seam's media: a seam's wait gives way to a
        // recovery point there, and at its limit; one after a gap — the
        // cap's, or a restart's — to neither.
        let past = Some((CAP_BASE, CAP_BASE));
        let seam_dts = Some(CAP_BASE);
        let limit = 10 * 90_000;
        for gap in [None, Some(Gap::Cap), Some(Gap::Restart)] {
            let wait = RandomAccessWait { past, seam_dts, gap, ..RandomAccessWait::default() };
            let (dts, pts) = (CAP_BASE + CAP_F, CAP_BASE + CAP_F);
            let refresh = wait.gives_way_at(dts, pts, limit, || true);
            let at_limit = wait.gives_way_at(CAP_BASE + limit, CAP_BASE + limit, limit, || false);
            if gap.is_some() {
                assert_eq!((refresh, at_limit), (None, None));
            } else {
                assert_eq!((refresh, at_limit), (Some(WaitEnd::GradualRefresh), Some(WaitEnd::Limit)));
            }
        }
    }

    /// A segment open when an input switch's wait begins, the new source
    /// sending no random-access point, is closed at the cap all the same:
    /// at the first access unit the wait drops 60 s or more past the
    /// segment's start, holding the old source's pictures alone, its last
    /// running to there; nothing closes before. The wait goes on as the
    /// cap's, and the new source's random-access point opens a segment after
    /// the gap. Judged only as a picture was added, the cap left the segment
    /// open for as long as the wait ran.
    #[test]
    fn a_segment_held_open_by_a_wait_is_closed_at_the_cap() {
        let (idr, p) = (unit(true, 2), unit(false, 2));
        let mut s = capped();
        s.push(&idr, Some(CAP_BASE), 0, true);
        for i in 1..125u64 {
            s.push(&p, Some(CAP_BASE + i * CAP_F), 0, false);
        }
        s.await_random_access();
        let mut closed = Vec::new();
        for i in 125..5_000u64 {
            let out = s.push(&p, Some(CAP_BASE + i * CAP_F), 0, false);
            assert!(!out.new_segment_started && out.waited.is_none(), "frame {i}");
            let at_cap = out.closed_at_cap();
            if let Some(seg) = out.completed_video {
                assert!(at_cap, "frame {i}");
                closed.push((i, seg, out.completed_video_samples.expect("its samples").2));
            }
        }
        assert_eq!(closed.len(), 1);
        let (at, seg, samples) = &closed[0];
        assert_eq!(*at, 1_500, "the first access unit dropped 60 s from the segment's start");
        assert_eq!((seg.base_dts_90k, seg.duration_90k), (CAP_BASE, OPEN_SEGMENT_CAP_90K));
        assert!(!seg.after_gap);
        assert_eq!(samples.len(), 125, "the old source's pictures alone");
        assert_eq!(
            u64::from(samples[124].duration),
            OPEN_SEGMENT_CAP_90K - 124 * CAP_F,
            "held to there"
        );
        assert_eq!(s.closed_segment_end_dts_90k(), Some(CAP_BASE + OPEN_SEGMENT_CAP_90K));
        assert_eq!(s.open_segment_base_dts_90k(), None);
        assert!(s.awaiting_random_access());

        let out = s.push(&idr, Some(CAP_BASE + 5_000 * CAP_F), 0, true);
        let ended = Waited {
            access_units: 4_875,
            discontinuity: true,
            gap: Some(Gap::Cap),
            ended_on: WaitEnd::RandomAccess,
        };
        assert_eq!(out.waited, Some(ended));
        assert!(out.new_segment_started && out.completed_video.is_none());
        assert!(s.open_segment_after_gap());
        assert_eq!(s.open_segment_base_dts_90k(), Some(CAP_BASE + 5_000 * CAP_F));
    }

    /// A wait closes a capped segment only at an access unit past its last
    /// picture, which the segment may hold beyond the cap while it looks for
    /// a clean one to close at: one before that would end the last picture
    /// before it starts.
    #[test]
    fn a_wait_closes_a_capped_segment_only_past_its_last_picture() {
        let (idr, p) = (unit(true, 2), unit(false, 2));
        let mut s = capped();
        s.push(&idr, Some(CAP_BASE), 0, true);
        for i in 1..1_499u64 {
            s.push(&p, Some(CAP_BASE + i * CAP_F), 0, false);
        }
        // A picture presenting 2 s after it decodes, so none decoding after
        // it in the next 2 s presents after every picture in the segment.
        let late = MAX_COMPOSITION_OFFSET_90K;
        s.push(&p, Some(CAP_BASE + 1_499 * CAP_F + late), late, false);
        for i in 1_500..1_513u64 {
            let out = s.push(&p, Some(CAP_BASE + i * CAP_F), 0, false);
            assert!(out.completed_video.is_none(), "frame {i}: still looking for a clean picture");
        }
        s.await_random_access();
        let out = s.push(&p, Some(CAP_BASE + 1_505 * CAP_F), 0, false);
        assert!(out.completed_video.is_none(), "behind the segment's last picture");
        let out = s.push(&p, Some(CAP_BASE + 1_513 * CAP_F), 0, false);
        let seg = out.completed_video.expect("closed past its last picture");
        assert_eq!(seg.duration_90k, 1_513 * CAP_F);
        let samples = out.completed_video_samples.expect("its samples").2;
        assert_eq!(samples.len(), 1_513);
        assert!(samples.iter().all(|x| x.duration > 0), "no sample ends before it starts");
    }

    // ── Sparse stamps and restarts (edge#212) ───────────────────────────

    const SPARSE_BASE: u64 = 9_000_000;

    /// Add what a segment `out` closed published to `published`, as (decode
    /// time, duration) of each sample in order: its tail, from the first
    /// sample still queued at the cut. Whether it followed a gap.
    fn record(out: PushOutcome, published: &mut Vec<(u64, u64)>) -> bool {
        let (Some(seg), Some((_, _, tail))) = (out.completed_video, out.completed_video_samples) else {
            return false;
        };
        let mut dts = seg.first_pending_dts_90k;
        for x in tail {
            published.push((dts, u64::from(x.duration)));
            dts += u64::from(x.duration);
        }
        seg.after_gap
    }

    /// Drain every 200 ms part the queue makes, as the low-latency output
    /// drains them, adding each sample to `published` as [`record`] does:
    /// the last of a part runs to the next sample queued. How many.
    fn drain_parts(s: &mut VideoSegmenter, published: &mut Vec<(u64, u64)>) -> usize {
        let mut count = 0;
        loop {
            let before = queued(s);
            if s.take_pending_chunk(0, 18_000, 1).is_none() {
                return count;
            }
            let drained = before.len() - s.samples.len();
            for w in before[..=drained].windows(2) {
                published.push((w[0].0, w[1].0.saturating_sub(w[0].0)));
            }
            count += drained;
        }
    }

    /// Every sample a source of `num / den` ticks a frame publishes, as
    /// (decode time, duration) in order — cut into a segment, or on the
    /// low-latency path drained as a 200 ms part after every access unit, as
    /// the output drains them — whether a segment followed a gap, and how
    /// many were drained as parts. The source sends an IDR every `gop`
    /// pictures, a PTS on the pictures `stamped` names, `gops` GOPs and the
    /// IDR after them, into a segmenter cutting at every IDR. The picture's
    /// position for the audio (`newest_pts_90k`) is checked as it goes:
    /// never ahead of the picture's own time by more than a sixteenth of a
    /// frame, and once the frame is known, never behind it by more.
    fn publish_sparse(
        (num, den): (u64, u64),
        gop: u64,
        gops: u64,
        stamped: impl Fn(u64) -> bool,
        low_latency: bool,
    ) -> (Vec<(u64, u64)>, bool, usize) {
        let real = |i: u64| SPARSE_BASE + i * num / den;
        let near = num / den / 16;
        let mut s = VideoSegmenter::new(h264_track(), 0.5);
        let mut published = Vec::new();
        let (mut after_gap, mut drained) = (false, 0);
        for i in 0..=gops * gop {
            let key = i % gop == 0;
            let out = s.push(&unit(key, 2), stamped(i).then_some(real(i)), 0, key);
            after_gap |= record(out, &mut published);
            let newest = s.newest_pts_90k().unwrap_or(0);
            assert!(newest <= real(i) + near, "picture {i}: newest {newest}, at {}", real(i));
            if s.frame_step.is_some() {
                assert!(newest + near >= real(i), "picture {i}: newest {newest}, at {}", real(i));
            }
            if low_latency {
                drained += drain_parts(&mut s, &mut published);
            }
        }
        (published, after_gap, drained)
    }

    /// A source stamping one picture in a few — every third at 50 fps, every
    /// second at 59.94 — or only its IDRs, at 25 to 60 fps: every picture is
    /// published at the source's own decode time, running to the next, on
    /// the plain path to the tick, on the low-latency path within a
    /// sixteenth of a frame. Its pictures were placed 3003 ticks apart (a
    /// frame at 29.97 fps) until two consecutive pictures carried a stamp,
    /// which such a source never sends: ahead of a faster source, each stamp
    /// was held a tick past the pictures placed before it and taught nothing
    /// — a 1-tick sample at every stamp, and the drift growing a GOP at a
    /// time (60 fps, 4 s GOPs: past three seconds at the first, taken for a
    /// restart); behind a slower one, a picture frozen before every stamp.
    #[test]
    fn a_sparsely_stamped_source_is_published_on_its_own_frames() {
        type Stamped = fn(u64) -> bool;
        let cases: [(&str, (u64, u64), u64, Stamped); 6] = [
            ("50 fps, every 3rd", (1_800, 1), 48, |i| i % 3 == 0),
            ("59.94 fps, every 2nd", (3_003, 2), 60, |i| i % 2 == 0),
            ("25 fps, IDRs only", (3_600, 1), 50, |i| i % 50 == 0),
            ("50 fps, IDRs only", (1_800, 1), 50, |i| i % 50 == 0),
            ("59.94 fps, IDRs only", (3_003, 2), 60, |i| i % 60 == 0),
            ("60 fps, IDRs only, 4 s GOPs", (1_500, 1), 240, |i| i % 240 == 0),
        ];
        for (name, (num, den), gop, stamped) in cases {
            let real = |i: u64| SPARSE_BASE + i * num / den;
            let near = num / den / 16;
            for low_latency in [false, true] {
                let case = format!("{name}, low latency {low_latency}");
                let (published, after_gap, drained) =
                    publish_sparse((num, den), gop, 5, stamped, low_latency);
                assert!(!after_gap, "{case}: a gap");
                if low_latency {
                    assert!(drained as u64 >= 3 * gop, "{case}: {drained} published as parts");
                }
                assert_eq!(published.len() as u64, 5 * gop, "{case}: every picture");
                for (i, w) in published.windows(2).enumerate() {
                    assert_eq!(w[0].0 + w[0].1, w[1].0, "{case}: picture {i} runs to the next");
                }
                for (i, &(dts, duration)) in (0..).zip(&published) {
                    let frame = real(i + 1) - real(i);
                    if low_latency {
                        assert!(dts.abs_diff(real(i)) <= near, "{case}: picture {i} at {dts}");
                        assert!(duration.abs_diff(frame) <= near, "{case}: picture {i} runs {duration}");
                    } else {
                        assert_eq!((dts, duration), (real(i), frame), "{case}: picture {i}");
                    }
                }
            }
        }
    }

    /// A stamped picture three seconds or more behind the last decode time
    /// is a source restarting below its old timeline. The open segment
    /// closes there, its last picture running a frame — on the low-latency
    /// path the tail its parts left — and a restart on a random-access point
    /// opens the next segment there, after a gap; on another picture the
    /// source's video is dropped until one, which does. The picture used to
    /// go into the open segment behind the last: the sample before it ran 0
    /// ticks, and the next segment's `tfdt` stepped back over media already
    /// published with nothing in the playlist to say so.
    #[test]
    fn a_restart_closes_the_open_segment_and_the_next_opens_after_a_gap() {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        const BACK: u64 = BASE - 60 * 90_000;
        let (idr, p) = (unit(true, 2), unit(false, 2));
        for on_a_point in [false, true] {
            for low_latency in [false, true] {
                let case = format!("on a point {on_a_point}, low latency {low_latency}");
                let mut s = VideoSegmenter::new(h264_track(), 0.2);
                s.push(&idr, Some(BASE), 0, true);
                for i in 1..10 {
                    s.push(&p, Some(BASE + i * F), 0, false);
                }
                if low_latency {
                    assert!(s.take_pending_chunk(0, 5 * F, 0).is_some());
                }
                let out = s.push(if on_a_point { &idr } else { &p }, Some(BACK), 0, on_a_point);
                let restart = out.restart.map(|r| (r.step_90k, r.dts_90k, r.last_dts_90k));
                assert_eq!(restart, Some((BASE + 9 * F - BACK, BACK, BASE + 9 * F)), "{case}");
                assert!(!out.closed_at_cap(), "{case}");
                let seg = out.completed_video.expect(&case);
                let seg_shape = (seg.base_dts_90k, seg.duration_90k, seg.after_gap);
                assert_eq!(seg_shape, (BASE, 10 * F, false), "{case}: its last picture runs a frame");
                let tail = out.completed_video_samples.expect(&case).2;
                assert_eq!(tail.len(), if low_latency { 5 } else { 10 }, "{case}");
                assert!(tail.iter().all(|x| u64::from(x.duration) == F), "{case}");
                assert_eq!(s.closed_segment_end_dts_90k(), Some(BASE + 10 * F), "{case}");
                let at = if on_a_point {
                    assert!(out.new_segment_started, "{case}");
                    BACK
                } else {
                    assert!(!out.new_segment_started && s.awaiting_random_access(), "{case}");
                    assert!(s.samples.is_empty(), "{case}: nothing held");
                    for i in 1..5 {
                        let out = s.push(&p, Some(BACK + i * F), 0, false);
                        assert!(out.completed_video.is_none() && !out.new_segment_started, "{case}: {i}");
                    }
                    let out = s.push(&idr, Some(BACK + 5 * F), 0, true);
                    assert!(out.new_segment_started && out.completed_video.is_none(), "{case}");
                    let ended = Waited {
                        access_units: 5,
                        discontinuity: false,
                        gap: Some(Gap::Restart),
                        ended_on: WaitEnd::RandomAccess,
                    };
                    assert_eq!(out.waited, Some(ended), "{case}");
                    BACK + 5 * F
                };
                assert!(s.open_segment_after_gap(), "{case}");
                assert_eq!(queued(&s), [(at, at)], "{case}");
                let mut gaps = Vec::new();
                for gop in 1..=2 {
                    for i in 1..10 {
                        s.push(&p, Some(at + (gop - 1) * 10 * F + i * F), 0, false);
                    }
                    let out = s.push(&idr, Some(at + gop * 10 * F), 0, true);
                    let seg = out.completed_video.expect(&case);
                    assert_eq!((seg.base_dts_90k, seg.duration_90k), (at + (gop - 1) * 10 * F, 10 * F));
                    gaps.push(seg.after_gap);
                }
                assert_eq!(gaps, [true, false], "{case}: the segment after the gap says so, the next not");
            }
        }
    }

    /// A restart while a wait drops access units — an input switch's, here —
    /// closes the segment the wait holds open, its last picture running a
    /// frame, and the random-access point that ends the wait opens the next
    /// after a gap. The wait used to end on the restarted source's
    /// random-access point and cut there, the segment's last sample running
    /// back to it: 0 ticks, and the segment 0 ticks long.
    #[test]
    fn a_restart_during_a_wait_closes_the_segment_it_holds_open() {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        const BACK: u64 = BASE - 60 * 90_000;
        let (idr, p) = (unit(true, 2), unit(false, 2));
        for restart_on_a_point in [false, true] {
            let mut s = VideoSegmenter::new(h264_track(), 60.0);
            s.push(&idr, Some(BASE), 0, true);
            for i in 1..10 {
                s.push(&p, Some(BASE + i * F), 0, false);
            }
            s.await_random_access();
            let mut closed = None;
            if !restart_on_a_point {
                let out = s.push(&p, Some(BACK), 0, false);
                assert!(!out.new_segment_started, "the picture dropped");
                assert_eq!(out.restart.map(|r| r.dts_90k), Some(BACK));
                closed = out.completed_video;
                assert!(s.awaiting_random_access());
            }
            let out = s.push(&idr, Some(BACK + F), 0, true);
            assert!(out.new_segment_started, "{restart_on_a_point}");
            assert_eq!(out.restart.is_some(), restart_on_a_point);
            let ended = Waited {
                access_units: u32::from(!restart_on_a_point),
                discontinuity: true,
                gap: (!restart_on_a_point).then_some(Gap::Restart),
                ended_on: WaitEnd::RandomAccess,
            };
            assert_eq!(out.waited, Some(ended), "{restart_on_a_point}");
            let seg = closed.or(out.completed_video).expect("the segment the wait held open closes");
            assert_eq!((seg.base_dts_90k, seg.duration_90k), (BASE, 10 * F), "{restart_on_a_point}");
            assert!(s.open_segment_after_gap(), "{restart_on_a_point}");
            assert_eq!(queued(&s), [(BACK + F, BACK + F)]);
        }
    }

    /// A restart while a seam's wait drops what comes forgets what the seam
    /// left: the restarted timeline's first random-access point ends the
    /// wait, though it lies less than three seconds behind the media the
    /// seam waited to pass — the restart itself three behind the last decode
    /// time. Kept, the wait went on past it, dropping the restarted source's
    /// video until a random-access point past the old timeline's newest
    /// picture.
    #[test]
    fn a_restart_during_a_seams_wait_forgets_what_the_seam_left() {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        let (idr, p) = (unit(true, 2), unit(false, 2));
        let mut s = VideoSegmenter::new(h264_track(), 60.0);
        s.push(&idr, Some(BASE), 0, true);
        for i in 1..10 {
            s.push(&p, Some(BASE + i * F), 0, false);
        }
        // A point stepping back to the segment's first picture: a seam that
        // waits.
        let out = s.push(&idr, Some(BASE), 0, true);
        assert_eq!(out.seam.map(|x| x.resolved), Some(SeamResolved::Gated));
        // The source restarts three seconds behind the last decode time.
        let back = BASE + 9 * F - REORDER_SLACK_90K;
        let out = s.push(&p, Some(back), 0, false);
        assert!(out.restart.is_some());
        let closed = out.completed_video.expect("the segment the wait held open closes");
        assert_eq!((closed.base_dts_90k, closed.duration_90k), (BASE, 10 * F));
        // Its first random-access point, under three seconds behind what the
        // seam left.
        let out = s.push(&idr, Some(back + F), 0, true);
        assert!(out.new_segment_started);
        let ended = out.waited.map(|w| (w.gap, w.ended_on));
        assert_eq!(ended, Some((Some(Gap::Restart), WaitEnd::RandomAccess)));
        assert!(s.open_segment_after_gap());
        assert_eq!(queued(&s), [(back + F, back + F)]);
    }

    /// A restart with no segment open, before the first random-access point,
    /// closes nothing and leaves no gap: the first segment opens on the next
    /// random-access point as it would have.
    #[test]
    fn a_restart_before_the_first_segment_leaves_no_gap() {
        const F: u64 = 3_600;
        const BASE: u64 = 9_000_000;
        let (idr, p) = (unit(true, 2), unit(false, 2));
        let mut s = VideoSegmenter::new(h264_track(), 60.0);
        s.push(&p, Some(BASE), 0, false);
        let out = s.push(&p, Some(BASE - 60 * 90_000), 0, false);
        assert!(out.restart.is_some());
        assert!(out.completed_video.is_none() && !s.awaiting_random_access());
        let out = s.push(&idr, Some(BASE - 60 * 90_000 + F), 0, true);
        assert!(out.new_segment_started && !s.open_segment_after_gap());
    }

    /// The frame is the source's: a stream discontinuity forgets it, and so
    /// does a restart, and the new source's is learned from its own stamps —
    /// not from the step between the old source's last and the new one's
    /// first. Kept across a switch from 25 fps to a 50 fps source stamping
    /// its random-access points alone, or learned from that step (two
    /// frames of the old source's), the new source's pictures were placed
    /// 3 600 or 7 200 ticks apart, drained as parts where no stamp could
    /// place them again, and its next random-access point held a tick past
    /// them.
    #[test]
    fn a_switch_or_a_restart_forgets_the_old_sources_frame() {
        const F: u64 = 3_600;
        const B: u64 = 1_800;
        for restart in [false, true] {
            let mut s = VideoSegmenter::new(h264_track(), 0.5);
            let mut published = Vec::new();
            for i in 0..25 {
                let out = s.push(&unit(i == 0, 2), Some(SPARSE_BASE + i * F), 0, i == 0);
                record(out, &mut published);
                drain_parts(&mut s, &mut published);
            }
            assert_eq!(s.frame_step, Some(F));
            let at = if restart {
                SPARSE_BASE - 60 * 90_000
            } else {
                s.await_random_access();
                SPARSE_BASE + 26 * F
            };
            for i in 0..=100 {
                let key = i % 50 == 0;
                let out = s.push(&unit(key, 2), key.then_some(at + i * B), 0, key);
                record(out, &mut published);
                drain_parts(&mut s, &mut published);
            }
            let new: Vec<(u64, u64)> =
                published.into_iter().filter(|x| (at..at + 100 * B).contains(&x.0)).collect();
            let own: Vec<(u64, u64)> = (0..100).map(|i| (at + i * B, B)).collect();
            assert_eq!(new, own, "restart {restart}");
        }
    }

    /// A leading picture a wait's random-access point drops is a picture of
    /// the source all the same: the step from the point to the next stamp
    /// spans it, and the frame learned there is one frame, not three.
    #[test]
    fn a_dropped_leading_picture_counts_toward_the_frame() {
        const F: u64 = 3_600;
        let track = VideoTrack::from_h265(vec![0x40, 0x01], vec![0x42, 0x01], vec![0x44, 0x01]);
        let mut s = VideoSegmenter::new(track, 60.0);
        let (cra, rasl, trail) = (vec![vec![0x2A, 0x01]], vec![vec![0x10, 0x01]], vec![vec![0x02, 0x01]]);
        s.await_random_access();
        // An open GOP decoding from frame 18: the CRA presenting at 22, its
        // two leading pictures at 20 and 21, then a trailing picture at 23.
        assert!(s.push(&cra, Some(22 * F), 4 * F, true).new_segment_started);
        s.push(&rasl, Some(20 * F), F, false);
        s.push(&rasl, Some(21 * F), F, false);
        assert_eq!(queued(&s), [(18 * F, 22 * F)], "the leading pictures dropped");
        s.push(&trail, Some(23 * F), 2 * F, false);
        assert_eq!(s.frame_step, Some(F));
    }

    /// A stamp at or behind the last the source stamped — a broken stamp,
    /// held a tick past the last decode time — is an access unit between two
    /// stamps all the same: the step to the next stamp spans it, and the
    /// frame learned there is one frame, not the step from the broken stamp.
    #[test]
    fn a_broken_stamp_counts_toward_the_frame() {
        const F: u64 = 3_600;
        let mut s = VideoSegmenter::new(h264_track(), 60.0);
        for i in 0..3 {
            s.push(&unit(i == 0, 2), Some(SPARSE_BASE + i * F), 0, i == 0);
        }
        // A stamp a frame behind the last, held past it.
        s.push(&unit(false, 2), Some(SPARSE_BASE + F), 0, false);
        assert_eq!(queued(&s).last().map(|x| x.0), Some(SPARSE_BASE + 2 * F + 1));
        s.push(&unit(false, 2), Some(SPARSE_BASE + 4 * F), 0, false);
        assert_eq!(s.frame_step, Some(F));
    }

    /// A random-access point stepping back in presentation alone — decoding
    /// past the source's last decode time, presenting with its newest
    /// picture — is a seam, and its step from the last stamp spans two
    /// sources: no frame is learned from it.
    #[test]
    fn a_point_stepping_back_in_presentation_alone_teaches_no_frame() {
        const F: u64 = 3_600;
        let mut s = VideoSegmenter::new(h264_track(), 60.0);
        // Every picture presenting two frames after it decodes.
        for i in 0..10 {
            s.push(&unit(i == 0, 2), Some(SPARSE_BASE + (i + 2) * F), 2 * F, i == 0);
        }
        assert_eq!(s.frame_step, Some(F));
        // No reorder, two frames on in decode order.
        let out = s.push(&unit(true, 2), Some(SPARSE_BASE + 11 * F), 0, true);
        assert!(out.seam.is_some());
        assert_eq!(s.frame_step, Some(F), "nothing learned across the seam");
    }

    /// A restart forgets the timeline the source left: the picture's
    /// position is the restarted picture's — on a picture that is no
    /// random-access point presenting only a second behind the newest,
    /// decoding three behind the last, or on a random-access point exactly
    /// three seconds behind in both, which the newest stamps would keep —
    /// and a seam on the restarted timeline is judged against its own stamps
    /// and pictures, not the old timeline's still within reach of it.
    #[test]
    fn a_restart_forgets_the_old_timeline() {
        const F: u64 = 3_600;
        for (offset, on_a_point) in [(2 * 90_000, false), (0, true)] {
            let case = format!("offset {offset}, on a point {on_a_point}");
            let mut s = VideoSegmenter::new(h264_track(), 60.0);
            for i in 0..10 {
                s.push(&unit(i == 0, 2), Some(SPARSE_BASE + i * F), 0, i == 0);
            }
            let at = SPARSE_BASE + 9 * F - REORDER_SLACK_90K + offset;
            let out = s.push(&unit(on_a_point, 2), Some(at), offset, on_a_point);
            assert!(out.restart.is_some() && out.completed_video.is_some(), "{case}");
            assert_eq!(s.newest_pts_90k(), Some(at), "{case}");
            if !on_a_point {
                // Its random-access point opens the next segment.
                let out = s.push(&unit(true, 2), Some(at + F), offset, true);
                assert!(out.new_segment_started && out.seam.is_none(), "{case}");
            }
            assert!(s.open_segment_after_gap(), "{case}: after the gap");
            for i in if on_a_point { 1..6 } else { 2..6 } {
                s.push(&unit(false, 2), Some(at + i * F), offset, false);
            }
            // A splice stepping back two frames on the restarted timeline.
            let out = s.push(&unit(true, 2), Some(at + 3 * F), offset, true);
            let seam = out.seam.map(|x| (x.step_90k, x.resolved));
            assert_eq!(seam, Some((2 * F, SeamResolved::Trimmed { pictures: 3 })), "{case}");
        }
    }

    /// Audio is shed only when it has run past the longest a capped video
    /// segment runs and a segment target more, which means the video track
    /// has stopped closing segments. At the target itself it must be
    /// retained — the muxed fragment is built from it — and so must a whole
    /// capped segment's. It was shed at four targets (8 s here), which cut
    /// most of a long GOP's audio (edge#212).
    #[test]
    fn audio_segmenter_sheds_only_after_the_buffer_cap() {
        let a = AudioTrack::aac(vec![0x11, 0x90], 48000, 2, 128_000);
        let mut s = AudioSegmenter::new(a, 2.0);
        let data = vec![0xFF; 200];
        let mut seg = None;
        let mut shed_at = None;
        for i in 0..4_000 {
            let pts = (i * 1920) as u64;
            if let Some(s) = s.push(&data, pts) {
                seg = Some(s);
                shed_at = Some(i);
                break;
            }
        }
        let seg = seg.expect("audio should be shed once the cap is passed");
        assert_eq!(seg.kind, SegmentKind::Audio);
        assert!(seg.duration_90k > 0);
        // 62 s and the 2 s target, 1024 samples a frame at 48 kHz.
        assert_eq!(shed_at, Some(3_000), "shed at 64 s of audio, not before");
    }

    /// A long GOP's segment keeps all its audio, at the smallest target
    /// validation allows: the longest a capped segment runs (62 s) is
    /// buffered whole, and its fragment takes every frame. At 1 s it was
    /// shed from 4 s on.
    #[test]
    fn a_long_gop_keeps_all_its_audio() {
        let a = AudioTrack::aac(vec![0x11, 0x90], 48000, 2, 128_000);
        let mut s = AudioSegmenter::new(a, 1.0);
        let frames = OPEN_SEGMENT_MAX_RUN_90K / 1920 + 1;
        for i in 0..frames {
            assert!(s.push(&[0xFF; 200], i * 1920).is_none(), "frame {i} shed");
        }
        let (_, base, samples) = s.take_pending_samples(frames * 1024).expect("the segment's audio");
        assert_eq!((base, samples.len() as u64), (0, frames));
    }

    /// `discard_before` drops the frames before a boundary — the audio of
    /// a stretch whose video the cap dropped — says how much it dropped,
    /// and re-anchors on what is left, the next fragment and the shed bound
    /// alike.
    #[test]
    fn discard_before_drops_up_to_the_boundary_and_re_anchors() {
        let a = AudioTrack::aac(vec![0x11, 0x90], 48000, 2, 128_000);
        let mut s = AudioSegmenter::new(a, 2.0);
        assert_eq!(s.discard_before(u64::MAX), 0, "nothing buffered");
        for i in 0..2_990u64 {
            assert!(s.push(&[0xFF; 200], i * 1920).is_none());
        }
        assert_eq!(s.discard_before(0), 0, "nothing before it");
        assert_eq!(s.discard_before(1_000 * 1024 + 1), 1_001 * 1920);
        // Shed 64 s on from the new first frame, not from the old one.
        let mut shed_at = None;
        for i in 2_990..5_000u64 {
            if s.push(&[0xFF; 200], i * 1920).is_some() {
                shed_at = Some(i);
                break;
            }
        }
        assert_eq!(shed_at, Some(1_001 + 3_000));

        let a = AudioTrack::aac(vec![0x11, 0x90], 48000, 2, 128_000);
        let mut s = AudioSegmenter::new(a, 2.0);
        for i in 0..100u64 {
            s.push(&[0xFF; 200], i * 1920);
        }
        assert_eq!(s.discard_before(50 * 1024), 50 * 1920);
        let (_, base, samples) = s.take_pending_samples(u64::MAX).expect("what is left");
        assert_eq!((base, samples.len()), (50 * 1024, 50), "the fragment starts at the boundary");
        for i in 100..110u64 {
            s.push(&[0xFF; 200], i * 1920);
        }
        assert_eq!(s.discard_before(u64::MAX), 10 * 1920, "everything, the last frame its own length");
        assert!(s.take_pending_samples(u64::MAX).is_none());
    }

    /// A full segment's worth of audio must still be there when the video
    /// segment closes and the muxed fragment drains it.
    #[test]
    fn audio_survives_until_the_video_boundary_drains_it() {
        let a = AudioTrack::aac(vec![0x11, 0x90], 48000, 2, 128_000);
        let mut s = AudioSegmenter::new(a, 2.0);
        // 2 s of AAC at 48 kHz: 1024 samples per frame, 1920 ticks of 90 kHz.
        // 98 frames is 2.09 s — the video segment closes on the first IDR at
        // or after 2 s, so audio for a little past the target is normal and
        // the exact overshoot depends on where the source's IDRs fall.
        const FRAMES: u64 = 98;
        for i in 0..FRAMES {
            s.push(&[0xFF; 200], i * 1920);
        }
        // The video segment closes on its IDR and drains the audio buffer.
        let (_seq, _base, samples) = s
            .take_pending_samples(FRAMES * 1024)
            .expect("a segment of audio should be waiting");
        assert_eq!(
            samples.len(),
            FRAMES as usize,
            "the muxed fragment must carry every audio frame of the segment"
        );
    }

    /// The audio traf must be anchored on its own first sample, and frames
    /// from after the video cut must stay for the next fragment.
    ///
    /// Anchoring on the boundary instead declares the audio starting earlier
    /// than it does — a fixed A/V offset for the life of the flow — and
    /// draining past the boundary gives the last sample a zero duration.
    #[test]
    fn audio_split_anchors_on_its_own_first_sample() {
        let a = AudioTrack::aac(vec![0x11, 0x90], 48000, 2, 128_000);
        let mut s = AudioSegmenter::new(a, 2.0);
        // 10 frames on the 1024-sample grid: DTS 0, 1024, ... 9216.
        for i in 0..10u64 {
            s.push(&[0xFF; 200], i * 1920);
        }
        // The video segment closes between frame 4 (4096) and frame 5 (5120).
        let (_seq, base, samples) = s.take_pending_samples(5000).expect("audio waiting");
        assert_eq!(base, 0, "first fragment anchors on its first sample");
        assert_eq!(samples.len(), 5, "only frames before the cut belong here");
        assert!(
            samples.iter().all(|s| s.duration > 0),
            "a sample drained past the boundary would have zero duration"
        );
        // To its successor's DTS (5120), NOT to the 5000 video boundary. See
        // `take_pending_samples`: truncating here opens a hole before the next
        // fragment, and Chrome answers a hole by dropping video to the next
        // IDR — two seconds of frozen picture over playing audio.
        assert_eq!(
            samples[4].duration,
            (5120 - 4096) as u32,
            "the last frame must reach the frame that follows it, not the video cut"
        );

        // The next fragment starts at the first frame that was left queued —
        // 5120, not the 5000 boundary.
        let (_seq, base, samples) = s.take_pending_samples(20_000).expect("audio waiting");
        assert_eq!(base, 5120, "second fragment anchors on its own first sample");
        assert_eq!(samples.len(), 5);
    }

    /// Consecutive fragments must tile the audio timeline exactly.
    ///
    /// This is the guard for the frozen-picture bug. A seam of even a few
    /// milliseconds is read by Chrome's MSE as a discontinuity when the frame
    /// before it was truncated — and a discontinuity on the audio track sets
    /// "need random access point" on the VIDEO track that shares the source
    /// buffer, so the picture stops until the next IDR while the sound plays
    /// on. It took a frame-presentation trace to see it: every counter the
    /// player and the browser expose read healthy throughout.
    ///
    /// Video cuts land wherever an IDR falls, so the boundaries here are
    /// deliberately off the audio grid — that misalignment is the whole point.
    #[test]
    fn consecutive_audio_fragments_leave_no_seam() {
        let a = AudioTrack::aac(vec![0x11, 0x90], 48000, 2, 128_000);
        let mut s = AudioSegmenter::new(a, 2.0);
        for i in 0..120u64 {
            s.push(&[0xFF; 200], i * 1920); // 1024 samples @48k == 1920 ticks @90k
        }

        // Boundaries that do not fall on frame edges, as real IDR cuts do not.
        let mut end: Option<u64> = None;
        let mut fragments = 0;
        for boundary in [5000u64, 11_300, 17_900, 26_000, 33_333, 40_000] {
            let Some((_seq, base, samples)) = s.take_pending_samples(boundary) else {
                continue;
            };
            fragments += 1;
            if let Some(prev_end) = end {
                assert_eq!(
                    base, prev_end,
                    "fragment starts at {base} but the one before ended at {prev_end} — \
                     a {} tick hole that costs the viewer a segment of picture",
                    base as i64 - prev_end as i64
                );
            }
            assert!(
                samples.iter().all(|x| x.duration > 0),
                "every audio sample must have a real duration"
            );
            end = Some(base + samples.iter().map(|x| x.duration as u64).sum::<u64>());
        }
        assert_eq!(fragments, 6, "every boundary has audio queued before it");
        // Frame 40 (at 40 960) sits past the 40 000 cut and stays queued, so the
        // last fragment ends exactly where it starts.
        assert_eq!(end, Some(40 * 1024));
    }

    /// The frame with nothing behind it runs one real frame, on every rate.
    ///
    /// Only the successor branch was pinned: reverting the fallback alone —
    /// ending the last frame at the video cut — passed every test, and that
    /// is the branch a fragment takes whenever the buffer is drained to the
    /// cut, which the muxed path does on every segment the audio has not run
    /// ahead of the video.
    #[test]
    fn a_last_frame_with_no_successor_runs_one_frame() {
        for (rate, samples_per_frame) in [(48_000u32, 1024u64), (44_100, 1024)] {
            let a = AudioTrack::aac(vec![0x11, 0x90], rate, 2, 128_000);
            let mut s = AudioSegmenter::new(a, 2.0);
            let ticks_per_frame = samples_per_frame * 90_000 / rate as u64;
            for i in 0..10u64 {
                s.push(&[0xFF; 200], i * ticks_per_frame);
            }
            // Everything queued is before the boundary: no successor.
            let (_, base, out) = s.take_pending_samples(u64::MAX / 2).expect("a fragment");
            assert_eq!(out.len(), 10);
            let stride = out[0].duration as u64;
            assert!(
                (stride as i64 - samples_per_frame as i64).abs() <= 1,
                "{rate} Hz: one frame is {samples_per_frame} samples, got {stride}"
            );
            assert!(
                (out[9].duration as i64 - stride as i64).abs() <= 1,
                "{rate} Hz: the last frame must run a real frame, not to the cut: {}",
                out[9].duration
            );
            assert_eq!(base, 0);
        }
    }

    /// A gap before the last frame is not copied onto it as its duration.
    #[test]
    fn a_source_gap_does_not_stretch_the_last_frame() {
        let a = AudioTrack::aac(vec![0x11, 0x90], 48_000, 2, 128_000);
        let mut s = AudioSegmenter::new(a, 2.0);
        for i in 0..5u64 {
            s.push(&[0xFF; 200], i * 1920);
        }
        // Ten frames lost, then one more.
        s.push(&[0xFF; 200], 15 * 1920);
        let (_, _, out) = s.take_pending_samples(u64::MAX / 2).expect("a fragment");
        assert_eq!(out.len(), 6);
        assert_eq!(out[4].duration, 11 * 1024, "the gap itself is real and stays");
        assert_eq!(out[5].duration, 1024, "the frame after it is one frame long");
    }

    /// The new source's audio at an input switch replaces what the old one
    /// buffered past it: every pending frame from the cut on goes, the base
    /// the shed cap counts from is what is left, and the next frame goes in
    /// at the cut, after the last kept frame.
    #[test]
    fn trim_from_removes_from_the_cut_and_keeps_the_base() {
        let a = AudioTrack::aac(vec![0x11, 0x90], 48_000, 2, 128_000);
        let mut s = AudioSegmenter::new(a, 2.0);
        for i in 0..10u64 {
            s.push(&[i as u8; 4], 90_000 + i * 1920);
        }
        // The cut half a frame into frame 6: frames 7..9 go, frame 6 stays
        // and runs to the frame pushed next.
        let cut = 90_000 + 6 * 1920 + 960;
        assert_eq!(s.trim_from(cut), Trim::Trimmed { removed_90k: 3 * 1920 });
        assert_eq!(s.samples.len(), 7);
        assert_eq!(s.segment_base_dts, Some(48_000));
        s.push(&[0xAA; 4], cut);
        s.push(&[0xAB; 4], cut + 1920);
        let (_, base, out) = s.take_pending_samples(u64::MAX / 2).expect("a fragment");
        assert_eq!(base, 48_000);
        let data: Vec<u8> = out.iter().map(|x| x.data[0]).collect();
        assert_eq!(data, [0, 1, 2, 3, 4, 5, 6, 0xAA, 0xAB]);
        assert_eq!(out[6].duration, 512, "the last kept frame runs to the new head: an overlap");
        assert!(out.iter().all(|x| x.duration > 0));
        let end: u64 = base + out.iter().map(|x| u64::from(x.duration)).sum::<u64>();
        assert_eq!(end, (cut + 2 * 1920) * 48_000 / 90_000, "no gap, no overlap stated");

        // A cut at a frame's own decode time removes that frame too; one
        // with nothing pending past it removes nothing.
        let mut s = AudioSegmenter::new(AudioTrack::aac(vec![0x11, 0x90], 48_000, 2, 128_000), 2.0);
        for i in 0..4u64 {
            s.push(&[0xFF; 4], i * 1920);
        }
        assert_eq!(s.trim_from(2 * 1920), Trim::Trimmed { removed_90k: 2 * 1920 });
        assert_eq!(s.samples.len(), 2);
        assert_eq!(s.trim_from(2 * 1920), Trim::Trimmed { removed_90k: 0 });
        assert_eq!(s.trim_from(0), Trim::Trimmed { removed_90k: 2 * 1920 });
        assert!(s.samples.is_empty() && s.segment_base_dts.is_none(), "nothing left to count from");
    }

    /// Audio already handed out for a fragment cannot be taken back: a cut
    /// inside it removes nothing, and one at its end trims what is pending.
    #[test]
    fn trim_from_refuses_behind_the_published_end() {
        let a = AudioTrack::aac(vec![0x11, 0x90], 48_000, 2, 128_000);
        let mut s = AudioSegmenter::new(a, 2.0);
        for i in 0..10u64 {
            s.push(&[0xFF; 4], i * 1920);
        }
        // Frames 0..4 go out; frame 5 (5120) is what the fragment ran to.
        let (_, _, out) = s.take_pending_samples(5_000).expect("a fragment");
        assert_eq!(out.len(), 5);
        assert_eq!(s.trim_from(4 * 1920), Trim::BehindPublished);
        assert_eq!(s.trim_from(5 * 1920 - 1), Trim::BehindPublished);
        assert_eq!(s.samples.len(), 5, "nothing removed");
        assert_eq!(s.trim_from(5 * 1920), Trim::Trimmed { removed_90k: 5 * 1920 });
        assert!(s.samples.is_empty());
        s.push(&[0xAA; 4], 5 * 1920);
        let (_, base, out) = s.take_pending_samples(u64::MAX / 2).expect("a fragment");
        assert_eq!((base, out.len()), (5_120, 1), "joined at the published end");
    }

    /// The published end in source 90 kHz is the first cut `trim_from`
    /// takes; and a fragment taken short of `hold_from` leaves a later cut
    /// there removing nothing published — it stops at the start of the
    /// pending frame the cut falls in, or at the cut when it falls before
    /// every pending frame.
    #[test]
    fn hold_from_keeps_a_later_cut_out_of_what_is_published() {
        let fresh = || {
            let mut s = AudioSegmenter::new(AudioTrack::aac(vec![0x11, 0x90], 48_000, 2, 128_000), 2.0);
            for i in 0..10u64 {
                s.push(&[0xFF; 4], 90_000 + i * 1920);
            }
            s
        };
        let mut s = fresh();
        assert_eq!(s.published_end_90k(), None);
        assert_eq!(s.hold_from(90_000 + 10 * 1920), None, "ahead of the last pushed");
        // A cut inside frame 6: a fragment stops at its start.
        let cut = 90_000 + 6 * 1920 + 700;
        let hold = s.hold_from(cut).expect("behind the last pushed");
        assert_eq!(hold, (90_000 + 6 * 1920) * 48_000 / 90_000);
        let (_, _, out) = s.take_pending_samples(hold).expect("a fragment");
        assert_eq!(out.len(), 6);
        assert_eq!(s.published_end_90k(), Some(90_000 + 6 * 1920));
        assert!(matches!(s.trim_from(cut), Trim::Trimmed { .. }), "the cut removes nothing published");
        assert_eq!(s.trim_from(90_000 + 6 * 1920 - 1), Trim::BehindPublished);

        // On a frame's own start; and before every pending frame.
        let mut s = fresh();
        assert_eq!(s.hold_from(90_000 + 3 * 1920), Some((90_000 + 3 * 1920) * 48_000 / 90_000));
        s.take_pending_samples((90_000 + 4 * 1920) * 48_000 / 90_000).unwrap();
        assert_eq!(s.hold_from(90_000 + 2 * 1920 + 5), Some((90_000 + 2 * 1920 + 5) * 48_000 / 90_000));

        // The published end rounds up, and wraps with the source's 33 bits.
        let mut s = AudioSegmenter::new(AudioTrack::aac(vec![0x12, 0x10], 44_100, 2, 128_000), 2.0);
        s.push(&[0xFF; 4], (1 << 33) - 1_000);
        s.push(&[0xFF; 4], 1_090);
        s.take_pending_samples(u64::MAX / 2).unwrap();
        let end = s.published_end.unwrap();
        assert_eq!(s.published_end_90k(), Some((end * 90_000).div_ceil(44_100) & ((1 << 33) - 1)));
        assert!(s.published_end_90k().unwrap() < 4_000, "past the wrap");
    }

    /// A cut back across the 33-bit wrap lands a lap down, and the frames
    /// pushed after it unwrap from there — `PtsUnwrap` alone counts a wrap
    /// only going forwards, and put them a whole lap ahead.
    #[test]
    fn trim_from_rewinds_across_the_33_bit_wrap() {
        const LAP: u64 = 1 << 33;
        let a = AudioTrack::aac(vec![0x11, 0x90], 48_000, 2, 128_000);
        let mut s = AudioSegmenter::new(a, 2.0);
        // From 10 frames before the wrap to PTS 1_000 just past it.
        let first = LAP + 1_000 - 10 * 1920;
        for i in 0..=10u64 {
            s.push(&[0xFF; 4], (first + i * 1920) & (LAP - 1));
        }
        assert_eq!(s.samples.back().map(|f| f.dts_ts), Some((LAP + 1_000) * 48_000 / 90_000));
        // The new head 9 000 ticks back, before the wrap.
        let head = LAP - 8_000;
        assert_eq!(s.trim_from(head), Trim::Trimmed { removed_90k: 5 * 1920 });
        s.push(&[0xAA; 4], head);
        s.push(&[0xAB; 4], (head + 1920) & (LAP - 1));
        s.push(&[0xAC; 4], (head + 2 * 1920) & (LAP - 1));
        s.push(&[0xAD; 4], (head + 5 * 1920) & (LAP - 1));
        let d: Vec<u64> = s.samples.iter().map(|f| f.dts_ts).collect();
        let want: Vec<u64> = [0u64, 1, 2, 5].iter().map(|k| (head + k * 1920) * 48_000 / 90_000).collect();
        assert_eq!(d[d.len() - 4..], want[..], "on the lap the cut landed on");
        assert!(d.windows(2).all(|w| w[1] > w[0]), "{d:?}");

        // On the first lap there is no lap below to land on: refused.
        let mut s = AudioSegmenter::new(AudioTrack::aac(vec![0x11, 0x90], 48_000, 2, 128_000), 2.0);
        s.push(&[0xFF; 4], 1_000);
        assert_eq!(s.trim_from(LAP - 8_000), Trim::BehindPublished);
        assert_eq!(s.samples.len(), 1);
    }

    #[test]
    fn audio_take_pending_for_muxing() {
        let a = AudioTrack::aac(vec![0x11, 0x90], 48000, 2, 128_000);
        let mut s = AudioSegmenter::new(a, 2.0);
        for i in 0..10 {
            s.push(&[0xFF; 100], (i * 1920) as u64);
        }
        let result = s.take_pending_samples(20_000);
        assert!(result.is_some());
        let (seq, _base, samples) = result.unwrap();
        assert_eq!(seq, 0);
        assert_eq!(samples.len(), 10);
    }
}
