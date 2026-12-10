// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! One continuous media timeline for a CMAF output, whatever the source's
//! timestamps do.
//!
//! The segmenters write a sample at its decode time (a video picture's PTS
//! less its composition offset, since edge#156) with its duration the step
//! to the next one, and take a fragment's `tfdt` from its first sample. A source whose timestamps jump — a `media_player` loop, an
//! input switch, a restarted encoder, a PES stamped on the wrong clock — put
//! the jump into the published media: at a loop of the 29.97 fps VH1 clip one
//! video sample ran +16 543.6 s and the IDR after it repeated the frame before
//! it, one audio sample ran +58.9 s, and the segment holding the loop ran
//! 3.98 s with two IDRs. A player stalls there. Nothing in the playlist said
//! so, and nothing could: a fragment carrying both sides of a jump cannot be
//! described by `#EXT-X-DISCONTINUITY`, which applies between segments.
//!
//! So the output keeps one timeline of its own: every timestamp is the
//! source's plus an offset, 0 until the source first jumps (a clean source is
//! published exactly as before). A timestamp is taken as it is when it is
//! continuous with its own track — within [`OWN_WINDOW_90K`] of the newest
//! one the track has had — or sits within [`CROSS_WINDOW_90K`] of the other
//! track's newest where the offsets and the other track allow it (below; a
//! track that paused while the other ran on and came back on the
//! programme's clock is a gap, and stays one, in sync). Otherwise the
//! offsets already in use are tried — the other track may have met the same
//! jump first, or the source may be coming back from a short excursion —
//! and only when none makes it continuous does a new offset place it one
//! step (the track's smallest recent step) after the track's newest
//! timestamp.
//!
//! Sharing offsets keeps audio and video together across a jump: a source
//! that moves to another clock moves both tracks by the same amount, and the
//! second track to see it takes the first one's offset rather than inventing
//! its own a frame or two off. The price of a new offset is a seam: the
//! content on either side is joined end to end, so a real gap in the source
//! across a discontinuity is closed.
//!
//! The offsets are shared by every CMAF output of a flow
//! ([`CmafTimeline::for_flow`]), not kept per output. The flow's renditions
//! (a DVR session's main and all-intra proxy, any two CMAF outputs) share
//! one wall-clock epoch keyed by flow (`FlowClock`), so they must publish
//! one media timeline: an output restarted after a jump — a config edit to
//! its bitrate restarts that output alone — started over at offset 0 and
//! published the source's raw timestamps while its sibling kept the offset
//! it had absorbed, hours apart; each then re-anchored the other's epoch on
//! every segment. A track's first timestamp takes the offset the flow's
//! *programme* is on — the one the output furthest along last moved both
//! its tracks onto (its only track, for a single-track output) — so a
//! restarted output lands where its siblings are, and a jump one output
//! meets first is taken up by the others as theirs. One track's excursion
//! moves no programme: an output started while a sibling's audio sat 60 s
//! back used to take that audio's offset for its first picture and publish
//! the video 60 s off its sibling. A track whose sibling has gone quiet —
//! no timestamp while this one came a cross window, the audio of a switch
//! to a video-only backup — moves the programme alone: the flow's offset
//! used to stay where both tracks last were, so an output started after the
//! video met a jump on its own published it hours off its sibling. A second
//! track whose first timestamp the programme's offset does not put near the
//! first track's (audio stamped 60 s back, met by an output started inside
//! the excursion) takes the offset that does, as its siblings did.
//!
//! An RTMP connection keeps a timeline of its own, shared with nothing
//! ([`CmafTimeline::with_lone_gap`]), on which a track with no other beside
//! it keeps a pause of up to 10 s as a gap rather than closing it — unless
//! an offset already in use puts the step within the track's own window.
//!
//! **The cross window is directed.** A track may step back within
//! [`OWN_WINDOW_90K`] of its newest timestamp and keep its offset: that is a
//! B-frame source's presentation order (the video is mapped by PTS, in
//! decode order), and on audio an overlap the output drops
//! (`buffer_audio_frames`), keeping the A/V relation. Past its own window:
//!
//! - Onto the offset the other track is on, from another — the other met
//!   this jump first, or this track is coming back from an excursion — a
//!   track may step forwards (a gap in it), and the audio backwards too:
//!   audio stamped 60 s back comes back to the video's clock behind the
//!   audio just published. The other track's offset is tried before a step
//!   of the track's own: of both tracks jumping 2 s forward with the video
//!   ahead in the mux, the video's step past the cross window opened an
//!   offset and the audio's own step, still near the video, used to keep
//!   its gap — A/V 2 s apart for good. "Its own" is a matter of offsets, not
//!   of which output opened one: a sibling output that found an excursion's
//!   offset comes back from it the same way.
//! - The video never steps back past its own window: nothing drops a
//!   picture, and one behind a picture already published is a zero-length
//!   sample and an overlapping `tfdt`. An input switch the audio met first,
//!   from a feed whose video ran 1.1 s ahead of its audio to a level one,
//!   stepped the video back 1.04 s onto the audio's new offset. The video
//!   takes a new offset instead, and with both tracks off the programme on
//!   different offsets, the one behind joins the other: the new feed is
//!   published in its own A/V relation.
//! - On the programme's offset, a step forwards within the cross window is a
//!   gap when the other track ran through it (a pause of this track) or
//!   leapt too (a jump both meet). Otherwise it is in doubt (`Doubt`): one
//!   picture or half a second of audio stamped 2 s ahead, and a jump of the
//!   source's that the other track has yet to meet, look alike until the
//!   track's next timestamps. The video places the picture one step on, and
//!   goes on with the gap only when its next picture lands on as that one
//!   did; the audio takes the gap, and steps back to where it was when the
//!   source does, in its old relation to the video. A stray timestamp 2 s
//!   ahead used to be taken as a gap, and its track published 2 s off the
//!   other for good. When the video then meets the same step back past its
//!   own window, the return was a switch both tracks met, not the end of a
//!   stray: the video opens an offset, and the audio goes on on it.
//! - A track on the other's offset that steps back further than its own
//!   window is a source jump: both tracks of a switch to a feed 1.5 s
//!   behind, a 2 s clip looping from its start, used to pass as "within 3 s
//!   of the other track" and publish 1.5 s backwards; the first track to see
//!   one now opens an offset and the other track takes it.
//!
//! A track goes on from where a move lands it, so a return well past its
//! own window is measured from the return, not from the excursion's newest.
//!
//! **A video track's newest is where its pictures went**, not its last
//! timestamp: a picture whose PES carried none
//! ([`CmafTimeline::note_unstamped_picture`]) is placed a frame past the one
//! before it by the segmenter, and the next timestamp is judged against
//! the last of them — the frame the span between two decode times shows over
//! the pictures between, as the segmenter learns it, or, where that frame
//! would move them half a window or more off the frame already learned and
//! the audio, still sending, does not show the source ran on (the stamp
//! keeps its A/V relation within the own window), the frame already
//! learned, the decode times of two stamped pictures in a row teaching it
//! too: a span can hide a jump (three source seconds over fifty pictures is
//! a plausible 60 ms a picture), and taken as frames, the jump left the
//! video on its offset while the audio, stamped every frame, took it as a
//! jump — A/V apart for good. Audio that has had no timestamp for longer
//! than the own window, by the pictures since at the frame learned, has
//! stopped, and is not asked ([`CmafTimeline::map`]). Judged
//! against the last timestamp alone, a source stamping only its
//! random-access points had each stamp less than a second on a step past
//! its own window — closed a frame on a video-only output, its segments
//! overlapping — and one stepping back under a second behind that stamp
//! kept, though seconds behind its pictures: a restart in the segmenter
//! (edge#212).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

/// One lap of the 33-bit PTS clock.
const LAP_90K: u64 = 1 << 33;
const MASK_33: u64 = LAP_90K - 1;

/// How far (90 kHz) a timestamp may sit from its track's newest and still be
/// continuous with it: 1 s either way. Backwards covers a B-frame source's
/// decode-order PTS; forwards a PES carrying up to 700 ms of audio, a
/// dropped frame or two, and a stall shorter than a second.
pub(super) const OWN_WINDOW_90K: i64 = 90_000;

/// How far (90 kHz) a timestamp may sit from the *other* track's newest and
/// still be on the programme's clock: 3 s, past the video lead of a hardware
/// encoder (the witness source runs ~1.1 s) with room to spare, and three
/// orders of magnitude inside any clip loop or clock change. A track that has
/// come this far since the other's last timestamp has the other gone quiet;
/// the RTMP output's silence takes a picture the audio has run this far past
/// for one that has gone (`output_rtmp::FlvTimeline::live_picture`).
pub(crate) const CROSS_WINDOW_90K: i64 = 3 * 90_000;

/// Offsets remembered, newest last. A source coming back from an excursion
/// finds the offset it had; more than a handful of live timelines at once
/// is not a source this can help.
const MAX_OFFSETS: usize = 8;

/// Steps remembered per track for the continuation step.
const STEP_HISTORY: usize = 8;

/// The largest step (90 kHz) taken as one frame's: 500 ms.
const MAX_STEP_90K: u64 = 45_000;

/// Half the own window (90 kHz): how far a frame shown by the span between
/// two video timestamps may move the pictures between them off the frame
/// already learned and be learned whatever the other track shows (see
/// [`CmafTimeline::map`], which takes a timestamp whose A/V relation strays
/// from the last one's by up to the whole own window for the source running
/// on).
const HALF_WINDOW_90K: u64 = OWN_WINDOW_90K as u64 / 2;

/// Signed distance `a - b` on the 33-bit circle.
pub(super) fn circ(a: u64, b: u64) -> i64 {
    let d = a.wrapping_sub(b) & MASK_33;
    if d >= LAP_90K / 2 { d as i64 - LAP_90K as i64 } else { d as i64 }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track {
    Video,
    Audio,
}

#[derive(Debug, Default)]
struct Line {
    /// Added to the source timestamp (mod 2^33).
    offset: u64,
    /// The newest output timestamp.
    newest: Option<u64>,
    /// The previous source timestamp, for the step measurement.
    last_src: Option<u64>,
    /// The last two steps between source timestamps, the newest first, and
    /// recent positive ones.
    last_steps: [Option<i64>; 2],
    steps: [u64; STEP_HISTORY],
    n_steps: usize,
    /// The furthest output timestamp the track has reached, and how far
    /// (90 kHz) it has come in all: its progress, which audio stepping back
    /// over audio it already sent does not count twice.
    reach: Option<u64>,
    advance: u64,
    /// The other track's `advance` when this track last had a timestamp, and
    /// when it had the one before: how far this track has come since the
    /// other last had one says whether the other has gone quiet, and how far
    /// the other has come since this track's last two is what a step of this
    /// track's past its own window is measured against (a pause the other ran
    /// through). Two, not one: the demuxer hands a picture over when the
    /// next one's PES begins, so the audio that ran through a gap in the
    /// video is mapped before the picture ahead of the gap.
    other_at_last: u64,
    other_at_prev: u64,
    /// The pictures handed out since the other track last had a timestamp,
    /// stamped or not (video; the audio's own timestamps since the video's
    /// last on the audio's line, read by nothing): how long the other track
    /// has gone without one, which its `advance` and this track's do not
    /// say of a sparsely stamped source (see [`CmafTimeline::map`]).
    since_other: u64,
    /// How many times the source has stepped this track forward further than
    /// any frame, and the other track's count when this one had its last
    /// timestamp but one: the other leaping since shows a step of this
    /// track's past its own window to be a jump of the source's, which both
    /// meet.
    leaps: u64,
    other_leaps: u64,
    other_leaps_prev: u64,
    /// A step past this track's own window that nothing yet shows to be the
    /// source's (see [`Doubt`]).
    doubt: Option<Doubt>,
    /// Where the audio stood before it last stepped back from a step taken
    /// in doubt, while it has not come past there again: if the video then
    /// cannot follow, the return was a switch both met (see `map`).
    back_from: Option<u64>,
    /// Where the next timestamp opens an offset if no rule places it, for
    /// that timestamp only (see [`CmafTimeline::continue_at`]).
    continue_at: Option<u64>,
    /// Pictures handed out without a timestamp since the track's last one
    /// ([`CmafTimeline::note_unstamped_picture`]), and the frame they step
    /// by: the span between two decode times over the pictures it covers,
    /// where that is a plausible one (`segmenter::PLAUSIBLE_FRAME_STEP_90K`)
    /// and nothing shows it to hide a jump (see [`CmafTimeline::map`]), or
    /// the smallest recent step between the decode times of two pictures
    /// each stamped (`stamped_steps`, since the last picture without one).
    /// Video only, of a source that stamps one picture in a few or only its
    /// random-access points; with none, the track is judged as before.
    /// `last_decode` is the decode time of the track's last timestamp
    /// ([`CmafTimeline::map_picture`]; the timestamp itself where none is
    /// given).
    unstamped: u64,
    frame: Option<u64>,
    stamped_steps: [u64; STEP_HISTORY],
    n_stamped_steps: usize,
    last_decode: Option<u64>,
    /// This track's output timestamp less the other's newest, at its last
    /// timestamp: whether a timestamp after pictures without one keeps the
    /// A/V relation on the track's offset.
    /// Not where this timestamp moved the track onto another offset than the
    /// other track's — the other is yet to follow it, so the relation is no
    /// measure of the source's: measured there, the audio of a failover then
    /// following the video put the next span out of relation, and the frame
    /// it showed, the backup's, was refused (A/V 2 s apart for good). Kept
    /// where the track stayed on its offset and the other had already left
    /// it, having met a jump first: the next span hides that jump. Nor
    /// against audio gone quiet or stopped, whose newest stays where it was.
    relation: Option<i64>,
    /// The other track's offset at this track's last timestamp: the other
    /// track leaving the offset this one is on since then is a step this
    /// one's span need not be checked against, the other having met it.
    other_offset_at_last: Option<u64>,
    /// The output decode time of the track's last timestamp: where a new
    /// offset after pictures without one continues — their decode times a
    /// frame apart past it — rather than a frame past the newest
    /// presentation time, which on a B-frame source is a mini-GOP ahead of
    /// them (a hole of three frames, and a stretched GOP, at every jump of
    /// an IBBP source stamping one picture in three).
    last_decode_out: Option<u64>,
}

/// A step of one track forward past its own window, on the programme's
/// offset and near the other track, that the other track neither ran
/// through (as it would a pause of this one) nor met (it has not leapt).
/// It is a jump of the source's that the other track is about to meet — an
/// outage of both, a switch to a feed on the same clock with another video
/// lead — or a stray timestamp — one picture, or half a second of audio,
/// stamped 2 s ahead — and only the track's next timestamps tell which.
/// Taken as a jump the first leaves the track off the other by as much as
/// the tracks' steps differ; taken as a gap the second leaves it 2 s ahead
/// of the other for good, as it used to.
///
/// The video, which cannot step back, places the picture one step on (an
/// offset of its own) and goes on to the programme's offset with the gap only
/// when its next picture lands on as the first did, with the audio still
/// there; a single picture stamped ahead is then passed without a trace. The
/// audio, whose overlap the output drops (`buffer_audio_frames`), takes the
/// gap, and steps back to where it was when the source comes back in the
/// relation to the video it had before, with the video still on the offset.
/// A doubt of the audio's lasts while the audio stays on the offset, and
/// that is safe only because a return the video cannot follow is undone:
/// taken at a switch to a feed with another video lead (the video's own step
/// inside its window), a doubt was still armed minutes later, a switch back
/// found the old relation within reach, and the audio stepped back alone
/// while the video, which cannot, opened an offset — the two 1.25 s apart
/// for good. The audio now goes on on the video's offset (`Line::back_from`).
/// Ending the doubt instead — once the video leaps, or after a cross window
/// of audio — or asking the return for the relation within a quarter
/// second, each cost more scenarios than it saved: where the video's step
/// back stays inside its window, the return is what keeps the tracks on one
/// offset.
#[derive(Debug, Clone, Copy)]
struct Doubt {
    /// The offset the step was on, and where on it the timestamp landed.
    offset: u64,
    landed: u64,
    /// The track's newest less the other's before the step: the relation a
    /// return of the audio finds again.
    relation: i64,
}

impl Line {
    fn note_step(&mut self, src: u64) {
        if let Some(prev) = self.last_src {
            let d = circ(src, prev);
            self.last_steps = [Some(d), self.last_steps[0]];
            if d > 0 && d as u64 <= MAX_STEP_90K {
                self.steps[self.n_steps % STEP_HISTORY] = d as u64;
                self.n_steps += 1;
            }
        }
        self.last_src = Some(src);
    }

    /// The step a continuation takes: the smallest recent one (a frame, or a
    /// PES of audio), else `default`.
    fn step(&self, default: u64) -> u64 {
        self.steps[..self.n_steps.min(STEP_HISTORY)].iter().copied().min().unwrap_or(default)
    }

    /// The track's output reached `ts`: its progress goes on by however far
    /// that is past anything it reached before.
    fn reached(&mut self, ts: u64) {
        match self.reach {
            Some(r) if circ(ts, r) <= 0 => {}
            Some(r) => {
                self.advance = self.advance.saturating_add(circ(ts, r) as u64);
                self.reach = Some(ts);
            }
            None => self.reach = Some(ts),
        }
    }
}

/// What mapping one timestamp did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapped {
    /// The output timestamp (90 kHz, 33 bits).
    pub ts: u64,
    /// The source jump a new offset absorbed here (90 kHz, source minus
    /// where the track continued), when this timestamp opened one.
    pub jump: Option<i64>,
}

/// The offsets a flow's CMAF outputs share.
#[derive(Debug)]
struct Offsets {
    /// Every offset in use, newest last.
    list: Vec<u64>,
    /// The offset the flow's programme is on now: the one the output
    /// furthest along the (common) output timeline last moved its
    /// programme onto — both its tracks, or its only one — and where it
    /// did. An output behind its siblings that meets an old jump moves
    /// too, but at an earlier output time, so it does not take this over;
    /// and one track on an excursion of its own moves no programme.
    current: u64,
    current_at: Option<u64>,
}

impl Default for Offsets {
    fn default() -> Self {
        Self { list: vec![0], current: 0, current_at: None }
    }
}

impl Offsets {
    /// An output's programme moved onto `off` with the furthest of its
    /// tracks at output time `ts`.
    fn moved(&mut self, off: u64, ts: u64) {
        if self.current_at.is_none_or(|at| circ(ts, at) >= 0) {
            self.current = off;
            self.current_at = Some(ts);
        }
    }
}

type SharedOffsets = Arc<Mutex<Offsets>>;

/// Every flow's shared offsets, held weakly: the flow's outputs own them, so
/// a flow whose CMAF outputs have all stopped starts over at offset 0.
static FLOW_OFFSETS: OnceLock<Mutex<HashMap<String, Weak<Mutex<Offsets>>>>> = OnceLock::new();

/// Lock, recovering from poisoning: what sits behind these locks is a list
/// of numbers every one of which is a valid offset.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    }
}

#[derive(Debug)]
pub struct CmafTimeline {
    video: Line,
    audio: Line,
    /// The offset this output's programme is on: the one both its tracks
    /// were last on together (its only track's, before the other has a
    /// timestamp). A track on another offset is on an excursion — a jump
    /// it met first, or an excursion of its own.
    programme: Option<u64>,
    offsets: SharedOffsets,
    /// The longest forward step (90 kHz) a track with no other beside it
    /// keeps as a gap (see [`CmafTimeline::with_lone_gap`]); 0 on a CMAF
    /// output, which closes it.
    lone_gap_90k: u64,
    /// An input switch the output was told of
    /// ([`CmafTimeline::note_discontinuity`]) while the video has not yet
    /// come onto the audio's offset since: whether the audio has had a
    /// timestamp since the switch.
    switch: Option<bool>,
    /// An input switch the output was told of, the video having had no
    /// timestamp since: the frame the old source's pictures ran at (3 003
    /// ticks where none was learned), which bounds the gap the new source's
    /// first stamp may open (see [`CmafTimeline::note_discontinuity`]).
    first_after_switch: Option<u64>,
}

impl Default for CmafTimeline {
    /// A timeline of its own, shared with nothing (tests).
    fn default() -> Self {
        Self {
            video: Line::default(),
            audio: Line::default(),
            programme: None,
            offsets: Arc::default(),
            lone_gap_90k: 0,
            switch: None,
            first_after_switch: None,
        }
    }
}

impl CmafTimeline {
    /// A timeline for one CMAF output of `flow_id`, sharing its offsets with
    /// every other CMAF output of that flow (see the module doc).
    pub fn for_flow(flow_id: &str) -> Self {
        let mut flows = lock(FLOW_OFFSETS.get_or_init(Default::default));
        flows.retain(|_, w| w.strong_count() > 0);
        let offsets = match flows.get(flow_id).and_then(Weak::upgrade) {
            Some(o) => o,
            None => {
                let o: SharedOffsets = Arc::default();
                flows.insert(flow_id.to_string(), Arc::downgrade(&o));
                o
            }
        };
        Self {
            video: Line::default(),
            audio: Line::default(),
            programme: None,
            offsets,
            lone_gap_90k: 0,
            switch: None,
            first_after_switch: None,
        }
    }

    /// A timeline of its own, shared with nothing, that keeps a forward step of up to
    /// `lone_gap_90k` as a gap on a track with no other beside it (an RTMP connection's).
    pub fn with_lone_gap(lone_gap_90k: u64) -> Self {
        Self { lone_gap_90k, ..Self::default() }
    }

    /// `ts` (90 kHz) is where `track`, taken for gone, would be now: for an
    /// output that knows — an RTMP connection whose picture comes back
    /// after the audio ran on alone (`output_rtmp::FlvTimeline::video`).
    /// The track's next timestamp landing forwards near there, on the
    /// programme's offset, is a pause the other track ran through, kept as
    /// a gap; one that is a jump no rule places, or a step placed in doubt,
    /// is continued at `ts` when that is ahead of the track's newest,
    /// rather than one step past it —
    /// continued from its old picture, a return on another clock went as
    /// far behind the other track as it had been away. A timestamp the
    /// rules place otherwise — the old picture handed out late — is placed
    /// as ever: moving the track's newest on to `ts` instead put the
    /// picture before a pause of over 1.5 s on an offset of its own, 2 s
    /// late. For the next timestamp only. CMAF's outputs, which share their
    /// offsets across the flow, never call it.
    pub fn continue_at(&mut self, track: Track, ts: u64) {
        let line = match track {
            Track::Video => &mut self.video,
            Track::Audio => &mut self.audio,
        };
        line.continue_at = Some(ts & MASK_33);
    }

    /// A picture whose PES carried no timestamp, which the video segmenter
    /// places a frame past the one before it (`VideoSegmenter::push`): the
    /// next video timestamp is judged against where the pictures since the
    /// last one went, not against the last alone (see [`Self::map`]).
    pub fn note_unstamped_picture(&mut self) {
        self.video.unstamped = self.video.unstamped.saturating_add(1);
        self.video.since_other = self.video.since_other.saturating_add(1);
    }

    /// An input switch: the stream from here is another source's
    /// (`DemuxedFrame::Discontinuity`). The video's frame, the decode time of
    /// its last stamp and its A/V relation are the old source's, and the new
    /// one's first stamp is not judged by them: the span from the old
    /// source's last stamp to the new one's first is no frame of either, and
    /// a feed at another frame rate had the pictures before its first stamp
    /// placed at the old one's frame and that stamp taken for a step of a
    /// second behind them, A/V 1.1 s apart for good. The pictures handed out
    /// since the old source's last stamp stay where the segmenter put them,
    /// a frame apart past it.
    ///
    /// After the switch, a stamp after pictures without one goes onto the
    /// audio's offset where the audio has had a timestamp since and the
    /// stamp lands near it, no further than its own window behind the
    /// video's newest: the new source's A/V relation, whatever the span from
    /// the old source's pictures. On a sparsely stamped source that first
    /// stamp otherwise stayed on the old offset, within its window, while
    /// the audio took the new source's, apart for good.
    ///
    /// The new source's pictures before its first stamp are not counted
    /// (counted at the old source's frame, a feed at another frame rate had
    /// that stamp taken for a step back behind them, above). So the first
    /// stamp, landing forward of the old source's pictures past its own
    /// window on the video's offset, is where those pictures ran to: a gap —
    /// on a passthrough output, the pictures dropped before the new source's
    /// first random-access point — where the audio has had no timestamp
    /// since and the step is no more than the pictures since at the old
    /// frame (at least 3 003 ticks) and a window, or, on an output that has
    /// had audio, a cross window; or where the audio has had one since, on
    /// this offset, and the stamp lands near it. An output that never had
    /// audio has nothing to read a longer step against, so its clock jumping
    /// up to the cross window ahead across a switch is closed a frame on, as
    /// a lone track's is, not kept as a hole. Judged otherwise, a switch landing 1.9 s before the
    /// first random-access point of a video-only feed stamping only those
    /// was put in doubt by the old source's stopped audio, still near: the
    /// stamp placed a frame past the old pictures, the next back on the
    /// offset with the gap, the first GOP published at half speed, and on a
    /// low-latency output its next GOP's parts at that speed and the video
    /// 1.8 s ahead of its clock for over a minute.
    pub fn note_discontinuity(&mut self) {
        let nominal = super::segmenter::NOMINAL_FRAME_STEP_90K;
        let before = self.video.frame.or(self.first_after_switch).unwrap_or(nominal);
        let v = &mut self.video;
        let unstamped = std::mem::take(&mut v.unstamped);
        if unstamped > 0
            && v.last_decode.is_some()
            && let Some(newest) = v.newest
        {
            let frame = v.frame.unwrap_or(nominal);
            v.newest = Some(newest.wrapping_add(unstamped.saturating_mul(frame)) & MASK_33);
        }
        self.first_after_switch = Some(before);
        v.frame = None;
        v.n_stamped_steps = 0;
        v.last_decode = None;
        v.last_decode_out = None;
        v.relation = None;
        self.switch = Some(false);
    }

    /// Map a source timestamp (90 kHz) of `track` onto the output timeline.
    ///
    /// A video timestamp after pictures handed out without one
    /// ([`Self::note_unstamped_picture`]) — a source stamping one picture in
    /// a few, or only its random-access points — is judged against where
    /// those pictures went: a frame apart past the last timestamp, the
    /// frame the span from it to this one shows where that is a plausible
    /// one (5–200 ms a picture: the source ran on, and this timestamp is
    /// continuous with them), else the frame the source last showed (3003
    /// ticks before it has shown one), as the segmenter places them — but
    /// a frame that would move those pictures half a window or more off the
    /// one already learned only where the audio shows the source ran on
    /// (this timestamp keeps its A/V relation within the own window), or
    /// there is no audio to ask — none, gone quiet, or stopped: no audio
    /// timestamp since the last video one, the pictures since, at the frame
    /// learned, running past the own window — as a span can hide a jump.
    /// Spans and frames are of decode times ([`Self::map_picture`]). Its own
    /// window, the offsets that fit and a new offset's step are all measured
    /// from the last of them. A span learned unchecked took a jump of a
    /// second or more as frames, the video on its offset and the audio
    /// stepping: A/V apart for good. Judged against the last timestamp
    /// alone, a video-only source stamping less than once a second had every
    /// stamp taken for a step past its own window and closed a frame on, its
    /// pictures placed seconds past the next stamp; and a source stepping
    /// back past its pictures — its audio taken across as a jump — had a
    /// stamp kept within a second of the last though its pictures had run
    /// two seconds past it, published three seconds back without its audio
    /// (edge#212).
    pub fn map(&mut self, track: Track, src: u64) -> Mapped {
        self.map_decoding(track, src, src)
    }

    /// Map a picture's presentation timestamp `pts` (90 kHz) onto the output
    /// timeline as [`Self::map`] does, `dts` being its decode time — its PTS
    /// less the composition offset its PES gave, as the video segmenter
    /// writes it. The frame is learned from decode times: in decode order
    /// the presentation times of a B-frame source step by two frames and
    /// more (an IBP source's f, 3f, 2f, 5f, 4f; a B-pyramid's), so two
    /// pictures stamped in a row, taken by their PTS, taught two frames, and
    /// a source that then stopped stamping every picture as its clock jumped
    /// had its pictures placed two frames apart, the stamp a GOP behind
    /// them, and A/V 2–7 s apart for good.
    pub fn map_picture(&mut self, pts: u64, dts: u64) -> Mapped {
        self.map_decoding(Track::Video, pts, dts)
    }

    /// [`Self::map`], `decode` being the timestamp's decode time.
    fn map_decoding(&mut self, track: Track, src: u64, decode: u64) -> Mapped {
        let src = src & MASK_33;
        let decode = decode & MASK_33;
        let programme = self.programme;
        let lone_gap = self.lone_gap_90k;
        let (me, other) = match track {
            Track::Video => (&mut self.video, &mut self.audio),
            Track::Audio => (&mut self.audio, &mut self.video),
        };
        let continue_at = me.continue_at.take();
        // An input switch the video has not yet joined the audio after: the
        // audio having had a timestamp since it is what a stamp after
        // pictures without one joins (see `note_discontinuity`).
        let switch = self.switch;
        if track == Track::Audio && switch.is_some() {
            self.switch = Some(true);
        }
        // The video's first timestamp since the switch, and the old source's
        // frame (see `note_discontinuity`).
        let first_after_switch =
            if track == Track::Video { self.first_after_switch.take() } else { None };
        // The pictures handed out without a timestamp since the last one
        // (see above) are where the track is now: its newest moves on to the
        // last of them, a frame apart past it — the frame the span to this
        // timestamp shows over them where that is a plausible one, which is
        // learned, else the one last learned — before anything is judged.
        // A span can hide a jump: one source second over fifty pictures is
        // 20 ms a picture, and three over fifty 60 ms, each plausible, so
        // the jump would be taken up by the pictures and this timestamp
        // kept on its offset, while the other track, stamped every frame,
        // meets it as a jump: A/V apart by it for good. So a frame that
        // moves those pictures half a window or more off the frame already
        // learned is learned only where the other track shows the source
        // ran on — this timestamp on the track's offset keeps its relation
        // to the other track's newest as at the last timestamp, within the
        // track's own window (a second: the other track, read where it has
        // got to, runs up to a gap's length off a relation measured just
        // after one) — or there is no other track to ask, or it has gone
        // quiet, or it has stopped (below), or the last timestamp left no
        // relation (one past its own window, a step the track met);
        // otherwise they are placed by the frame learned, and the timestamp
        // is judged as a step against them. Two timestamps on pictures in a
        // row teach the frame too (the smallest recent step between their
        // decode times), so a source that stops stamping every picture as
        // its clock jumps is judged by its own frame, not one its jump
        // shows. Spans and steps are of decode times: in decode order a
        // B-frame source's presentation times step by two frames and more.
        let unstamped = std::mem::take(&mut me.unstamped);
        let prev_decode_out = me.last_decode_out;
        let mut placed = 0;
        if let (Some(prev), Some(newest)) = (me.last_decode, me.newest) {
            let span = u64::try_from(circ(decode, prev)).ok();
            if unstamped == 0 {
                if let Some(step) = span.filter(|s| super::segmenter::PLAUSIBLE_FRAME_STEP_90K.contains(s)) {
                    me.stamped_steps[me.n_stamped_steps % STEP_HISTORY] = step;
                    me.n_stamped_steps += 1;
                    me.frame = me.stamped_steps[..me.n_stamped_steps.min(STEP_HISTORY)].iter().copied().min();
                }
            } else {
                me.n_stamped_steps = 0;
                let shown = span
                    .map(|span| span / (unstamped + 1))
                    .filter(|f| super::segmenter::PLAUSIBLE_FRAME_STEP_90K.contains(f));
                let moves_far = |f: u64, learned: u64| f.abs_diff(learned).saturating_mul(unstamped) >= HALF_WINDOW_90K;
                let other_quiet = other.newest.is_some()
                    && me.advance.saturating_sub(other.other_at_last) > CROSS_WINDOW_90K as u64;
                // Gone quiet is judged by this track's progress, which moves
                // only at its stamps, a GOP behind on such a source: the
                // audio of a switch to a video-only feed stamping only its
                // random-access points was still asked at the next stamp,
                // its newest the one before the switch, and a new frame
                // there (25 to 50 fps) refused — that GOP published at half
                // speed and the video 2 s off its clock for good. The other
                // track has stopped when the pictures handed out since its
                // last timestamp, at the frame learned, run past the own
                // window: past the 700 ms MPEG-TS lets a PTS go unrepeated,
                // with room for a frame learned at a slower rate than the
                // source has moved to. By the frame learned, not the one in
                // question: a jump's span stretches each picture, and a
                // track merely between two PES would be taken for stopped.
                let other_stopped = other.newest.is_some()
                    && me.frame.is_some_and(|f| me.since_other.saturating_mul(f) > OWN_WINDOW_90K as u64);
                // The other track has left this track's offset since the
                // last timestamp — it met a jump, or a switch, this span
                // hides — so the source did not run on: the frame is not
                // learned from the span unless it is near the one learned.
                let ran_on = match (other.newest, me.relation) {
                    (Some(_), _)
                        if !other_quiet
                            && !other_stopped
                            && other.offset != me.offset
                            && me.other_offset_at_last == Some(me.offset) =>
                    {
                        false
                    }
                    (Some(o), Some(r)) if !other_quiet && !other_stopped => {
                        (circ((src + me.offset) & MASK_33, o) - r).unsigned_abs() <= OWN_WINDOW_90K as u64
                    }
                    _ => true,
                };
                if let Some(f) = shown
                    && (ran_on || me.frame.is_none_or(|learned| !moves_far(f, learned)))
                {
                    me.frame = Some(f);
                }
            }
            if unstamped > 0 {
                let frame = me.frame.unwrap_or(super::segmenter::NOMINAL_FRAME_STEP_90K);
                placed = unstamped.saturating_mul(frame);
                me.newest = Some(newest.wrapping_add(placed) & MASK_33);
            }
        }
        // Whether the other track has stopped, as above, for the relation
        // this timestamp leaves.
        let other_stopped_now = other.newest.is_some()
            && me.frame.is_some_and(|f| me.since_other.saturating_mul(f) > OWN_WINDOW_90K as u64);
        me.last_decode = Some(decode);
        me.since_other = me.since_other.saturating_add(1);
        other.since_other = 0;
        // Whether the track's last two steps were longer than any frame's
        // (or it has had none): a slow picture source, whose pictures the
        // demuxer hands out an interval late. One long step is a few lost
        // pictures, before an outage as often as not.
        let slow = me.last_steps.iter().all(|s| s.is_none_or(|d| d > MAX_STEP_90K as i64));
        let leapt = me.last_src.is_some_and(|prev| circ(src, prev) > MAX_STEP_90K as i64);
        let other_leapt = other.leaps > me.other_leaps_prev;
        me.note_step(src);
        // How far the other track has come since this one's last timestamp
        // but one; and whether it has gone quiet — this track has come a
        // cross window since the other last had one (the audio of a switch
        // to a video-only backup).
        let other_ran = other.advance.saturating_sub(me.other_at_prev);
        let other_quiet = other.newest.is_some()
            && me.advance.saturating_sub(other.other_at_last) > CROSS_WINDOW_90K as u64;
        let other_newest = other.newest;
        let near_other = |ts: u64| other_newest.is_some_and(|o| circ(ts, o).abs() <= CROSS_WINDOW_90K);
        let Some(newest) = me.newest else {
            // A track's first timestamp takes the offset its programme is
            // on — the other track's, or on this output's first timestamp
            // the one the flow is on: another output of the flow may
            // already have moved off the source's clock. When that does not
            // put it on the other track's clock it is on an excursion of
            // its own (audio stamped 60 s back, met by an output started
            // inside it), which another output may be on already.
            me.offset = match programme {
                Some(p) if other_newest.is_some() && !near_other((src + p) & MASK_33) => {
                    let offsets = lock(&self.offsets);
                    let near = |off: &u64| near_other((src + off) & MASK_33);
                    offsets.list.iter().rev().copied().find(near).unwrap_or(p)
                }
                Some(p) => p,
                None => lock(&self.offsets).current,
            };
            let ts = (src + me.offset) & MASK_33;
            me.newest = Some(ts);
            me.reached(ts);
            me.other_at_last = other.advance;
            me.other_at_prev = other.advance;
            me.other_leaps = other.leaps;
            me.other_leaps_prev = other.leaps;
            me.relation = other_newest.map(|o| circ(ts, o));
            me.other_offset_at_last = other_newest.map(|_| other.offset);
            me.last_decode_out = Some(decode.wrapping_add(me.offset) & MASK_33);
            if other_newest.is_none() || me.offset == other.offset {
                self.programme = Some(me.offset);
            }
            return Mapped { ts, jump: None };
        };
        let own_offset = me.offset;
        let other_offset = other_newest.map(|_| other.offset);
        // The other track's offset, unless it is there only in doubt (a
        // picture placed one step on until its step shows real).
        let other_settled = other_offset.filter(|_| other.doubt.is_none());
        let on_programme = programme == Some(own_offset);
        let doubt = me.doubt.take();
        let in_own = |own: i64| (-OWN_WINDOW_90K..=OWN_WINDOW_90K).contains(&own);
        // Past its own window, onto the offset the other track is on, from
        // another: the other met this jump first, or this track is coming
        // back from an excursion. Forwards, a gap in this track. Backwards
        // only the audio — audio stamped 60 s back returning behind the
        // audio just published, an overlap the output drops
        // (`buffer_audio_frames`). Nothing drops a picture: behind one
        // already published it is a zero-length sample and an overlapping
        // `tfdt`, so the video takes a new offset instead.
        let joins = |off: u64, ts: u64, own: i64| {
            near_other(ts)
                && other_offset == Some(off)
                && other_offset != Some(own_offset)
                && (own > 0 || track == Track::Audio)
        };
        let fits = |off: u64| -> Option<u64> {
            let ts = (src + off) & MASK_33;
            let own = circ(ts, newest);
            (in_own(own) || joins(off, ts, own)).then_some(ts)
        };
        // Among the offsets in use, also forwards from the programme's onto
        // one neither track is on: the source back on a clock it left, with
        // a gap.
        let fits_listed = |off: u64| -> Option<u64> {
            let ts = (src + off) & MASK_33;
            let own = circ(ts, newest);
            fits(off).or((own > 0 && on_programme && near_other(ts)).then_some(ts))
        };
        let mut new_doubt = None;
        let mut placing_in_doubt = false;
        let mut returned = false;
        let chosen: Option<(u64, u64)> = 'choose: {
            // After an input switch, onto the audio's offset where the audio
            // has had a timestamp since (see `note_discontinuity`).
            if track == Track::Video
                && switch == Some(true)
                && unstamped > 0
                && let Some(o) = other_settled.filter(|o| *o != own_offset)
            {
                let ts = (src + o) & MASK_33;
                if circ(ts, newest) >= -OWN_WINDOW_90K && near_other(ts) {
                    break 'choose Some((o, ts));
                }
            }
            // The first stamp after an input switch, forward of the old
            // source's pictures past its own window: the new source's
            // pictures before it, not counted, ran there — a gap (see
            // `note_discontinuity`), never a step in doubt.
            if let Some(before) = first_after_switch.filter(|_| unstamped > 0) {
                let ts = (src + own_offset) & MASK_33;
                let own = circ(ts, newest);
                let gap = if switch == Some(true) {
                    other_settled == Some(own_offset) && near_other(ts)
                } else {
                    let frame = before.max(super::segmenter::NOMINAL_FRAME_STEP_90K);
                    let pictures = unstamped.saturating_add(1).saturating_mul(frame);
                    let pictures = i64::try_from(pictures).unwrap_or(i64::MAX);
                    // A cross window at least only where the output has had
                    // audio: a source that never had any has nothing the
                    // step could be read against, and its clock jumping
                    // ahead across a switch is closed, as a lone track's is.
                    let floor = if other_newest.is_some() { CROSS_WINDOW_90K } else { 0 };
                    own <= floor.max(pictures.saturating_add(OWN_WINDOW_90K))
                };
                if own > OWN_WINDOW_90K && gap {
                    break 'choose Some((own_offset, ts));
                }
            }
            match doubt {
                // The picture after one placed in doubt: landing on as that
                // one did, with the audio still on the offset, the step was
                // the source's, and the video goes on there with the gap —
                // past the pictures handed out without a timestamp since, a
                // frame apart (a source that stops stamping every picture
                // as its clock jumps).
                Some(d) if track == Track::Video => {
                    let ts = (src + d.offset) & MASK_33;
                    let from_landed = circ(ts, d.landed.wrapping_add(placed) & MASK_33).abs();
                    if other_offset == Some(d.offset)
                        && from_landed <= OWN_WINDOW_90K
                        && circ(ts, newest) > 0
                    {
                        break 'choose Some((d.offset, ts));
                    }
                }
                // The audio after a step taken in doubt: the source back
                // where the audio was, and in the relation to the video it
                // had then, the audio steps back there. A switch back to
                // where the audio was is no return when the video meets it
                // too: the video, which cannot step back with it, moved on —
                // by as much as the switch, or onto an offset of its own
                // already.
                Some(d) if track == Track::Audio && d.offset == own_offset => {
                    let ts = (src + own_offset) & MASK_33;
                    let related =
                        other_newest.is_some_and(|o| (circ(ts, o) - d.relation).abs() <= OWN_WINDOW_90K);
                    if circ(ts, newest) < -OWN_WINDOW_90K && related && other_offset == Some(d.offset) {
                        returned = true;
                        break 'choose Some((own_offset, ts));
                    }
                    new_doubt = Some(d);
                }
                _ => {}
            }
            // The audio stepped back from a step taken in doubt, and the video
            // then met the same step back past its own window and, unable to
            // follow, opened an offset: the return was a switch both tracks
            // met. The audio goes on on the video's offset, in the new
            // feed's relation, where it used to stay behind — the two apart
            // by the switch for good.
            if let Some(from) = me.back_from
                && let Some((o, on)) = other_settled
                    .filter(|o| *o != own_offset)
                    .map(|o| (o, (src + o) & MASK_33))
                    .filter(|&(_, on)| near_other(on) && circ(on, from) >= -OWN_WINDOW_90K)
            {
                break 'choose Some((o, on));
            }
            // Both tracks off the programme, on different offsets: they met
            // one jump and came out of it apart — the audio met an input
            // switch first and opened an offset the video could only have
            // taken by stepping back, so the video opened its own. The track
            // behind joins the other (a gap in it), and the programme forms
            // again on one offset, in the new feed's A/V relation.
            if let (Some(p), Some(o)) = (programme, other_settled)
                && !other_quiet
                && o != own_offset
                && o != p
                && own_offset != p
                && let Some(ts) = fits(o)
            {
                break 'choose Some((o, ts));
            }
            let ts = (src + own_offset) & MASK_33;
            let own = circ(ts, newest);
            if in_own(own) {
                break 'choose Some((own_offset, ts));
            }
            // A track with no other beside it — the output has only this one,
            // or the other has gone quiet — keeps a forward step up to
            // `lone_gap` as a gap: nothing there tells a pause from a jump,
            // and closing every pause past a second (a slide feed, a VFR
            // camera) ran the track's clock behind the source's. 0 (CMAF)
            // closes it, as before. An offset already in use that puts the
            // timestamp within its own window is the source back on a clock
            // it left, and is taken before the gap: an RTMP audio-only
            // source's last PES before an outage, which the demuxer hands
            // out beside the first after it, is continued past the silence
            // laid meanwhile on an offset of its own, and the return, kept
            // there as a gap, went out as late as the silence had run.
            if own > 0 && (other_newest.is_none() || other_quiet) && own as u64 <= lone_gap {
                let back = lock(&self.offsets)
                    .list
                    .iter()
                    .rev()
                    .copied()
                    .filter(|o| *o != own_offset)
                    .find_map(|off| {
                        let ts = (src + off) & MASK_33;
                        in_own(circ(ts, newest)).then_some((off, ts))
                    });
                break 'choose back.or(Some((own_offset, ts)));
            }
            // The other track may have met this jump first: onto its offset
            // before any step of this track's own past its window. With the
            // video ahead of the audio in the mux, both tracks jumping
            // forward 2 s put the video on a new offset, and the audio's own
            // step, 2 s but near the video, used to keep its gap: A/V apart
            // by the jump for good.
            if let Some(o) = other_settled.filter(|o| *o != own_offset)
                && let Some(ts) = fits(o)
            {
                break 'choose Some((o, ts));
            }
            // A track the output took for gone coming back forwards on the
            // programme's offset where it says the track would be now
            // (`continue_at`) — up to its own window past there, and up to
            // a cross window behind, or three lone gaps behind on a slow
            // picture source (each picture handed out an interval late by
            // the demuxer, and muxed an interval or two late by an encoder
            // that writes a slide when the next is due) — is
            // back on the clock it left after a pause the other track ran
            // through: a gap. Measured from the track's own last timestamps
            // the other's run looks short when more than one was handed out
            // late (every remuxer upstream holds a picture back), and the
            // return was placed in doubt, one step past them, as far behind
            // the audio as it had been away. Further behind, a feed whose
            // clock restarted behind the audio's is continued beside it: kept
            // as a gap, its audio could only open an offset of its own, A/V
            // apart for good. Further past, in doubt (a stray timestamp, a
            // hole in the other track meanwhile), it is continued there too.
            let behind = if slow { 3 * lone_gap as i64 } else { CROSS_WINDOW_90K };
            if own > OWN_WINDOW_90K
                && on_programme
                && continue_at.is_some_and(|c| (-behind..=OWN_WINDOW_90K).contains(&circ(ts, c)))
            {
                break 'choose Some((own_offset, ts));
            }
            // Forwards past its own window on the programme's offset: a pause
            // of this track that the other ran through, or a jump the other
            // met too, is a gap. Anything else is in doubt (see `Doubt`).
            if own > OWN_WINDOW_90K && on_programme && near_other(ts) {
                let ran = i64::try_from(other_ran).unwrap_or(i64::MAX).saturating_add(OWN_WINDOW_90K);
                if other_leapt || own <= ran {
                    break 'choose Some((own_offset, ts));
                }
                let relation = other_newest.map_or(0, |o| circ(newest, o));
                new_doubt = Some(Doubt { offset: own_offset, landed: ts, relation });
                if track == Track::Audio {
                    break 'choose Some((own_offset, ts));
                }
                placing_in_doubt = true;
            }
            fits(own_offset).map(|ts| (own_offset, ts))
        };
        let (offset, ts, jump) = match chosen {
            Some((off, ts)) => (off, ts, None),
            None => {
                let mut offsets = lock(&self.offsets);
                // Not for a picture placed in doubt: its step is forward on
                // the programme's clock, and an old offset that happens to
                // take it would put it back on a clock the source has left.
                let found = offsets
                    .list
                    .iter()
                    .rev()
                    .copied()
                    .filter(|o| *o != own_offset && !placing_in_doubt)
                    .find_map(|off| fits_listed(off).map(|ts| (off, ts)));
                match found {
                    Some((off, ts)) => (off, ts, None),
                    None => {
                        let default_step = match track {
                            Track::Video => 3_003,
                            Track::Audio => 1_920,
                        };
                        // A picture placed in doubt too: the next is judged
                        // by where it would have landed on the programme's
                        // offset, and goes on there with the gap or back.
                        // After pictures handed out without a timestamp, one
                        // of their frames past the last of them.
                        let step = if unstamped > 0 {
                            me.frame.unwrap_or(super::segmenter::NOMINAL_FRAME_STEP_90K)
                        } else {
                            me.step(default_step)
                        };
                        let ts = match continue_at.filter(|&c| circ(c, newest) > 0) {
                            Some(c) => c,
                            // After pictures without a timestamp, their
                            // decode times a frame apart past the last
                            // stamp's, and this picture's composition offset
                            // past its own (see `last_decode_out`).
                            None => match prev_decode_out.filter(|_| unstamped > 0) {
                                Some(d) => {
                                    let comp = u64::try_from(circ(src, decode)).unwrap_or(0);
                                    let past = unstamped.saturating_add(1).saturating_mul(step);
                                    d.wrapping_add(past).wrapping_add(comp) & MASK_33
                                }
                                None => (newest + step) & MASK_33,
                            },
                        };
                        let off = ts.wrapping_sub(src) & MASK_33;
                        offsets.list.retain(|o| *o != off);
                        offsets.list.push(off);
                        if offsets.list.len() > MAX_OFFSETS {
                            offsets.list.remove(0);
                        }
                        (off, ts, Some(circ((src + own_offset) & MASK_33, ts)))
                    }
                }
            }
        };
        // A track that stepped back through the cross window (a return from
        // an excursion, or from a step taken in doubt) goes on from where it
        // landed: the samples after it are measured from there, not from the
        // excursion's newest — a return more than a frame past its own
        // window used to open an offset of its own one sample later. The
        // overlap is the output's to drop (`buffer_audio_frames`). Any other
        // step back keeps the newest, so an offset opened later still
        // continues past everything out.
        let own = circ(ts, newest);
        if own > 0 || (offset != own_offset && own < -OWN_WINDOW_90K) || returned {
            me.newest = Some(ts);
        }
        me.back_from = if returned {
            Some(newest)
        } else {
            me.back_from.filter(|from| offset == own_offset && circ(ts, *from) < 0)
        };
        me.reached(ts);
        me.offset = offset;
        me.relation = other_newest
            .map(|o| circ(ts, o))
            .filter(|_| in_own(own) && (other_offset == Some(offset) || offset == own_offset))
            .filter(|_| !other_quiet && !other_stopped_now);
        me.other_at_prev = std::mem::replace(&mut me.other_at_last, other.advance);
        me.other_offset_at_last = other_newest.map(|_| other.offset);
        me.last_decode_out = Some(decode.wrapping_add(offset) & MASK_33);
        me.leaps += u64::from(leapt);
        me.other_leaps_prev = std::mem::replace(&mut me.other_leaps, other.leaps);
        // A doubt lasts while its track stays where it was taken: the
        // video's for its next picture, the audio's while it is on the
        // step's offset.
        me.doubt = new_doubt.filter(|d| track == Track::Video || d.offset == offset);
        // The programme moves when both tracks are on one offset, or the
        // track moves with no other beside it — the output has only this
        // one, or the other has gone quiet — and the flow's with it. A track
        // on an excursion of its own moves neither, so an output started
        // meanwhile does not take the excursion for its programme; but an
        // output whose audio has stopped follows its video onto a new feed,
        // or an output started then would publish the video on the old one.
        // The video on the audio's offset again: the switch is joined.
        if track == Track::Video && switch == Some(true) && other_offset == Some(offset) {
            self.switch = None;
        }
        let alone = other_offset.is_none() || other_quiet;
        if (alone || other_offset == Some(offset)) && self.programme != Some(offset) {
            if self.programme.is_some() {
                // Stamped with where the output is — the furthest of its
                // tracks — not with this timestamp: the tracks run apart by
                // the source's video lead, so an audio sample moving the
                // programme back onto the main feed sat 1.1 s behind the
                // picture that had moved it onto a video-only backup, was
                // taken for an older move, and the flow's offset stayed on
                // the backup's clock for good: every output started after
                // that published the main feed 15 h off its sibling.
                let furthest = [me.newest, other.newest]
                    .into_iter()
                    .flatten()
                    .reduce(|a, b| if circ(b, a) > 0 { b } else { a })
                    .unwrap_or(ts);
                lock(&self.offsets).moved(offset, furthest);
            }
            self.programme = Some(offset);
        }
        Mapped { ts, jump }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A clean source is published exactly as it came: offset 0 throughout,
    /// B-frame reordering and a 33-bit wrap included.
    #[test]
    fn a_continuous_source_is_untouched() {
        let mut tl = CmafTimeline::default();
        let mut v = MASK_33 - 30 * 3_003;
        let mut a = v - 1_000;
        for k in 0..200u64 {
            // Decode order I P B B: PTS steps +3, -2, +1 frames.
            let reorder = [0i64, 3, 1, 2][(k % 4) as usize] * 3_003;
            let pts = ((v as i64 + reorder) as u64) & MASK_33;
            assert_eq!(tl.map(Track::Video, pts), Mapped { ts: pts, jump: None });
            assert_eq!(tl.map(Track::Audio, a & MASK_33), Mapped { ts: a & MASK_33, jump: None });
            v += 3_003;
            a += 1_920;
        }
    }

    /// A media_player loop as the flow carried it into the CMAF output (the
    /// p4r-cmaf-vh1-base capture): six audio PES a second of audio stamped
    /// 60 s back, the loop's first picture stamped 16 543 s back, then both
    /// tracks carrying on where they were — the audio returning 1.1 s behind
    /// the audio just published. The output never steps back past a frame,
    /// never jumps forward past one, and comes back to the source's own
    /// clock (offset 0) on both tracks once the source does.
    #[test]
    fn a_loop_excursion_is_bridged_and_left() {
        let mut tl = CmafTimeline::default();
        let mut v = 3_168_500_000u64;
        let mut a = v - 4_000;
        let mut v_out = Vec::new();
        let mut a_out = Vec::new();
        for _ in 0..50 {
            v_out.push(tl.map(Track::Video, v).ts);
            a_out.push(tl.map(Track::Audio, a).ts);
            v += 3_003;
            a += 1_920;
        }
        // The excursion: a second of audio 60 s back...
        let excursion = a - 60 * 90_000;
        for k in 0..48u64 {
            let m = tl.map(Track::Audio, excursion + k * 1_920);
            a_out.push(m.ts);
        }
        // ...one picture 16 543 s back...
        let bad = v - 16_543 * 90_000;
        let m = tl.map(Track::Video, bad);
        assert!(m.jump.is_some());
        v_out.push(m.ts);
        v += 3_003;
        // ...then both carry on, the audio 1.1 s behind what went out.
        for _ in 0..60 {
            let m = tl.map(Track::Video, v);
            assert_eq!(m.ts, v, "video back on the source's clock");
            v_out.push(m.ts);
            v += 3_003;
        }
        let mut back = a + 5_000;
        for _ in 0..120 {
            let m = tl.map(Track::Audio, back);
            assert_eq!(m.ts, back, "audio back on the source's clock");
            a_out.push(m.ts);
            back += 1_920;
        }
        for w in v_out.windows(2) {
            let d = circ(w[1], w[0]);
            assert!((1..=3_003 * 3).contains(&d), "video step {d}");
        }
        // The audio is monotonic up to where its return overlaps the
        // excursion (the output drops those frames: `buffer_audio_frames`),
        // and never jumps.
        for w in a_out.windows(2) {
            let d = circ(w[1], w[0]);
            assert!(d.abs() <= 2 * 90_000, "audio step {d}");
        }
    }

    /// A source that moves to another clock moves both tracks: the second to
    /// see it takes the first one's offset, so audio and video keep exactly
    /// the relation the source gives them.
    #[test]
    fn a_clock_change_keeps_audio_and_video_together() {
        let mut tl = CmafTimeline::default();
        let (mut v, mut a) = (900_000u64, 895_000u64);
        for _ in 0..30 {
            tl.map(Track::Video, v);
            tl.map(Track::Audio, a);
            v += 3_600;
            a += 1_920;
        }
        let jump = 50_000 * 90_000u64;
        let v2 = tl.map(Track::Video, v + jump);
        assert!(v2.jump.is_some());
        assert_eq!(v2.ts, v - 3_600 + 3_600, "one frame on");
        let a2 = tl.map(Track::Audio, a + jump);
        assert_eq!(a2.jump, None, "the audio takes the video's offset");
        assert_eq!(circ(v2.ts, a2.ts), circ(v, a), "the A/V relation is the source's");
    }

    /// Two CMAF outputs of one flow publish one timeline, one of them
    /// started after the source jumped (an output restarted by a config
    /// edit to its bitrate): it lands on the offset its sibling absorbed,
    /// where it used to publish the source's raw timestamps, hours off, and
    /// the two re-anchored the flow's shared epoch on every segment.
    #[test]
    fn an_output_started_after_a_jump_publishes_its_siblings_timeline() {
        let flow = "timeline-test-restart";
        let mut a = CmafTimeline::for_flow(flow);
        let mut b = CmafTimeline::for_flow(flow);
        let (mut v, mut aud) = (900_000u64, 896_000u64);
        for _ in 0..30 {
            for t in [&mut a, &mut b] {
                t.map(Track::Video, v);
                t.map(Track::Audio, aud);
            }
            v += 3_600;
            aud += 1_920;
        }
        // An input switch to a feed on an unrelated clock.
        let jump = 20_000 * 90_000u64;
        let (mut v2, mut a2) = (v + jump, aud + jump);
        for _ in 0..30 {
            for t in [&mut a, &mut b] {
                t.map(Track::Video, v2);
                t.map(Track::Audio, a2);
            }
            v2 += 3_600;
            a2 += 1_920;
        }
        // `b` restarts.
        drop(b);
        let mut b = CmafTimeline::for_flow(flow);
        for _ in 0..30 {
            let (va, vb) = (a.map(Track::Video, v2), b.map(Track::Video, v2));
            let (aa, ab) = (a.map(Track::Audio, a2), b.map(Track::Audio, a2));
            assert_eq!(va, vb, "one video timeline");
            assert_eq!(aa, ab, "one audio timeline");
            assert!(circ(va.ts, v2) != 0, "on the absorbed offset, not the source's clock");
            v2 += 3_600;
            a2 += 1_920;
        }
        // A flow whose outputs have all stopped starts over.
        drop((a, b));
        let mut c = CmafTimeline::for_flow(flow);
        assert_eq!(c.map(Track::Video, v2).ts, v2);
        // Another flow is its own.
        let mut d = CmafTimeline::for_flow("timeline-test-other");
        assert_eq!(d.map(Track::Video, 123_456).ts, 123_456);
    }

    /// A jump one output meets first is taken up by the other as the same
    /// offset, even behind it by frames; and an output started while a
    /// sibling behind the others is still meeting an old excursion takes
    /// the offset the flow is on now, not the one that sibling just moved
    /// onto.
    #[test]
    fn two_outputs_take_one_offset_for_one_jump() {
        let flow = "timeline-test-lag";
        let mut a = CmafTimeline::for_flow(flow);
        let mut b = CmafTimeline::for_flow(flow);
        // Five frames stamped on another clock, then back.
        let src: Vec<u64> = (0..80u64)
            .map(|k| if (30..35).contains(&k) { 5_000_000_000 + k * 3_600 } else { 900_000 + k * 3_600 })
            .collect();
        let (mut out_a, mut out_b, mut out_c) = (Vec::new(), Vec::new(), Vec::new());
        let mut c: Option<CmafTimeline> = None;
        for i in 0..src.len() + 10 {
            if i < src.len() {
                out_a.push(a.map(Track::Video, src[i]).ts);
            }
            // `b` runs ten frames behind.
            if i >= 10 {
                out_b.push(b.map(Track::Video, src[i - 10]).ts);
            }
            // `c` starts live at frame 42, while `b` is inside the excursion.
            if (42..src.len()).contains(&i) {
                let c = c.get_or_insert_with(|| CmafTimeline::for_flow(flow));
                out_c.push(c.map(Track::Video, src[i]).ts);
            }
        }
        assert_eq!(out_a, out_b);
        assert!(out_a.windows(2).all(|w| circ(w[1], w[0]) == 3_600), "continuous across the excursion");
        assert_eq!(out_c[..], out_a[42..], "the output started late lands on the flow's offset");
    }

    /// Both tracks jumping 1.5 s back together (a switch to a feed that far
    /// behind) is a jump, not a step back onto the other track's clock:
    /// neither track publishes backwards, and the A/V relation is kept. It
    /// used to pass the cross window ("within 3 s of the other track") and
    /// publish 1.5 s back on both tracks.
    #[test]
    fn a_synchronised_backward_jump_does_not_go_backwards() {
        for back in [135_000u64, 180_000, 250_000] {
            let mut tl = CmafTimeline::default();
            let (mut v, mut a) = (900_000u64, 896_000u64);
            let mut vo = Vec::new();
            let mut ao = Vec::new();
            for k in 0..150u64 {
                if k == 75 {
                    v -= back;
                    a -= back;
                }
                vo.push(tl.map(Track::Video, v).ts);
                ao.push(tl.map(Track::Audio, a).ts);
                v += 3_600;
                a += 3_600;
            }
            assert!(vo.windows(2).all(|w| circ(w[1], w[0]) > 0), "{back}: video forward");
            assert!(ao.windows(2).all(|w| circ(w[1], w[0]) > 0), "{back}: audio forward");
            assert!(
                vo.iter().zip(&ao).all(|(v, a)| circ(*v, *a) == 4_000),
                "{back}: the source's A/V relation throughout"
            );
        }
    }

    /// A 2 s clip looping from its own start, over and over.
    #[test]
    fn a_short_clip_looping_from_its_start_runs_on() {
        let mut tl = CmafTimeline::default();
        let mut vo = Vec::new();
        let mut ao = Vec::new();
        for lap in 0..6u64 {
            for k in 0..50u64 {
                vo.push(tl.map(Track::Video, 900_000 + k * 3_600).ts);
                ao.push(tl.map(Track::Audio, 900_000 + k * 3_600 + 1_000).ts);
            }
            let _ = lap;
        }
        assert!(vo.windows(2).all(|w| circ(w[1], w[0]) == 3_600), "video one frame a step");
        assert!(ao.windows(2).all(|w| circ(w[1], w[0]) == 3_600), "audio one step a step");
        assert!(vo.iter().zip(&ao).all(|(v, a)| circ(*a, *v) == 1_000));
    }

    /// The loop excursion above with the audio coming back 1.1 s behind the
    /// audio just published — past its own window, back through the cross
    /// window onto the video's clock (the excursion was its own).
    #[test]
    fn audio_back_from_its_own_excursion_rejoins_the_video_past_its_window() {
        let mut tl = CmafTimeline::default();
        let mut v = 3_168_500_000u64;
        let mut a = v - 4_000;
        for _ in 0..50 {
            tl.map(Track::Video, v);
            tl.map(Track::Audio, a);
            v += 3_003;
            a += 1_920;
        }
        // 1.2 s of audio stamped 60 s back.
        let excursion = a - 60 * 90_000;
        for k in 0..56u64 {
            tl.map(Track::Audio, excursion + k * 1_920);
        }
        for _ in 0..5 {
            assert_eq!(tl.map(Track::Video, v).ts, v);
            v += 3_003;
        }
        let back = a + 5 * 3_003;
        let m = tl.map(Track::Audio, back);
        assert_eq!(m, Mapped { ts: back, jump: None }, "back on the source's clock");
        assert_eq!(tl.map(Track::Audio, back + 1_920).ts, back + 1_920);
    }

    /// A track that paused while the other ran on comes back on the
    /// programme's clock: a gap, kept, in sync.
    #[test]
    fn an_audio_gap_on_the_programmes_clock_stays_a_gap() {
        let mut tl = CmafTimeline::default();
        let (mut v, mut a) = (900_000u64, 900_000u64);
        for _ in 0..30 {
            tl.map(Track::Video, v);
            tl.map(Track::Audio, a);
            v += 3_600;
            a += 1_920;
        }
        for _ in 0..75 {
            tl.map(Track::Video, v);
            v += 3_600;
        }
        let resumed = a + 3 * 90_000;
        assert_eq!(tl.map(Track::Audio, resumed), Mapped { ts: resumed, jump: None });
    }

    /// One source step of a programme: video at 25 fps, audio two 20 ms
    /// frames a picture, 4 000 ticks behind the video.
    fn av(k: u64) -> (u64, [u64; 2]) {
        let v = 900_000 + k * 3_600;
        let a = v - 4_000;
        (v, [a, a + 1_800])
    }

    /// A single picture stamped 2 s behind the rest (a PES on the wrong
    /// clock) opens an offset of its own for that picture, and the video
    /// comes straight back to the programme's clock with the next one. It
    /// used to stay on the picture's offset — 2 s ahead of the audio for
    /// good — because the step back onto the source's clock fitted the
    /// forward cross window of an offset only the video was on.
    #[test]
    fn a_single_picture_two_seconds_back_leaves_the_video_on_the_programmes_clock() {
        let mut tl = CmafTimeline::default();
        let mut vo = Vec::new();
        for k in 0..120u64 {
            let (v, a) = av(k);
            let src = if k == 50 { v - 180_000 } else { v };
            let m = tl.map(Track::Video, src);
            vo.push(m.ts);
            if k != 50 {
                assert_eq!(m.ts, v, "picture {k} on the source's clock");
            }
            for a in a {
                assert_eq!(tl.map(Track::Audio, a).ts, a, "audio at {k} untouched");
            }
        }
        assert!(vo.windows(2).all(|w| circ(w[1], w[0]) > 0), "the video never steps back");
    }

    /// The same for about half a second of audio stamped 2 s back: the audio
    /// comes back to the video's clock when the source does, where it used
    /// to publish 2 s ahead of the video from then on.
    #[test]
    fn half_a_second_of_audio_two_seconds_back_leaves_the_audio_on_the_programmes_clock() {
        let mut tl = CmafTimeline::default();
        let mut ao = Vec::new();
        for k in 0..120u64 {
            let (v, a) = av(k);
            assert_eq!(tl.map(Track::Video, v).ts, v, "video at {k} untouched");
            for a in a {
                let stale = (50..63).contains(&k);
                let m = tl.map(Track::Audio, if stale { a - 180_000 } else { a });
                ao.push(m.ts);
                if k >= 63 {
                    assert_eq!(m.ts, a, "audio at {k} back on the source's clock");
                }
            }
        }
        assert!(ao.windows(2).all(|w| circ(w[1], w[0]).abs() <= OWN_WINDOW_90K), "no audio jump");
    }

    /// The media_player loop's audio excursion (1.2 s of audio stamped 60 s
    /// back, then the audio back 1.1 s behind the audio just published, past
    /// its own window) through two CMAF outputs of one flow in lockstep —
    /// a DVR main and its all-intra proxy. Both come back to the video's
    /// clock and publish one timeline. The output that met the excursion
    /// second found its offset rather than opening it, was not taken as on
    /// an excursion, could not step back onto the video's clock, and opened
    /// an offset of its own: its audio 1.03 s off its sibling's and off its
    /// own video, for good.
    #[test]
    fn two_outputs_bring_the_audio_back_from_one_excursion_together() {
        let flow = "timeline-test-audio-excursion";
        let mut a = CmafTimeline::for_flow(flow);
        let mut b = CmafTimeline::for_flow(flow);
        let mut v = 3_168_500_000u64;
        let mut aud = v - 4_000;
        let mut both = |t: Track, src: u64| {
            let (ma, mb) = (a.map(t, src), b.map(t, src));
            assert_eq!(ma.ts, mb.ts, "one timeline for {t:?} at {src}");
            // The output that met a jump second takes it up as the same
            // offset: only the first names it.
            if ma.jump.is_none() {
                assert_eq!(mb.jump, None, "{t:?} at {src}");
            }
            ma
        };
        for _ in 0..50 {
            both(Track::Video, v);
            both(Track::Audio, aud);
            v += 3_003;
            aud += 1_920;
        }
        let excursion = aud - 60 * 90_000;
        for k in 0..56u64 {
            both(Track::Audio, excursion + k * 1_920);
        }
        for _ in 0..5 {
            assert_eq!(both(Track::Video, v).ts, v);
            v += 3_003;
        }
        let back = aud + 5 * 3_003;
        assert_eq!(both(Track::Audio, back), Mapped { ts: back, jump: None }, "back on the source's clock");
        for k in 1..20 {
            assert_eq!(both(Track::Audio, back + k * 1_920).ts, back + k * 1_920);
        }
    }

    /// An output (re)started while a sibling's audio is on a single-track
    /// excursion lands on the programme's timeline — its video where the
    /// sibling's video is, its audio where the sibling's audio is — where
    /// its first picture used to take the excursion's offset (the flow's
    /// `current` followed any one track's move) and publish 60 s off its
    /// sibling: the shared epoch re-anchored on every segment.
    #[test]
    fn an_output_started_during_an_audio_excursion_lands_on_the_programme() {
        let flow = "timeline-test-restart-in-excursion";
        let mut a = CmafTimeline::for_flow(flow);
        let mut v = 3_168_500_000u64;
        let mut aud = v - 4_000;
        for _ in 0..50 {
            a.map(Track::Video, v);
            a.map(Track::Audio, aud);
            v += 3_003;
            aud += 1_920;
        }
        let excursion = aud - 60 * 90_000;
        for k in 0..20u64 {
            a.map(Track::Audio, excursion + k * 1_920);
        }
        // `c` starts here, a third of the way into the excursion.
        let mut c = CmafTimeline::for_flow(flow);
        let (va, vc) = (a.map(Track::Video, v), c.map(Track::Video, v));
        assert_eq!(va, vc, "the restarted output's video is its sibling's");
        assert_eq!(vc.ts, v, "on the programme's clock");
        v += 3_003;
        for k in 20..56u64 {
            let src = excursion + k * 1_920;
            let (ma, mc) = (a.map(Track::Audio, src), c.map(Track::Audio, src));
            assert_eq!(ma.ts, mc.ts, "one audio timeline in the excursion");
        }
        for _ in 0..5 {
            assert_eq!(a.map(Track::Video, v), c.map(Track::Video, v));
            v += 3_003;
        }
        let back = aud + 5 * 3_003;
        for k in 0..20 {
            let src = back + k * 1_920;
            let (ma, mc) = (a.map(Track::Audio, src), c.map(Track::Audio, src));
            assert_eq!(ma, mc, "one audio timeline after it");
            assert_eq!(mc, Mapped { ts: src, jump: None }, "back on the source's clock");
        }
    }

    /// Both tracks meet one excursion (audio, then a few pictures, stamped
    /// 60 s back) and so share its offset — the programme's, for as long
    /// as it lasts. The video comes back first; the audio comes back 1.04 s
    /// behind the audio just published, more than a frame past its own
    /// window, steps back onto the video's clock — the offset it is on is
    /// not the other track's any more — and goes on from there. Measured
    /// from the excursion's newest, the sample after the return opened an
    /// offset of its own.
    #[test]
    fn audio_back_from_an_excursion_both_tracks_took_rejoins_the_video() {
        let mut tl = CmafTimeline::default();
        let mut v = 3_168_500_000u64;
        let mut aud = v - 4_000;
        for _ in 0..50 {
            tl.map(Track::Video, v);
            tl.map(Track::Audio, aud);
            v += 3_003;
            aud += 1_920;
        }
        let excursion = aud - 60 * 90_000;
        for k in 0..56u64 {
            tl.map(Track::Audio, excursion + k * 1_920);
        }
        for k in 0..3u64 {
            let m = tl.map(Track::Video, v - 60 * 90_000 + k * 3_003);
            assert_eq!(m.ts, v + k * 3_003, "on the excursion");
        }
        v += 3 * 3_003;
        for _ in 0..5 {
            assert_eq!(tl.map(Track::Video, v).ts, v, "the video back");
            v += 3_003;
        }
        // 1.04 s behind the audio just published: past its own window.
        let back = aud + 4 * 3_003;
        assert_eq!(tl.map(Track::Audio, back), Mapped { ts: back, jump: None }, "the audio back");
        assert_eq!(tl.map(Track::Audio, back + 1_920).ts, back + 1_920);
    }

    /// An audio gap that ends while the video is on a one-picture excursion
    /// of its own is still a gap on the programme's clock, kept in sync:
    /// the audio's offset is the programme's even though the video, for
    /// that picture, is on another.
    #[test]
    fn an_audio_gap_ending_inside_a_video_excursion_stays_a_gap() {
        let mut tl = CmafTimeline::default();
        let (mut v, mut a) = (900_000u64, 896_000u64);
        for _ in 0..30 {
            tl.map(Track::Video, v);
            tl.map(Track::Audio, a);
            tl.map(Track::Audio, a + 1_800);
            v += 3_600;
            a += 3_600;
        }
        for _ in 0..50 {
            tl.map(Track::Video, v);
            v += 3_600;
            a += 3_600;
        }
        assert!(tl.map(Track::Video, (v + LAP_90K - 16_543 * 90_000) & MASK_33).jump.is_some());
        assert_eq!(tl.map(Track::Audio, a), Mapped { ts: a, jump: None }, "the gap kept");
        v += 3_600;
        assert_eq!(tl.map(Track::Video, v).ts, v, "the video back");
        assert_eq!(tl.map(Track::Audio, a + 1_800).ts, a + 1_800);
    }

    /// A feed on the wire: `frames` pictures at 25 fps and the audio beside
    /// them in 1 920-tick frames, stamped `base` plus the arrival time, the
    /// video `lead` ticks ahead of the audio in the mux.
    #[derive(Clone, Copy)]
    struct Feed {
        frames: u64,
        base: i64,
        lead: i64,
    }

    /// Every timestamp of `feeds`, one feed after another, as it arrives —
    /// the audio first at a tie when `audio_first` — with its feed.
    fn wire(feeds: &[Feed], audio_first: bool) -> Vec<(Track, u64, usize)> {
        let mut ev = Vec::new();
        let mut t0 = 0i64;
        for (i, f) in feeds.iter().enumerate() {
            let len = f.frames as i64 * 3_600;
            for t in (0..len).step_by(3_600) {
                ev.push((t0 + t, Track::Video, (f.base + t0 + t + f.lead) as u64 & MASK_33, i));
            }
            for t in (0..len).step_by(1_920) {
                ev.push((t0 + t, Track::Audio, (f.base + t0 + t) as u64 & MASK_33, i));
            }
            t0 += len;
        }
        ev.sort_by_key(|&(t, track, _, _)| (t, (track == Track::Video) == audio_first));
        ev.into_iter().map(|(_, track, src, feed)| (track, src, feed)).collect()
    }

    /// `wire` in the demuxer's order: a picture is handed over when the next
    /// picture's PES arrives (the last a frame on), the audio as it comes.
    fn demuxed(feeds: &[Feed], audio_first: bool) -> Vec<(Track, u64, usize)> {
        let mut ev = Vec::new();
        let mut t0 = 0i64;
        for (i, f) in feeds.iter().enumerate() {
            let len = f.frames as i64 * 3_600;
            for t in (0..len).step_by(3_600) {
                ev.push((t0 + t + 3_600, Track::Video, (f.base + t0 + t + f.lead) as u64 & MASK_33, i));
            }
            for t in (0..len).step_by(1_920) {
                ev.push((t0 + t, Track::Audio, (f.base + t0 + t) as u64 & MASK_33, i));
            }
            t0 += len;
        }
        ev.sort_by_key(|&(t, track, _, _)| (t, (track == Track::Video) == audio_first));
        ev.into_iter().map(|(_, track, src, feed)| (track, src, feed)).collect()
    }

    /// `wire` through a timeline: (track, source, output, feed).
    fn play(tl: &mut CmafTimeline, feeds: &[Feed], audio_first: bool) -> Vec<(Track, u64, u64, usize)> {
        wire(feeds, audio_first)
            .into_iter()
            .map(|(track, src, feed)| (track, src, tl.map(track, src).ts, feed))
            .collect()
    }

    /// Every picture after the one before it.
    fn video_forward(out: &[(Track, u64, u64, usize)]) -> bool {
        let v: Vec<u64> = out.iter().filter(|o| o.0 == Track::Video).map(|o| o.2).collect();
        v.windows(2).all(|w| circ(w[1], w[0]) > 0)
    }

    /// The last picture's and the last audio's offsets from their source
    /// (equal: the last feed's A/V relation is published as it came).
    fn last_offsets(out: &[(Track, u64, u64, usize)]) -> (i64, i64) {
        let last = |track| out.iter().rev().find(|o| o.0 == track).map(|o| circ(o.2, o.1)).unwrap();
        (last(Track::Video), last(Track::Audio))
    }

    /// An input switch the audio meets first, from a feed whose video runs
    /// 1.1 s ahead of its audio in the mux (the witness encoder) to one on
    /// another clock whose tracks are level. The audio opens an offset
    /// continuing its track; on it the video would land 1.04 s behind the
    /// picture before, and it used to take it — the published video stepping
    /// back 1.04 s, a zero-length sample and an overlapping `tfdt`, with
    /// nothing to drop the overlap as the audio's is. The video continues
    /// its own track instead, and the audio, behind, joins it: the new feed
    /// is published in its own A/V relation. (A lead under 1 s lands the
    /// video within its own window, where a step back cannot be told from
    /// B-frame reordering, and is taken as before.)
    #[test]
    fn a_switch_the_audio_meets_first_never_steps_the_video_back() {
        for lead in [99_000i64, 180_000] {
            let mut tl = CmafTimeline::default();
            let feeds = [
                Feed { frames: 150, base: 900_000, lead },
                Feed { frames: 200, base: 5_000_000_000, lead: 0 },
            ];
            let out = play(&mut tl, &feeds, true);
            assert!(video_forward(&out), "{lead}: the video never steps back");
            let (v, a) = last_offsets(&out);
            assert_eq!(v, a, "{lead}: the new feed's A/V relation");
        }
    }

    /// An output whose audio stopped (a switch to a video-only backup) and
    /// whose video then met a jump on its own: once the audio has been quiet
    /// a cross window, the programme — and the flow's offset — follow the
    /// video. They used to stay on the old offset for good, so an output
    /// started then (a bitrate edit, a DVR proxy provisioned beside a main)
    /// published the same video 5 h off its sibling.
    #[test]
    fn an_output_started_after_its_siblings_audio_stopped_lands_on_its_video() {
        let flow = "timeline-test-quiet-audio";
        let mut a = CmafTimeline::for_flow(flow);
        let (mut v, mut aud) = (900_000u64, 896_000u64);
        for _ in 0..100 {
            a.map(Track::Video, v);
            a.map(Track::Audio, aud);
            a.map(Track::Audio, aud + 1_800);
            v += 3_600;
            aud += 3_600;
        }
        let mut v2 = v + 5 * 3_600 * 90_000;
        for _ in 0..200 {
            a.map(Track::Video, v2);
            v2 += 3_600;
        }
        let mut c = CmafTimeline::for_flow(flow);
        assert_eq!(a.map(Track::Video, v2).ts, c.map(Track::Video, v2).ts, "one video timeline");
    }

    /// A single picture stamped 2 s ahead (a PES on the wrong clock; the
    /// ingress rewriter maps PES timestamps as they come) is placed one step
    /// on, and the video goes on on the programme's clock with the next
    /// picture. It used to be taken as a gap, and the next picture, 1.96 s
    /// behind it and on the audio's offset, opened another: the video
    /// published 2 s off the audio for good.
    #[test]
    fn a_single_picture_two_seconds_ahead_leaves_the_video_on_the_programmes_clock() {
        let mut tl = CmafTimeline::default();
        let mut vo = Vec::new();
        for k in 0..120u64 {
            let (v, a) = av(k);
            let m = tl.map(Track::Video, if k == 50 { v + 180_000 } else { v });
            vo.push(m.ts);
            if k != 50 {
                assert_eq!(m.ts, v, "picture {k} on the source's clock");
            }
            for a in a {
                assert_eq!(tl.map(Track::Audio, a).ts, a, "audio at {k} untouched");
            }
        }
        assert!(vo.windows(2).all(|w| circ(w[1], w[0]) > 0), "the video never steps back");
    }

    /// Half a second of audio stamped 2 s ahead: the audio takes the step
    /// and steps back to the video's clock when the source does (the
    /// overlap is the output's to drop), where it used to stay 2 s ahead of
    /// the video for good.
    #[test]
    fn half_a_second_of_audio_two_seconds_ahead_comes_back_to_the_programmes_clock() {
        let mut tl = CmafTimeline::default();
        for k in 0..120u64 {
            let (v, a) = av(k);
            assert_eq!(tl.map(Track::Video, v).ts, v, "video at {k} untouched");
            for a in a {
                let m = tl.map(Track::Audio, if (50..63).contains(&k) { a + 180_000 } else { a });
                if k >= 63 {
                    assert_eq!(m.ts, a, "audio at {k} back on the source's clock");
                }
            }
        }
    }

    /// Both tracks jumping forward (an outage losing 2–4 s of both, or a
    /// switch to a feed that far ahead) with the video ahead of the audio in
    /// the mux: the video meets it first and, past the cross window, opens
    /// an offset; the audio takes that offset. Its own step, still within
    /// 3 s of the video, used to be taken as a gap: A/V apart by the jump
    /// for good (−2.0 to −4.0 s at a 1.1 s lead).
    #[test]
    fn both_tracks_jumping_forward_keep_their_relation_with_the_video_ahead() {
        for lead in [9_000i64, 45_000, 99_000] {
            for jump in [180_000i64, 225_000, 247_500, 270_000, 315_000, 360_000] {
                let mut tl = CmafTimeline::default();
                let feeds = [
                    Feed { frames: 100, base: 900_000, lead },
                    Feed { frames: 300, base: 900_000 + jump, lead },
                ];
                let out = play(&mut tl, &feeds, false);
                assert!(video_forward(&out), "lead {lead} jump {jump}: the video never steps back");
                let (v, a) = last_offsets(&out);
                assert_eq!(v, a, "lead {lead} jump {jump}: the A/V relation");
            }
        }
    }

    /// An outage of 2 s of both tracks, the video (0.5 s ahead in the mux)
    /// back first: its first picture is placed in doubt, the next shows the
    /// step real, and both tracks go on on the source's clock with the gap —
    /// in sync, the gap kept as it was before this rule.
    #[test]
    fn an_outage_of_both_tracks_is_a_gap_in_both() {
        let mut tl = CmafTimeline::default();
        let feeds = [
            Feed { frames: 150, base: 900_000, lead: 45_000 },
            Feed { frames: 200, base: 900_000 + 180_000, lead: 45_000 },
        ];
        let out = play(&mut tl, &feeds, false);
        assert!(video_forward(&out), "the video never steps back");
        assert_eq!(last_offsets(&out), (0, 0), "the gap kept, on the source's clock");
    }

    /// A switch to a feed on the same clock whose video leads its audio by
    /// 0.6 s where the old feed's trailed by 0.5 s: the video steps 1.1 s,
    /// the audio 0.5 s. The video's step is placed in doubt and shown real
    /// by the next picture; the new feed's relation is published.
    #[test]
    fn a_switch_moving_the_video_further_than_the_audio_takes_the_new_relation() {
        let mut tl = CmafTimeline::default();
        let feeds = [
            Feed { frames: 150, base: 900_000, lead: -45_000 },
            Feed { frames: 200, base: 945_000, lead: 9_000 },
        ];
        let out = play(&mut tl, &feeds, false);
        assert!(video_forward(&out));
        let (v, a) = last_offsets(&out);
        assert_eq!(v, a, "the new feed's A/V relation");
    }

    /// The video pausing 2 s while the audio runs on: the picture after the
    /// pause lands where the source put it, the gap before it, not one step
    /// on (the audio ran through the pause, so the step is not in doubt).
    #[test]
    fn the_picture_after_a_pause_of_the_video_is_on_the_source_clock() {
        let mut tl = CmafTimeline::default();
        for k in 0..200u64 {
            let (v, a) = av(k);
            if !(100..150).contains(&k) {
                assert_eq!(tl.map(Track::Video, v).ts, v, "picture {k}");
            }
            for a in a {
                assert_eq!(tl.map(Track::Audio, a).ts, a, "audio at {k}");
            }
        }
    }

    /// A switch to a feed 3 s behind, and 0.4 s later to one 2 s ahead of
    /// that: the picture in doubt at the second step is placed one step on,
    /// not taken onto the offset the source left, which an old offset in the
    /// list happened to fit 0.96 s behind the picture before.
    #[test]
    fn a_step_in_doubt_takes_no_old_offset() {
        let mut tl = CmafTimeline::default();
        let feeds = [
            Feed { frames: 150, base: 900_000, lead: 0 },
            Feed { frames: 10, base: 630_000, lead: 0 },
            Feed { frames: 200, base: 810_000, lead: 0 },
        ];
        let out = play(&mut tl, &feeds, false);
        assert!(video_forward(&out), "the video never steps back");
        let (v, a) = last_offsets(&out);
        assert_eq!(v, a);
    }

    /// A switch 3 s ahead, and back 1.5 s later to the clock the source
    /// left: both tracks go back onto that clock's offset with a gap.
    #[test]
    fn the_source_back_on_a_clock_it_left_goes_back_on_its_offset() {
        let mut tl = CmafTimeline::default();
        let feeds = [
            Feed { frames: 150, base: 900_000, lead: 0 },
            Feed { frames: 10, base: 1_170_000, lead: 45_000 },
            Feed { frames: 200, base: 1_035_000, lead: 0 },
        ];
        let out = play(&mut tl, &feeds, true);
        assert!(video_forward(&out), "the video never steps back");
        let (v, a) = last_offsets(&out);
        assert_eq!(v, a);
    }

    /// The video leaping 0.94 s just before the audio steps 2 s (a switch
    /// that changes the video lead by 1.1 s): the audio's step is the
    /// source's, not a doubt, so a switch back 0.4 s later does not take the
    /// audio back without the video.
    #[test]
    fn an_audio_step_the_video_leapt_before_is_no_doubt() {
        let mut tl = CmafTimeline::default();
        let feeds = [
            Feed { frames: 150, base: 900_000, lead: 99_000 },
            Feed { frames: 10, base: 1_080_000, lead: 0 },
            Feed { frames: 200, base: 810_000, lead: 99_000 },
        ];
        let out = play(&mut tl, &feeds, false);
        let (v, a) = last_offsets(&out);
        assert_eq!(v, a, "the A/V relation");
    }

    /// Both tracks stepping 1.5 s forward (the audio first, in doubt), then
    /// 1.5 s later 3 s back — to where the audio was. That is no return of
    /// the audio's: the video, 2.96 s off where it stood against the audio
    /// before, meets the switch too and cannot step back with it.
    #[test]
    fn a_switch_back_to_where_the_audio_was_is_no_return_of_the_audios() {
        let mut tl = CmafTimeline::default();
        let feeds = [
            Feed { frames: 150, base: 900_000, lead: 0 },
            Feed { frames: 37, base: 1_035_000, lead: 0 },
            Feed { frames: 200, base: 765_000, lead: 0 },
        ];
        let out = play(&mut tl, &feeds, true);
        let (v, a) = last_offsets(&out);
        assert_eq!(v, a, "the A/V relation");
    }

    /// The audio does not join the offset a picture sits on in doubt: both
    /// tracks stepping 1.5 s forward, the video first and in doubt, then 2 s
    /// back — the audio would have taken the picture's placement and the
    /// video, shown real, gone on without it.
    #[test]
    fn a_picture_in_doubt_is_no_offset_to_join() {
        let mut tl = CmafTimeline::default();
        let feeds = [
            Feed { frames: 150, base: 900_000, lead: 0 },
            Feed { frames: 10, base: 1_035_000, lead: 0 },
            Feed { frames: 200, base: 855_000, lead: 0 },
        ];
        let out = play(&mut tl, &feeds, false);
        assert!(video_forward(&out), "the video never steps back");
    }

    /// Two outputs of a flow, in lockstep and one twelve timestamps behind,
    /// through three pictures stamped 1.1 s ahead: the step in doubt is
    /// placed where each output's own history puts it, the same place, so
    /// the renditions publish one timeline.
    #[test]
    fn two_outputs_place_a_step_in_doubt_alike() {
        let mut ev = wire(&[Feed { frames: 400, base: 900_000, lead: 0 }], false);
        let mut n = 0;
        for e in ev.iter_mut().filter(|e| e.0 == Track::Video) {
            n += 1;
            if (151..154).contains(&n) {
                e.1 += 100_000;
            }
        }
        for lag in [0usize, 12] {
            let flow = format!("timeline-test-doubt-{lag}");
            let (mut a, mut b) = (CmafTimeline::for_flow(&flow), CmafTimeline::for_flow(&flow));
            let (mut oa, mut ob) = (Vec::new(), Vec::new());
            for i in 0..ev.len() + lag {
                if let Some(&(track, src, _)) = ev.get(i) {
                    oa.push(a.map(track, src).ts);
                }
                if let Some(&(track, src, _)) = i.checked_sub(lag).and_then(|j| ev.get(j)) {
                    ob.push(b.map(track, src).ts);
                }
            }
            assert_eq!(oa, ob, "lag {lag}: one timeline");
        }
    }

    /// Twelve `media_player` loops, each with 1.2 s of audio stamped a
    /// different way back: every excursion opens an offset, and after eight
    /// the source's own offset had left the list, so the audio's return
    /// found nothing and opened an offset of its own, off the video for
    /// good. The return looks at the video's offset first.
    #[test]
    fn the_audio_comes_back_after_ever_more_excursions() {
        let mut tl = CmafTimeline::default();
        let mut v = 3_168_500_000u64;
        for lap in 0..12u64 {
            for _ in 0..50 {
                assert_eq!(tl.map(Track::Video, v).ts, v, "lap {lap}");
                assert_eq!(tl.map(Track::Audio, v - 4_000).ts, v - 4_000, "lap {lap}");
                v += 3_003;
            }
            let excursion = v - 4_000 - (60 + 7 * lap) * 90_000;
            for k in 0..37u64 {
                tl.map(Track::Audio, excursion + k * 3_003);
            }
            for _ in 0..5 {
                assert_eq!(tl.map(Track::Video, v).ts, v, "lap {lap}");
                v += 3_003;
            }
        }
    }

    /// A B-frame source (decode order I P B B) with one picture stamped 2 s
    /// back and, later, one 2 s ahead: the video is back on the source's
    /// clock after each, the pictures around them in their own order. (A
    /// rule that a picture moving to another offset lands past the newest
    /// took a B-frame landing exactly on the stray picture's placement for a
    /// step back and opened an offset, 2 frames off for good.)
    #[test]
    fn a_b_frame_source_passes_a_stray_picture_either_way() {
        let mut tl = CmafTimeline::default();
        let mut a = 900_000u64;
        for k in 0..400u64 {
            let reorder = [0u64, 3, 1, 2][(k % 4) as usize] * 3_600;
            let v = 900_000 + k * 3_600 + reorder;
            let stray = match k {
                149 => v - 180_000,
                251 => v + 180_000,
                _ => v,
            };
            let m = tl.map(Track::Video, stray);
            if !(149..=153).contains(&k) && !(251..=255).contains(&k) {
                assert_eq!(m.ts, v, "picture {k}");
            }
            while a < 900_000 + (k + 1) * 3_600 {
                assert_eq!(tl.map(Track::Audio, a).ts, a);
                a += 1_920;
            }
        }
    }

    /// Both tracks stepping forward at a switch to a feed 1.5 s ahead whose
    /// video leads by 1.1 s, the audio first, in the demuxer's order: the
    /// audio leaps before the picture ahead of the switch is handed over, and
    /// the video's step of 2.6 s — past its own window, not the audio's 1.5 s
    /// — is the source's jump, taken as a gap, not a step in doubt. Looked
    /// for since the video's last timestamp only, the audio's leap was missed
    /// and the picture placed one step on first.
    #[test]
    fn a_switch_both_tracks_meet_is_no_doubt_in_the_demuxers_order() {
        let mut tl = CmafTimeline::default();
        let feeds = [
            Feed { frames: 150, base: 900_000, lead: 0 },
            Feed { frames: 200, base: 1_035_000, lead: 99_000 },
        ];
        let out: Vec<_> = demuxed(&feeds, true)
            .into_iter()
            .map(|(track, src, feed)| {
                let m = tl.map(track, src);
                assert_eq!(m.jump, None, "{track:?} at {src}: no offset opened");
                (track, src, m.ts, feed)
            })
            .collect();
        assert!(video_forward(&out));
        assert_eq!(last_offsets(&out), (0, 0), "both on the source's clock");
    }

    /// A gap in the video that the audio runs through — the rig's clip
    /// looping with its 1.2 s of audio before the first picture — handed
    /// over in the demuxer's order: a picture when the next one's PES
    /// begins, so all the audio through the gap is mapped before the
    /// picture ahead of it. The picture after the gap lands where the source
    /// put it, the gap before it. Measured from the video's last timestamp
    /// alone, which the audio had already passed, the audio had not run
    /// through the step: the picture was placed in doubt, one step on and
    /// 1.3 s early, at every loop.
    #[test]
    fn a_video_gap_the_audio_ran_through_is_a_gap_in_the_demuxers_order() {
        let arrivals: Vec<u64> = (0..200u64).map(|k| k * 3_600 + if k >= 100 { 117_000 } else { 0 }).collect();
        let mut ev: Vec<(u64, Track, u64)> = arrivals
            .iter()
            .enumerate()
            .map(|(i, &t)| (arrivals.get(i + 1).copied().unwrap_or(t + 3_600), Track::Video, 900_000 + t))
            .collect();
        let end = *arrivals.last().unwrap();
        ev.extend((0..=end).step_by(1_920).map(|t| (t, Track::Audio, 880_000 + t)));
        ev.sort_by_key(|&(t, track, _)| (t, track == Track::Video));
        let mut tl = CmafTimeline::default();
        for (_, track, src) in ev {
            assert_eq!(tl.map(track, src), Mapped { ts: src, jump: None }, "{track:?} at {src}");
        }
    }

    /// A switch 1.25 s forward to a feed whose video trails its audio by
    /// 0.5 s (the audio's step past its window taken in doubt, the video's
    /// inside its own), then back: the audio's doubt was still armed, the
    /// switch back found the old relation within reach, and the audio stepped
    /// back 1.25 s alone — 1.25 s of it dropped as overlap — while the video,
    /// which cannot, opened an offset: the two 1.25 s apart for good. The
    /// return is undone when the video cannot follow; the audio goes on on
    /// the video's offset, in the new feed's relation.
    #[test]
    fn a_return_the_video_cannot_follow_takes_the_audio_to_the_video() {
        let feeds = [
            Feed { frames: 150, base: 900_000, lead: 0 },
            Feed { frames: 150, base: 1_012_500, lead: -45_000 },
            Feed { frames: 200, base: 900_000, lead: -45_000 },
        ];
        for audio_first in [false, true] {
            let mut tl = CmafTimeline::default();
            let out: Vec<_> = demuxed(&feeds, audio_first)
                .into_iter()
                .map(|(track, src, feed)| (track, src, tl.map(track, src).ts, feed))
                .collect();
            assert!(video_forward(&out), "audio first {audio_first}: the video never steps back");
            let (v, a) = last_offsets(&out);
            assert_eq!(v, a, "audio first {audio_first}: the last feed's A/V relation");
        }
    }

    /// The same when the switch back also changes the video lead, by 1.6 s:
    /// the video's offset puts the audio 1 s past where it stood before it
    /// stepped back — a gap in the audio, in the new feed's relation. Asked
    /// to land within its own window of there, the audio stayed behind, the
    /// tracks 2.5 s apart for good.
    #[test]
    fn a_return_the_video_cannot_follow_takes_the_audio_to_the_video_across_a_lead_change() {
        let feeds = [
            Feed { frames: 150, base: 900_000, lead: 99_000 },
            Feed { frames: 10, base: 990_000, lead: 45_000 },
            Feed { frames: 200, base: 855_000, lead: -45_000 },
        ];
        let mut tl = CmafTimeline::default();
        let out = play(&mut tl, &feeds, true);
        assert!(video_forward(&out), "the video never steps back");
        let (v, a) = last_offsets(&out);
        assert_eq!(v, a, "the last feed's A/V relation");
    }

    /// A switch back the video meets first, stepping back past its window
    /// onto an offset of its own: the audio's doubt is no return any more —
    /// the video has moved on — and the audio takes the video's offset with
    /// its first timestamp on the new feed. Returning first, it stepped back
    /// onto the source's clock and published 0.4 s of audio there, all of it
    /// dropped as overlap, before the video's offset let it follow.
    #[test]
    fn a_switch_back_the_video_met_first_is_no_return_of_the_audios() {
        let feeds = [
            Feed { frames: 150, base: 900_000, lead: 99_000 },
            Feed { frames: 37, base: 1_080_000, lead: -45_000 },
            Feed { frames: 200, base: 810_000, lead: 99_000 },
        ];
        let mut tl = CmafTimeline::default();
        let out = play(&mut tl, &feeds, false);
        let first = |track| out.iter().find(|o| o.0 == track && o.3 == 2).map(|o| circ(o.2, o.1)).unwrap();
        assert_eq!(first(Track::Audio), first(Track::Video), "the audio's first sample on the video's offset");
        let (v, a) = last_offsets(&out);
        assert_eq!(v, a, "the last feed's A/V relation");
    }

    /// The main feed, its video 1.1 s ahead of its audio (the witness
    /// encoder), switches to a video-only backup on another clock for 3.2 s
    /// and back. Three seconds in, the backup's video moves the flow's
    /// programme alone (the audio has gone quiet); when the main feed comes
    /// back, the audio sample that brings the programme back onto the
    /// source's clock sits 1.1 s behind the picture that stamped the move
    /// onto the backup's. Compared sample for sample, it was taken for an
    /// older move and the flow's offset stayed on the backup's clock: an
    /// output started afterwards (a bitrate edit, a DVR proxy) published the
    /// main feed 5e9 ticks off its sibling. A move is stamped with the
    /// output's furthest track.
    #[test]
    fn an_output_started_after_the_main_feed_came_back_lands_on_its_siblings_timeline() {
        let feeds = [
            Feed { frames: 150, base: 900_000, lead: 99_000 },
            Feed { frames: 80, base: 5_000_000_000, lead: 0 },
            Feed { frames: 200, base: 900_000, lead: 99_000 },
        ];
        for (k, (demux, audio_first)) in [(false, true), (true, false)].into_iter().enumerate() {
            let flow = format!("timeline-test-backup-return-{k}");
            let mut a = CmafTimeline::for_flow(&flow);
            let events = if demux { demuxed(&feeds, audio_first) } else { wire(&feeds, audio_first) };
            // The backup carries no audio.
            for (track, src, _) in events.into_iter().filter(|e| !(e.0 == Track::Audio && e.2 == 1)) {
                a.map(track, src);
            }
            let mut c = CmafTimeline::for_flow(&flow);
            let end = 900_000 + 430 * 3_600;
            let (v, au) = (end + 99_000, end);
            assert_eq!(a.map(Track::Video, v).ts, c.map(Track::Video, v).ts, "{k}: one video timeline");
            assert_eq!(a.map(Track::Audio, au).ts, c.map(Track::Audio, au).ts, "{k}: one audio timeline");
        }
    }

    /// A track with nothing beside it — the output's only track, or one whose
    /// other track has gone quiet — keeps a forward step of up to the lone
    /// gap it is given as a gap (an RTMP connection's slide feed or VFR
    /// camera) and continues a step past it one step on. A CMAF output is
    /// given none and closes every step past its own window, as before.
    #[test]
    fn a_lone_track_keeps_a_gap_only_when_asked() {
        for (track, step) in [(Track::Video, 3_600u64), (Track::Audio, 1_920)] {
            // 50 timestamps a step apart from 900 000; the last of them.
            let run = |tl: &mut CmafTimeline| -> u64 {
                let mut t = 900_000;
                for _ in 0..50 {
                    assert_eq!(tl.map(track, t), Mapped { ts: t, jump: None }, "{track:?}");
                    t += step;
                }
                t - step
            };
            let mut cmaf = CmafTimeline::default();
            let last = run(&mut cmaf);
            let m = cmaf.map(track, last + 3 * 90_000);
            assert_eq!(m.ts, last + step, "{track:?}: CMAF continues the 3 s step one step on");
            assert!(m.jump.is_some());

            let mut rtmp = CmafTimeline::with_lone_gap(10 * 90_000);
            let last = run(&mut rtmp);
            let paused = last + 3 * 90_000;
            assert_eq!(rtmp.map(track, paused), Mapped { ts: paused, jump: None }, "{track:?}: the pause kept");
            // Past the lone gap: one step on — the smallest step recorded,
            // since the pause (over 500 ms) recorded none.
            let m = rtmp.map(track, paused + 11 * 90_000);
            assert_eq!(m.ts, paused + step, "{track:?}: an 11 s step continued");
            assert!(m.jump.is_some());
        }
        // The audio gone quiet for more than a cross window of video: the
        // video is alone, and keeps a 3 s pause under the lone gap.
        let mut rtmp = CmafTimeline::with_lone_gap(10 * 90_000);
        let mut cmaf = CmafTimeline::default();
        let mut v = 900_000u64;
        for k in 0..150u64 {
            for tl in [&mut rtmp, &mut cmaf] {
                tl.map(Track::Video, v);
                if k < 50 {
                    tl.map(Track::Audio, v - 9_000);
                }
            }
            v += 3_600;
        }
        let last = v - 3_600;
        let paused = last + 3 * 90_000;
        assert_eq!(rtmp.map(Track::Video, paused), Mapped { ts: paused, jump: None }, "the pause kept");
        assert_eq!(cmaf.map(Track::Video, paused).ts, last + 3_600, "CMAF closes it");
    }

    // ── Sources stamping only some of their pictures (edge#212) ─────────

    /// A video-only source stamping only its random-access points — 50 fps,
    /// a stamp every 2 s or every 1.2 s — is published on its own clock:
    /// each stamp is judged against the pictures handed out since the last,
    /// a frame apart, and lands one frame past the last of them. Judged
    /// against the last stamp alone, every stamp was a step past the video's
    /// own window, which a CMAF output closes a frame on: the tfdt advanced
    /// 3 003 ticks a segment, the segments overlapping.
    #[test]
    fn a_source_stamping_only_its_random_access_points_keeps_its_clock() {
        for gop in [100u64, 60] {
            let mut tl = CmafTimeline::default();
            for i in 0..8 * gop {
                if i % gop == 0 {
                    let src = 900_000 + i * 1_800;
                    assert_eq!(tl.map(Track::Video, src), Mapped { ts: src, jump: None }, "{gop}: {i}");
                } else {
                    tl.note_unstamped_picture();
                }
            }
        }
    }

    /// A source's clock stepping on both tracks at picture `at`: video
    /// pictures `f1` ticks apart before it and `f2` from it, those
    /// `stamped` says carrying a timestamp, the others handed out without
    /// one; audio a frame every 1 920 ticks fed in the demuxer's order —
    /// `lead` ahead of its picture (negative: behind) — up to `audio_until`
    /// (ticks from the start). Every timestamp from picture `at`'s time on
    /// is `step` off (negative: back).
    struct Stepping {
        f1: u64,
        f2: u64,
        at: u64,
        step: i64,
        lead: i64,
        pictures: u64,
        audio_until: u64,
    }

    /// What each video stamp and audio frame of `sw` maps to, with where
    /// the source would have had it without the step.
    fn stepping(sw: &Stepping, stamped: impl Fn(u64) -> bool) -> Vec<(Track, u64, u64)> {
        stepping_with(sw, &IPP, 1, stamped)
    }

    /// The order a source sends its pictures in before its step: after an
    /// IDR presenting `delay` frames past its decode time, mini-GOPs whose
    /// pictures present, in decode order, `pattern` frames past the
    /// mini-GOP's start (and `delay` more). From the step on the source
    /// sends no reordered pictures, each presenting `delay` frames past its
    /// decode time.
    struct Order {
        pattern: &'static [u64],
        delay: u64,
    }

    const IPP: Order = Order { pattern: &[0], delay: 0 };
    /// One B-frame: decode-order PTS f, 3f, 2f, 5f, 4f, …
    const IBP: Order = Order { pattern: &[1, 0], delay: 1 };
    /// x264's default three B-frames with b-pyramid normal (P4 B2 b1 b3).
    const PYRAMID: Order = Order { pattern: &[3, 1, 0, 2], delay: 1 };

    /// [`stepping`] with the pictures before the step sent in `order`, each
    /// video timestamp mapped with its decode time
    /// ([`CmafTimeline::map_picture`]), and the audio's frames handed out
    /// `pes` at a time, as a PES carrying that many is demuxed.
    fn stepping_with(sw: &Stepping, order: &Order, pes: u64, stamped: impl Fn(u64) -> bool) -> Vec<(Track, u64, u64)> {
        const BASE: u64 = 900_000;
        let switch_at = sw.at * sw.f1;
        let time = |i: u64| if i < sw.at { i * sw.f1 } else { switch_at + (i - sw.at) * sw.f2 };
        let m = order.pattern.len() as u64;
        let presented = |i: u64| match i {
            0 => order.delay * sw.f1,
            i if i < sw.at => ((i - 1) / m * m + 1 + order.pattern[((i - 1) % m) as usize] + order.delay) * sw.f1,
            i => time(i) + order.delay * sw.f1,
        };
        let shift = |own: u64, t: u64| if t >= switch_at { own.wrapping_add_signed(sw.step) } else { own };
        let mut tl = CmafTimeline::default();
        let mut out = Vec::new();
        let mut n = 0u64;
        let audio = |tl: &mut CmafTimeline, out: &mut Vec<(Track, u64, u64)>, n: &mut u64, upto: i64| {
            while (*n * 1_920) as i64 <= upto && *n * 1_920 < sw.audio_until {
                for _ in 0..pes {
                    if *n * 1_920 >= sw.audio_until {
                        break;
                    }
                    let own = BASE + *n * 1_920;
                    out.push((Track::Audio, tl.map(Track::Audio, shift(own, *n * 1_920)).ts, own));
                    *n += 1;
                }
            }
        };
        for i in 0..sw.pictures {
            let t = time(i) as i64;
            if sw.lead >= 0 {
                audio(&mut tl, &mut out, &mut n, t + sw.lead);
            }
            if stamped(i) {
                let own = BASE + presented(i);
                let (pts, dts) = (shift(own, time(i)), shift(BASE + time(i), time(i)));
                out.push((Track::Video, tl.map_picture(pts, dts).ts, own));
            } else {
                tl.note_unstamped_picture();
            }
            if sw.lead < 0 {
                audio(&mut tl, &mut out, &mut n, t + sw.lead);
            }
        }
        out
    }

    /// Video at 25 fps stamping only its random-access points (`gop`
    /// pictures apart), with audio a frame every 1 920 ticks fed in the
    /// demuxer's order — `lead` ahead of its picture (negative: behind) —
    /// whose source clock steps `back` behind where it ran at picture
    /// `at`, on both tracks. What each video stamp and audio frame maps to,
    /// with where the source would have had it without the step.
    fn sparse_with_audio(gop: u64, at: u64, back: u64, lead: i64) -> Vec<(Track, u64, u64)> {
        let sw = Stepping {
            f1: 3_600,
            f2: 3_600,
            at,
            step: -(back as i64),
            lead,
            pictures: 6 * gop,
            audio_until: u64::MAX,
        };
        stepping(&sw, |i| i % gop == 0)
    }

    /// Whether the video and the audio end on one offset — the source's own
    /// A/V relation — with every video stamp past the one before.
    fn av_in_step(out: &[(Track, u64, u64)]) -> bool {
        let video: Vec<u64> = out.iter().filter(|(t, ..)| *t == Track::Video).map(|&(_, ts, _)| ts).collect();
        av_together(out) && video.windows(2).all(|w| circ(w[1], w[0]) > 0)
    }

    /// Whether the video and the audio end on one offset, the stamps of a
    /// B-frame source stepping back in decode order as they may.
    fn av_together(out: &[(Track, u64, u64)]) -> bool {
        let last = |track: Track| {
            out.iter().rev().find(|(t, ..)| *t == track).map(|&(_, ts, own)| circ(ts, own)).unwrap()
        };
        last(Track::Video) == last(Track::Audio)
    }

    /// A source stamping only its random-access points whose clock steps
    /// back on both tracks stays one continuous timeline, A/V together:
    /// every video stamp and audio frame lands where the source would have
    /// had it without the step. Under a second behind the last stamp (2.2 s
    /// GOPs, 0.9 s), the video's stamp is three seconds behind the pictures
    /// since: with the audio ahead in the mux the audio took the step as a
    /// jump first, and the video, judged against its last stamp alone, was
    /// kept on its offset 3.06 s behind its pictures — a restart in the
    /// segmenter, that GOP published three seconds back without its audio.
    /// Past the video's window (4 s GOPs, 2 s), the video's new offset
    /// continued a frame past its last stamp, four seconds behind its
    /// pictures, and the audio followed it there — both tracks restarted.
    #[test]
    fn a_sparsely_stamped_source_stepping_back_stays_continuous() {
        for (gop, back) in [(55u64, 55 * 3_600 + 81_000), (100, 100 * 3_600 + 180_000)] {
            for lead in [27_000i64, 0, -1, -27_000] {
                let out = sparse_with_audio(gop, 3 * gop, back, lead);
                let wrong: Vec<_> = out.iter().filter(|(_, ts, own)| ts != own).collect();
                assert!(wrong.is_empty(), "GOP {gop}, lead {lead}: {wrong:?}");
            }
        }
    }

    /// Where `out` ends, for a failure: each track's last offset, and the
    /// video's stamps' offsets.
    fn ending(out: &[(Track, u64, u64)]) -> String {
        let offsets = |track: Track| -> Vec<i64> {
            out.iter().filter(|(t, ..)| *t == track).map(|&(_, ts, own)| circ(ts, own)).collect()
        };
        format!("video {:?}, audio last {:?}", offsets(Track::Video), offsets(Track::Audio).last())
    }

    /// A source stamping only its random-access points whose clock jumps
    /// between two of them, on both tracks, a second or more. The span
    /// between the stamps over the pictures between shows a plausible frame
    /// — 2 s forward on 2 s GOPs is 80 ms a picture, 1.5 s back 10 ms, 3 s
    /// back on 4 s GOPs 10 ms — and taken for one it hid the jump: the
    /// video's pictures took it up, stretched or squashed, while the audio,
    /// stamped every frame, met it as a jump, the two ending apart by it
    /// for good. The video takes the jump as the audio does, and they end
    /// on one offset, whatever the mux's lead and wherever in the GOP the
    /// jump falls.
    #[test]
    fn a_sparsely_stamped_source_jumping_between_its_stamps_keeps_audio_and_video_together() {
        for (gop, step) in [(50u64, 180_000i64), (50, -135_000), (100, -270_000), (50, 108_000), (100, 450_000)] {
            for phase in [gop / 4, gop / 2, 3 * gop / 4] {
                for lead in [27_000i64, 0, -1, -27_000, -99_000] {
                    let at = 3 * gop + phase;
                    let sw =
                        Stepping { f1: 3_600, f2: 3_600, at, step, lead, pictures: 8 * gop, audio_until: u64::MAX };
                    let out = stepping(&sw, |i| i % gop == 0);
                    assert!(av_in_step(&out), "GOP {gop}, step {step}, phase {phase}, lead {lead}: {}", ending(&out));
                }
            }
        }
    }

    /// A source stamping every picture that stamps only its random-access
    /// points from picture 250 on — an input switch to another encoder —
    /// whose clock jumps there or within its first GOP keeps A/V together:
    /// its first span is judged by the frame its pictures stamped one after
    /// another showed, and a picture placed in doubt at the jump goes on
    /// with the gap past the pictures handed out since. Learned from that
    /// span alone (2 s forward over 50 pictures, 80 ms), and the doubt
    /// judged as though no picture came between, the video took the jump up
    /// or closed it while the audio met it as a jump or kept it as a gap.
    #[test]
    fn a_source_that_stops_stamping_every_picture_as_its_clock_jumps_keeps_audio_and_video_together() {
        let cases =
            [(3_600u64, 50u64, 135_000i64), (3_600, 50, 225_000), (3_600, 100, -135_000), (1_800, 100, -135_000)];
        for (f2, gop, step) in cases {
            for phase in [0, gop / 2] {
                for lead in [27_000i64, 0, -1, -27_000] {
                    let sw = Stepping {
                        f1: 3_600,
                        f2,
                        at: 250 + phase,
                        step,
                        lead,
                        pictures: 250 + 5 * gop,
                        audio_until: u64::MAX,
                    };
                    let out = stepping(&sw, |i| i < 250 || (i - 250) % gop == 0);
                    let ends = ending(&out);
                    assert!(av_in_step(&out), "{f2}, GOP {gop}, step {step}, phase {phase}, lead {lead}: {ends}");
                }
            }
        }
    }

    /// The B-frame sources of the test above: one B-frame (IBP), and x264's
    /// default B-pyramid, stamping every picture until 250, their clock
    /// jumping there as they stop. In decode order their presentation times
    /// step by two frames and more (f, 3f, 2f, 5f, 4f), so the frame two
    /// pictures stamped in a row taught, by their PTS, was two frames: the
    /// first GOP's pictures were placed two frames apart, its stamp landed
    /// a GOP behind them, and the video opened an offset past them while
    /// the audio took the jump — A/V 2–7 s apart for good. The frame is
    /// learned from their decode times.
    #[test]
    fn a_b_frame_source_that_stops_stamping_every_picture_as_its_clock_jumps_keeps_audio_and_video_together() {
        let cases = [
            (3_600u64, 50u64, 180_000i64),
            (3_600, 100, 108_000),
            (3_600, 100, 135_000),
            (1_800, 50, 135_000),
            (1_800, 100, 180_000),
        ];
        for (name, order) in [("IBP", &IBP), ("B-pyramid", &PYRAMID)] {
            for (f2, gop, step) in cases {
                for lead in [27_000i64, 0, -1, -27_000] {
                    let sw = Stepping { f1: 3_600, f2, at: 250, step, lead, pictures: 250 + 5 * gop, audio_until: u64::MAX };
                    let out = stepping_with(&sw, order, 1, |i| i < 250 || (i - 250) % gop == 0);
                    let ends = ending(&out);
                    assert!(av_together(&out), "{name}, {f2}, GOP {gop}, step {step}, lead {lead}: {ends}");
                }
            }
        }
    }

    /// A source stamping only its random-access points that moves to
    /// another frame rate (25 to 50 fps, and back) at a random-access point,
    /// with or without a jump of its clock there. Its next span shows the
    /// new frame, which a stamp whose A/V relation holds teaches; the
    /// relation the stamp at the jump left, the video's gap ahead of the
    /// audio still to meet it, is no measure of the next one: taken for
    /// one, the new frame was refused, the pictures placed at the old one
    /// ran two seconds past the next stamp, and the video opened an offset
    /// of its own ahead of the audio.
    #[test]
    fn a_sparsely_stamped_source_changing_frame_rate_keeps_audio_and_video_together() {
        for (f1, f2) in [(3_600u64, 1_800u64), (1_800, 3_600)] {
            for step in [0i64, 45_000, 81_000, -81_000, 135_000, 225_000, -135_000] {
                for lead in [27_000i64, 0, -1, -27_000] {
                    let (g1, g2) = (180_000 / f1, 180_000 / f2);
                    let sw = Stepping {
                        f1,
                        f2,
                        at: 9 * g1,
                        step,
                        lead,
                        pictures: 9 * g1 + 6 * g2,
                        audio_until: u64::MAX,
                    };
                    let out = stepping(&sw, |i| if i < 9 * g1 { i % g1 == 0 } else { (i - 9 * g1) % g2 == 0 });
                    assert!(av_in_step(&out), "{f1} to {f2}, step {step}, lead {lead}: {}", ending(&out));
                }
            }
        }
    }

    /// A source stamping only its random-access points (2 s GOPs) whose
    /// audio stops — a switch to a video-only feed — and which moves to
    /// another frame rate stays on its own clock: with the audio stopped
    /// there is no track to ask whether the new frame its span shows hides
    /// a jump, and it is taken as the source's. The audio stops 8 s or 1 s
    /// before the change, at it, or half a second after it, the change
    /// coming at a stamp. Judged against the audio's last timestamp, every
    /// span was refused, each stamp landing seconds behind the pictures
    /// placed at the old frame and continued past them; and the audio taken
    /// for quiet only once the video's stamps had come a cross window past
    /// it — a GOP late on such a source, its progress moving at its stamps —
    /// the first GOP of the new rate was published at half or double speed
    /// and the video 2 s off its clock for good. It is taken for stopped
    /// once the pictures since its last timestamp, at the frame learned,
    /// run past the own window, wherever the stamps fall.
    #[test]
    fn a_sparsely_stamped_source_changing_frame_rate_after_its_audio_stops_stays_on_its_clock() {
        for (f1, f2) in [(3_600u64, 1_800u64), (1_800, 3_600)] {
            let (g1, g2) = (180_000 / f1, 180_000 / f2);
            let change = 6 * g1 * f1;
            for stops in [change - 720_000, change - 90_000, change, change + 45_000] {
                let sw = Stepping { f1, f2, at: 6 * g1, step: 0, lead: 0, pictures: 6 * g1 + 6 * g2, audio_until: stops };
                let out = stepping(&sw, |i| if i < 6 * g1 { i % g1 == 0 } else { (i - 6 * g1) % g2 == 0 });
                let wrong: Vec<_> = out.iter().filter(|(_, ts, own)| ts != own).collect();
                assert!(wrong.is_empty(), "{f1} to {f2}, audio stopping at {stops}: {wrong:?}");
            }
        }
    }

    /// A source stamping every picture — without B-frames, with one, and a
    /// B-pyramid — that switches to a video-only feed stamping only its
    /// random-access points (2 s GOPs), at its own frame rate or another,
    /// its audio stopping at the switch or a second before it, stays on its
    /// own clock. The audio, stopped, is not asked about the new feed's
    /// spans; the pictures it has gone without a timestamp for count the
    /// stamped ones before the switch. Asked, its last timestamp put the
    /// first GOP's span out of relation, the frame it showed was refused,
    /// and the video went 2–8 s off its clock for good.
    #[test]
    fn a_fully_stamped_source_switching_to_a_video_only_sparsely_stamped_feed_stays_on_its_clock() {
        for (name, order) in [("IPP", &IPP), ("IBP", &IBP), ("B-pyramid", &PYRAMID)] {
            for (f1, f2) in [(3_600u64, 3_600u64), (3_600, 1_800), (1_800, 3_600), (1_800, 1_800)] {
                let (at, gop) = (500, 180_000 / f2);
                for before in [0, 90_000] {
                    let sw = Stepping {
                        f1,
                        f2,
                        at,
                        step: 0,
                        lead: 0,
                        pictures: at + 5 * gop,
                        audio_until: at * f1 - before,
                    };
                    let out = stepping_with(&sw, order, 1, |i| i < at || (i - at) % gop == 0);
                    let wrong: Vec<_> =
                        out.iter().filter(|(t, ts, own)| *t == Track::Video && ts != own).collect();
                    assert!(wrong.is_empty(), "{name}, {f1} to {f2}, audio stopping {before} before: {wrong:?}");
                }
            }
        }
    }

    /// A source stamping one picture in a few whose audio comes in long PES
    /// — 341 ms, or 683 ms, near the 700 ms MPEG-TS lets a PTS go
    /// unrepeated — and whose clock jumps 2–3 s between two stamps (its
    /// frame rate doubling there, in the second case) keeps A/V together.
    /// Between two PES the audio has had no timestamp for a few pictures,
    /// and is asked all the same: it has not stopped, and the jump the span
    /// hides is the audio's too. Taken for stopped by those pictures at the
    /// frame the span shows, which the jump stretches, or past 700 ms at
    /// the frame learned, twice the new one, the span was learned and A/V
    /// ended apart by the jump.
    #[test]
    fn a_sparsely_stamped_source_whose_audio_comes_in_long_pes_is_asked_between_them() {
        // (audio frames a PES, frame from the jump on, GOP, jump, lead, phase)
        let cases = [(16u64, 3_600u64, 25u64, 270_000i64, 27_000i64, 1u64), (32, 1_800, 50, 180_000, 0, 2)];
        for (pes, f2, gop, step, lead, phase) in cases {
            let at = 12 * gop.max(20) + phase * gop / 3;
            let sw = Stepping { f1: 3_600, f2, at, step, lead, pictures: at + 8 * gop.max(20), audio_until: u64::MAX };
            let out = stepping_with(&sw, &IPP, pes, |i| i % gop == 0);
            assert!(av_in_step(&out), "{pes} a PES, {f2}, GOP {gop}, step {step}, lead {lead}: {}", ending(&out));
        }
    }

    /// Three B-frames without a pyramid: decode-order PTS f, 4f, 2f, 3f, 7f, …
    const IBBP: Order = Order { pattern: &[2, 0, 1], delay: 1 };

    /// One input of a run: pictures `f` ticks apart in GOPs of `gop`, each an
    /// IDR and then mini-GOPs sent in `order` (a short last one without
    /// reordering), the pictures whose decode index is a multiple of `every`
    /// carrying a timestamp; audio, where `lead` is given, a frame every
    /// 1 920 ticks muxed that far ahead of its time (negative: behind); the
    /// feed's clock `clock` ticks off the flow's.
    struct Input {
        f: u64,
        order: &'static Order,
        gop: u64,
        every: u64,
        lead: Option<i64>,
        clock: i64,
    }

    /// A feed of IPP pictures `f` ticks apart, 2 s GOPs, one picture in
    /// `every` stamped, its audio `lead` ahead in the mux, on `clock`.
    fn ipp(f: u64, every: u64, lead: i64, clock: i64) -> Input {
        Input { f, order: &IPP, gop: 180_000 / f, every, lead: Some(lead), clock }
    }

    /// `old` until `at` ticks and `new` from there, each event at its arrival
    /// — a picture at its decode time, an audio frame `lead` before its own
    /// — the new feed's picture `phase` arriving at `at`, for `until` ticks
    /// in all, the events `keep` refuses (by track, whether of the new feed,
    /// and arrival) left out; the output told of the switch
    /// ([`CmafTimeline::note_discontinuity`]) before the new feed's first
    /// event where `told`. What each video stamp and audio frame maps to,
    /// with where its feed would have had it on the flow's clock.
    fn switching(
        old: &Input,
        new: &Input,
        (at, phase, until): (u64, u64, u64),
        told: bool,
        keep: impl Fn(Track, bool, u64) -> bool,
    ) -> Vec<(Track, u64, u64)> {
        const BASE: u64 = 900_000;
        // (arrival, audio ahead of a picture at a tie unless it lags, of the
        // new feed, track, PTS, DTS, stamped, clock)
        let mut events = Vec::new();
        for (is_new, feed) in [(false, old), (true, new)] {
            let ours = |arrival: u64| if is_new { arrival >= BASE + at } else { arrival < BASE + at };
            let t0 = if is_new { (BASE + at).saturating_sub(phase * feed.f) } else { BASE };
            let m = feed.order.pattern.len() as u64;
            for i in 0..(until + at) / feed.f + 2 * feed.gop {
                let (g, j) = (i / feed.gop, i % feed.gop);
                let presented = match j {
                    0 => 0,
                    j if (j - 1) / m < (feed.gop - 1) / m => {
                        (j - 1) / m * m + 1 + feed.order.pattern[((j - 1) % m) as usize]
                    }
                    j => j,
                };
                let dts = t0 + i * feed.f;
                let pts = t0 + (g * feed.gop + presented + feed.order.delay) * feed.f;
                if ours(dts) && dts < BASE + until && dts >= BASE && keep(Track::Video, is_new, dts - BASE) {
                    events.push((dts, 1, is_new, Track::Video, pts, dts, i % feed.every == 0, feed.clock));
                }
            }
            if let Some(lead) = feed.lead {
                for n in 0.. {
                    let own = BASE + n * 1_920;
                    let arrival = own.saturating_add_signed(-lead);
                    if arrival >= BASE + until {
                        break;
                    }
                    if ours(arrival) && keep(Track::Audio, is_new, arrival.saturating_sub(BASE)) {
                        let tie = if lead >= 0 { 0 } else { 2 };
                        events.push((arrival, tie, is_new, Track::Audio, own, own, true, feed.clock));
                    }
                }
            }
        }
        events.sort_by_key(|e| (e.0, e.1));
        let mut tl = CmafTimeline::default();
        let mut switched = !told;
        let mut out = Vec::new();
        for (_, _, is_new, track, pts, dts, stamped, clock) in events {
            if is_new && !switched {
                tl.note_discontinuity();
                switched = true;
            }
            let on_clock = |t: u64| t.wrapping_add_signed(clock) & MASK_33;
            match track {
                Track::Audio => out.push((track, tl.map(track, on_clock(pts)).ts, pts)),
                Track::Video if stamped => out.push((track, tl.map_picture(on_clock(pts), on_clock(dts)).ts, pts)),
                Track::Video => tl.note_unstamped_picture(),
            }
        }
        out
    }

    /// An input switch the output is told of, from a feed stamping every
    /// picture to one at another frame rate stamping one picture in 35 (0.7
    /// s at 50 fps, 1.3 s at 25), on another clock or the same, keeps A/V
    /// together. Judged by the old feed's frame and decode times, the span
    /// from its last stamp to the new feed's first was no frame of either:
    /// the new feed's first pictures were placed at the old frame and its
    /// first stamp, landing behind them, taken for a small step back — the
    /// video went on that offset while the audio took the new feed's, A/V
    /// 1.1 s apart for good.
    #[test]
    fn a_switch_to_a_sparsely_stamped_feed_at_another_frame_rate_keeps_audio_and_video_together() {
        for (f1, f2) in [(3_600u64, 1_800u64), (1_800, 3_600)] {
            for clock in [-45_000i64, 0, 45_000, -180_000] {
                for lead in [0i64, 27_000, -27_000] {
                    let (old, new) = (ipp(f1, 1, lead, 0), ipp(f2, 35, lead, clock));
                    let out = switching(&old, &new, (900_777, 3, 3_060_000), true, |_, _, _| true);
                    assert!(av_together(&out), "{f1} to {f2}, clock {clock}, lead {lead}: {}", ending(&out));
                }
            }
        }
    }

    /// A switch the output is told of from a feed stamping only its
    /// random-access points (4 s GOPs) to one stamping every picture, on a
    /// clock 1.2 s behind or ahead: the pictures handed out since the old
    /// feed's last stamp are where its video got to, which the new feed's
    /// first stamp is judged against. Judged against that last stamp alone,
    /// four seconds back, the new feed's first stamp, 1.2 s behind where the
    /// video had got to, fell in the video's own window of it, and the video
    /// took the new clock while the audio went on from its own — A/V 1.2 s
    /// apart for good.
    #[test]
    fn a_switch_from_random_access_stamps_to_every_picture_stamped_keeps_audio_and_video_together() {
        for clock in [-108_000i64, -135_000, 108_000] {
            for lead in [27_000i64, 0, -99_000] {
                let (old, new) = (ipp(3_600, 100, lead, 0), ipp(3_600, 1, lead, clock));
                let out = switching(&old, &new, (900_000, 3, 3_060_000), true, |_, _, _| true);
                assert!(av_together(&out), "clock {clock}, lead {lead}: {}", ending(&out));
            }
        }
    }

    /// A failover the output is told of: the main feed (one stamp every 2 s)
    /// gone for 5 s and the backup, on the same clock at another frame rate
    /// (one stamp every 2 s), taking over; and a feed stamping one picture
    /// in 17 (0.7 s) whose audio stops for 1–2 s about a jump of its clock
    /// of 2–3 s forward that the span between two stamps hides. Each keeps
    /// A/V together. The A/V relation a video stamp
    /// keeps was measured against the audio as it was — on another offset,
    /// or stopped — and judged against the audio as it is, it refused the
    /// frame the new span showed (the video 2 s off the audio for good), or
    /// passed the span hiding the jump (1.9 s apart).
    #[test]
    fn a_sparsely_stamped_source_whose_audio_moves_or_pauses_keeps_audio_and_video_together() {
        // (old frame, new frame, the backup's clock, how long the main feed
        // is gone before the switch, whether the output is told of it)
        let failovers = [
            (3_600u64, 1_800u64, 0i64, 450_000u64, true),
            (1_800, 3_600, 0, 450_000, true),
            (3_600, 3_600, 0, 450_000, true),
            (3_600, 1_800, 0, 450_000, false),
            (3_003, 1_800, -450_000, 180_000, false),
        ];
        for (f1, f2, clock, gone, told) in failovers {
            let old = Input { gop: 60, ..ipp(f1, 180_000 / f1, 0, 0) };
            let new = ipp(f2, 180_000 / f2, 0, clock);
            let failed_over = |_: Track, is_new: bool, arrival: u64| is_new || arrival + gone < 900_777;
            let out = switching(&old, &new, (900_777, 3, 3_060_000), told, failed_over);
            assert!(av_together(&out), "failover {f1} to {f2}, clock {clock}, told {told}: {}", ending(&out));
        }
        // (frame from the jump on, order, pictures between stamps, jump,
        // audio out before it, and after)
        let pauses = [
            (3_600u64, &IPP, 17u64, 270_000i64, 90_000u64, 90_000u64),
            (3_600, &IPP, 17, 180_000, 90_000, 90_000),
            (3_600, &IPP, 17, 270_000, 45_000, 45_000),
            (3_003, &IBP, 59, 270_000, 135_000, 45_000),
        ];
        for (f2, order, every, jump, before, after) in pauses {
            let old = Input { order, gop: 50, every: every.min(50), ..ipp(3_600, 0, 0, 0) };
            let new = Input { order, gop: 60, every, ..ipp(f2, 0, 0, jump) };
            let paused = |t: Track, _: bool, arrival: u64| {
                t == Track::Video || arrival + before < 900_777 || arrival >= 900_777 + after
            };
            let out = switching(&old, &new, (900_777, 3, 3_060_000), false, paused);
            assert!(av_together(&out), "{f2}, jump {jump}, audio out {before} + {after}: {}", ending(&out));
        }
    }

    /// A switch the output is told of between two feeds on one clock, each
    /// stamping only its random-access points, whose audio the mux carries
    /// 1.1 s behind its pictures on the old feed and with them on the new:
    /// at the switch the audio steps forward 1.1 s, its A/V relation with
    /// it, and that was taken for a jump the video's span hid — the frame
    /// it showed refused, the video 2 s off the audio for good.
    #[test]
    fn a_switch_changing_the_mux_lead_by_over_a_second_on_one_clock_keeps_audio_and_video_together() {
        for (f2, lead2) in [(1_800u64, 0i64), (3_600, 0), (1_800, 27_000)] {
            let (old, new) = (ipp(3_600, 50, -99_000, 0), ipp(f2, 180_000 / f2, lead2, 0));
            let out = switching(&old, &new, (900_777, 3, 3_060_000), true, |_, _, _| true);
            assert!(av_together(&out), "to {f2}, lead {lead2}: {}", ending(&out));
        }
        // From the audio ahead to the audio 1.1 s behind, untold: the audio
        // stepping back onto the video's offset, the span the video's next
        // stamp shows is no jump.
        let (old, new) = (ipp(3_600, 50, 27_000, 0), ipp(1_800, 100, -99_000, 0));
        let out = switching(&old, &new, (900_777, 3, 3_060_000), false, |_, _, _| true);
        assert!(av_together(&out), "ahead to behind, untold: {}", ending(&out));
    }

    /// A video-only B-frame source stamping one picture in three or two —
    /// three B-frames, one, a B-pyramid — whose clock jumps between two
    /// stamps goes on where it would have without the jump: a new offset
    /// after pictures without a timestamp continues their decode times, a
    /// frame apart. A frame past the newest presentation time — a mini-GOP
    /// ahead of the pictures placed, in decode order — left a hole of up
    /// to three frames at every such jump, and one stretched GOP.
    #[test]
    fn a_video_only_b_frame_source_stamping_one_picture_in_a_few_continues_across_a_jump() {
        for (name, order) in [("IBBP", &IBBP), ("IBP", &IBP), ("B-pyramid", &PYRAMID)] {
            for f in [3_600u64, 1_800] {
                for every in [3u64, 2] {
                    for jump in [-450_000i64, -180_000, 180_000, 450_000] {
                        let feed = |clock| Input { f, order, gop: 180_000 / f, every, lead: None, clock };
                        let at = 250 * f;
                        let out = switching(&feed(0), &feed(jump), (at, 250, at + 900_000), false, |_, _, _| true);
                        let wrong: Vec<_> = out.iter().filter(|(_, ts, own)| ts != own).collect();
                        assert!(wrong.is_empty(), "{name}, {f}, one in {every}, jump {jump}: {wrong:?}");
                    }
                }
            }
        }
    }

    /// An input switch the output is told of, landing mid-GOP of a feed
    /// stamping only its random-access points: the new feed's pictures
    /// before its first stamp are not counted, and that stamp, forward of
    /// the old feed's pictures by as long as they ran, is a gap there. A
    /// video-only feed 1.9 s before its first stamp, at the old frame rate
    /// or twice it (1.4 s); one with 4 s GOPs 3.9 s before it (the pictures
    /// counted at the old frame, or at 3 003 ticks from a 50 fps feed); the
    /// same feed across a PMT version change the output is told of; and a
    /// 4 s-GOP feed whose audio the mux carries 1.1 s behind its pictures,
    /// on a clock 0.5 s ahead, 3.6 s before it —
    /// each has every video stamp on its own feed's clock: the old feed's
    /// at their own times, the new feed's at theirs, so every GOP runs its
    /// own span. In doubt by the old feed's stopped audio, or taken for a
    /// jump past a cross window, that stamp went a frame past the old
    /// feed's pictures and the next back onto the offset with the gap: the
    /// first GOP published at half speed or slower, and a low-latency
    /// output's next parts at that speed too.
    #[test]
    fn the_first_stamp_after_a_switch_mid_gop_is_where_the_new_pictures_ran_to() {
        let video_only = |f: u64, gop: u64| Input { f, order: &IPP, gop, every: gop, lead: None, clock: 0 };
        let late_audio = Input { gop: 100, ..ipp(3_600, 100, -99_000, 45_000) };
        // (old feed, new feed, the new feed's picture arriving at the switch, the switch)
        let cases = [
            (ipp(3_600, 1, 27_000, 0), video_only(3_600, 50), 3u64, 900_777u64),
            (ipp(3_600, 1, 0, 0), video_only(1_800, 100), 30, 900_777),
            (ipp(3_600, 1, -99_000, 0), video_only(3_600, 100), 3, 900_777),
            (ipp(1_800, 1, 0, 0), video_only(3_600, 100), 3, 900_777),
            (video_only(3_600, 100), video_only(3_600, 100), 203, 203 * 3_600),
            (Input { gop: 100, ..ipp(3_600, 1, 0, 0) }, late_audio, 9, 904_000),
        ];
        for (old, new, phase, at) in cases {
            let out = switching(&old, &new, (at, phase, 3_060_000), true, |_, _, _| true);
            let video: Vec<i64> =
                out.iter().filter(|(t, ..)| *t == Track::Video).map(|&(_, ts, own)| circ(ts, own)).collect();
            let switched = video.iter().position(|o| *o != 0).unwrap_or(video.len());
            assert!(
                video[switched..].iter().all(|o| *o == new.clock),
                "{} to {} fps, GOP {}, picture {phase}: {video:?}",
                90_000 / old.f,
                90_000 / new.f,
                new.gop
            );
            if new.lead.is_some() {
                assert!(av_together(&out), "{}", ending(&out));
            }
        }
    }

    /// A switch on an output that never had audio, to a feed stamping one
    /// picture in three whose clock is 2 s ahead: with no audio to read the
    /// step against, the first stamp is not taken for the gap of the
    /// pictures before it, and the jump is closed a frame on, as a lone
    /// track's is — not kept as a 2 s hole with the video 2 s ahead.
    #[test]
    fn a_never_audio_switch_closes_a_clock_jump_within_the_cross_window() {
        let feed = |clock: i64| Input { f: 3_600, order: &IPP, gop: 50, every: 3, lead: None, clock };
        for clock in [135_000i64, 180_000, 260_000] {
            for phase in [4u64, 5, 10] {
                let out = switching(&feed(0), &feed(clock), (900_000, phase, 3_060_000), true, |_, _, _| true);
                let video: Vec<i64> =
                    out.iter().filter(|(t, ..)| *t == Track::Video).map(|&(_, ts, own)| circ(ts, own)).collect();
                assert!(
                    video.iter().all(|o| o.abs() < OWN_WINDOW_90K),
                    "clock +{clock}, picture {phase}: {video:?}"
                );
            }
        }
    }

    /// Only the first stamp after a switch is taken for the gap of the
    /// pictures before it: a video-only feed stamping every second picture,
    /// whose clock jumps 2 s forward 5 s after the switch, has the jump
    /// closed a frame on, as a lone track's is — not kept as a 2 s hole.
    #[test]
    fn only_the_first_stamp_after_a_switch_is_taken_for_a_gap() {
        const F: u64 = 3_600;
        const BASE: u64 = 900_000;
        let mut tl = CmafTimeline::default();
        for i in 0..50 {
            tl.map_picture(BASE + i * F, BASE + i * F);
        }
        tl.note_discontinuity();
        let mut last = 0;
        for i in 50..300u64 {
            let src = BASE + i * F + if i >= 175 { 180_000 } else { 0 };
            if i % 2 == 1 {
                tl.note_unstamped_picture();
                continue;
            }
            let ts = tl.map_picture(src, src).ts;
            if i > 50 {
                assert_eq!(circ(ts, last), (2 * F) as i64, "picture {i}");
            }
            last = ts;
        }
    }
}
