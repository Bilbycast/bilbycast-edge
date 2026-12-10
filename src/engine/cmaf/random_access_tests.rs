// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! An H.264 source with no IDR at all, through CMAF passthrough
//! (bilbycast-edge#212): its random-access points are intra pictures
//! carrying a recovery-point SEI, as an IDR-less DVB feed sends them, and the
//! output used to publish `init.mp4` and no segment, ever, and say nothing.
//!
//! The access units are real bitstream: the parameter sets of a broadcast
//! capture (the sky-witness SPS / PPS `param_sets` reads), its recovery-point
//! SEI as measured (`nalu`), and slices whose headers carry real
//! `first_mb_in_slice` / `slice_type` / `pic_parameter_set_id` ahead of
//! filler. A gradual-decoding-refresh message is the same SEI with
//! `recovery_frame_cnt` 4.
//!
//! One test drives the whole output from a flow's broadcast to an origin of
//! its own, TS muxed and demuxed, and reads back what it published. The
//! others drive [`handle_frame`] as the output loop does, setting
//! `intake_wait` — how long a packet waited in the intake — so that each
//! access unit arrived on a clock of the test's own, 25 fps apart and a
//! minute in the past: the random-access watch, which times its wait by
//! arrival, sees a wait of seconds in a moment.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{Method, StatusCode, Uri};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use super::param_sets::tests::{Bits, h264_pps, h264_sps, hx};
use super::*;
use crate::engine::rtmp::ts_mux::TsMuxer;
use crate::manager::events::Event;
use crate::stats::collector::FlowStatsAccumulator;

/// 24 fps, and a 24-picture GOP: with one-second segments, segment `n` is
/// GOP `n`.
const FRAME: u64 = 3_750;
const GOP: i64 = 24;
/// Far enough in that the GOP before the first is not below zero.
const BASE: u64 = 9_000_000;

/// The SEI of broadcast-spts-h264-1080p25-ac3.ts at each random-access
/// point: buffering_period, recovery_point (count 0), pic_timing.
const SEI_RP: &[u8] = &[0x06, 0x00, 0x01, 0xC0, 0x06, 0x01, 0x84, 0x01, 0x01, 0x32, 0x80];
/// A recovery point with `recovery_frame_cnt` 4: gradual decoding refresh.
const SEI_GDR: &[u8] = &[0x06, 0x06, 0x02, 0x28, 0x40, 0x80];
const AUD: &[u8] = &[0x09, 0xF0];

fn sky_sps() -> Vec<u8> {
    hx(concat!(
        "67640028ad843588742050b041074421ac47361882a210ffa69a4d5a31526c862c92c8a431cb10",
        "4111251c28c716161d1e09050b05d06d087fd7af93f11fd7e6f8af0870d608a0a0b290078044fd",
        "e036a020202800000300080000030194a0",
    ))
}

fn sky_pps() -> Vec<u8> {
    hx("68ef3cb0")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pic {
    I,
    P,
    B,
}

/// A non-IDR slice of `pic`'s type naming PPS 0, filler behind its header.
fn slice(pic: Pic) -> Vec<u8> {
    let (header, slice_type) = match pic {
        Pic::I => (0x41, 7),
        Pic::P => (0x41, 5),
        Pic::B => (0x01, 6),
    };
    let mut nal = Bits::new(&[header]).ue(0).ue(slice_type).ue(0).put(0x5A, 8).done();
    nal.extend((0..200u32).map(|i| (i as u8) | 1));
    nal
}

/// An open GOP, M = 3, in decode order: the I picture first, presenting
/// third, then the two leading B pictures presenting before it (they
/// reference the GOP before), then P and two B pictures at a time. Decode
/// position `d` of GOP `g`: the picture, its PTS and DTS.
fn open_gop(g: i64, d: i64) -> (Pic, u64, u64) {
    let (pic, p) = match d {
        0 => (Pic::I, 2),
        1 | 2 => (Pic::B, d - 1),
        _ if d % 3 == 0 => (Pic::P, d + 2),
        _ => (Pic::B, d - 1),
    };
    let at = |i: i64| (BASE as i64 + (g * GOP + i) * FRAME as i64) as u64;
    (pic, at(p), at(d - 2))
}

/// The access unit for `pic`: the I picture carries the parameter sets and
/// `sei`, as a DVB encoder sends them at each random-access point.
fn access_unit(pic: Pic, sei: &[u8]) -> Vec<Vec<u8>> {
    match pic {
        Pic::I => vec![AUD.to_vec(), sky_sps(), sky_pps(), sei.to_vec(), slice(Pic::I)],
        _ => vec![AUD.to_vec(), slice(pic)],
    }
}

fn annex_b(nalus: &[Vec<u8>]) -> Vec<u8> {
    nalus.iter().flat_map(|n| [0, 0, 0, 1].iter().chain(n.iter()).copied()).collect()
}

/// An origin that takes every PUT and answers anything else 404: a fresh
/// stream with no window to restore and no clip queue.
#[derive(Default)]
struct Origin {
    puts: Mutex<Vec<(String, Bytes)>>,
    /// How long it takes to answer a PUT of `init.mp4`.
    init_stall: Duration,
    /// How long it takes to answer a PUT of a segment.
    segment_stall: Duration,
}

async fn serve(State(origin): State<Arc<Origin>>, method: Method, uri: Uri, body: Bytes) -> StatusCode {
    if method != Method::PUT {
        return StatusCode::NOT_FOUND;
    }
    if uri.path().ends_with("/init.mp4") {
        tokio::time::sleep(origin.init_stall).await;
    }
    if uri.path().ends_with(".m4s") {
        tokio::time::sleep(origin.segment_stall).await;
    }
    origin.puts.lock().unwrap().push((uri.path().to_string(), body));
    StatusCode::OK
}

/// A running origin, its `ingest_url` and its server task.
type Running = (Arc<Origin>, String, tokio::task::JoinHandle<()>);

/// A running origin.
async fn origin() -> Running {
    stalling_origin(Duration::ZERO).await
}

/// A running origin that takes `init_stall` to answer a PUT of `init.mp4`.
async fn stalling_origin(init_stall: Duration) -> Running {
    serving(Origin { init_stall, ..Origin::default() }).await
}

/// `origin`, running.
async fn serving(origin: Origin) -> Running {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = Arc::new(origin);
    let app = axum::Router::new().fallback(serve).with_state(origin.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, format!("http://{addr}/live"), server)
}

fn config(ingest_url: &str) -> CmafOutputConfig {
    serde_json::from_value(serde_json::json!({
        "id": "o",
        "name": "o",
        "ingest_url": ingest_url,
        "segment_duration_secs": 1.0,
        "max_segments": 60,
        "manifests": ["hls"],
    }))
    .unwrap()
}

/// What a published video segment holds.
struct Fragment {
    base_dts: u64,
    /// `tfhd`'s default sample flags, which every sample but the first takes.
    default_flags: u32,
    first_flags: u32,
    /// Each sample: its duration, composition offset and NAL units.
    samples: Vec<(u32, i32, Vec<Vec<u8>>)>,
}

/// The boxes directly inside `buf`, each with its body.
fn boxes(buf: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 8 <= buf.len() {
        let size = u32::from_be_bytes(buf[at..at + 4].try_into().unwrap()) as usize;
        out.push((buf[at + 4..at + 8].try_into().unwrap(), &buf[at + 8..at + size]));
        at += size;
    }
    out
}

fn child<'a>(buf: &'a [u8], fourcc: &[u8; 4]) -> &'a [u8] {
    boxes(buf).into_iter().find(|(t, _)| t == fourcc).map(|(_, b)| b).expect("box")
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

/// Read back a segment `fmp4::build_media_segment` wrote: `tfhd` with
/// default sample flags, a version-1 `tfdt`, and a `trun` carrying a data
/// offset, first-sample flags, and each sample's duration, size and
/// composition offset.
fn fragment(seg: &[u8]) -> Fragment {
    let traf = child(child(seg, b"moof"), b"traf");
    let tfhd = child(traf, b"tfhd");
    let tfdt = child(traf, b"tfdt");
    let trun = child(traf, b"trun");
    let mut mdat = child(seg, b"mdat");
    let count = u32_at(trun, 4) as usize;
    let mut samples = Vec::new();
    for i in 0..count {
        let at = 16 + 12 * i;
        let (duration, size) = (u32_at(trun, at), u32_at(trun, at + 4) as usize);
        let cto = u32_at(trun, at + 8) as i32;
        let (body, rest) = mdat.split_at(size);
        mdat = rest;
        let mut nalus = Vec::new();
        let mut off = 0;
        while off + 4 <= body.len() {
            let len = u32_at(body, off) as usize;
            nalus.push(body[off + 4..off + 4 + len].to_vec());
            off += 4 + len;
        }
        samples.push((duration, cto, nalus));
    }
    Fragment {
        base_dts: u64::from_be_bytes(tfdt[4..12].try_into().unwrap()),
        default_flags: u32_at(tfhd, 8),
        first_flags: u32_at(trun, 12),
        samples,
    }
}

/// The random-access events raised: each one's `error_code`, details and
/// message.
fn random_access_events(
    rx: &mut mpsc::Receiver<Event>,
) -> Vec<(String, serde_json::Value, String)> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|e| {
            let details = e.details?;
            let code = details["error_code"].as_str()?.to_string();
            code.contains("random_access").then_some((code, details, e.message))
        })
        .collect()
}

/// The whole output: an IDR-less source, muxed to TS onto a flow's
/// broadcast, publishes a segment per GOP, each opening on the
/// recovery-point I picture flagged as the fragment's sync sample, with
/// the GOP's leading pictures after it. It joins mid-GOP, so the pictures
/// before its first recovery point are dropped. On the code before this
/// fix nothing was published but the init.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idr_less_source_publishes_segments_from_its_recovery_points() {
    let (origin, ingest_url, server) = origin().await;
    let (tx, _) = broadcast::channel::<RtpPacket>(1024);
    let stats = Arc::new(OutputStatsAccumulator::new("o".into(), "o".into(), "cmaf".into()));
    let flow_id = "edge212-idr-less";
    let flow_stats = Arc::new(FlowStatsAccumulator::new(flow_id.into(), flow_id.into(), "test".into()));
    let (events, mut events_rx) = crate::manager::events::event_channel();
    let cancel = CancellationToken::new();
    let output = spawn_cmaf_output(
        config(&ingest_url),
        &tx,
        stats,
        cancel.clone(),
        events,
        flow_id.to_string(),
        flow_stats,
    );

    // The last half of a GOP, then five whole ones.
    let feed = (GOP / 2..GOP).map(|d| (-1, d)).chain((0..5).flat_map(|g| (0..GOP).map(move |d| (g, d))));
    let mut muxer = TsMuxer::new();
    for (i, (g, d)) in feed.enumerate() {
        let (pic, pts, dts) = open_gop(g, d);
        let packets = muxer.mux_video(&annex_b(&access_unit(pic, SEI_RP)), pts, dts, pic == Pic::I);
        tx.send(RtpPacket {
            data: packets.iter().flat_map(|p| p.iter().copied()).collect::<Vec<u8>>().into(),
            sequence_number: i as u16,
            rtp_timestamp: 0,
            recv_time_us: 0,
            is_raw_ts: true,
            upstream_seq: None,
            upstream_leg_id: None,
            sender_timestamp_us: None,
        })
        .unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    // Segment n closes at GOP n + 1's recovery point: 0 to 3.
    let segment = |puts: &[(String, Bytes)], n: u64| {
        let path = format!("/live/seg-{n:05}.m4s");
        puts.iter().find(|(p, _)| *p == path).map(|(_, b)| b.clone())
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while segment(&origin.puts.lock().unwrap(), 3).is_none() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), output).await.unwrap().unwrap();
    server.abort();

    let puts = origin.puts.lock().unwrap().clone();
    let mut bases = Vec::new();
    for n in 0..4 {
        let seg = segment(&puts, n).unwrap_or_else(|| panic!("segment {n} was not published"));
        let f = fragment(&seg);
        assert_eq!(f.samples.len(), GOP as usize, "segment {n}: one GOP");
        assert_eq!(f.first_flags, 0x0200_0000, "segment {n}: the first sample is a sync sample");
        assert_eq!(f.default_flags, 0x0101_0000, "segment {n}: the rest are not");
        let (_, cto, nalus) = &f.samples[0];
        assert_eq!(nalus, &[SEI_RP.to_vec(), slice(Pic::I)], "segment {n}: opens on the recovery point");
        assert_eq!(*cto, 4 * FRAME as i32, "segment {n}: the I picture presents two frames on");
        for (i, (duration, _, nalus)) in f.samples.iter().enumerate() {
            assert_eq!(*duration, FRAME as u32, "segment {n} sample {i}");
            let pic = open_gop(0, i as i64).0;
            assert_eq!(nalus.last(), Some(&slice(pic)), "segment {n} sample {i}: decode order");
        }
        // The leading pictures follow it, presenting before it.
        assert_eq!(f.samples[1].1, FRAME as i32);
        assert_eq!(f.samples[2].1, FRAME as i32);
        bases.push(f.base_dts);
    }
    assert!(
        bases.windows(2).all(|w| w[1] - w[0] == GOP as u64 * FRAME),
        "each segment one GOP on: {bases:?}"
    );
    let raised = random_access_events(&mut events_rx);
    assert!(raised.is_empty(), "{raised:?}");
}


/// How far back the test's arrival clock starts: past every access unit a
/// test feeds, so each arrived in the past.
const HORIZON: Duration = Duration::from_secs(60);
/// One picture at 25 fps, on the arrival clock.
const TICK: Duration = Duration::from_millis(40);

/// [`handle_frame`] fed as the output loop feeds it, one H.264 access unit
/// at a time, each arriving 25 fps after the last on the test's arrival
/// clock unless the test leaves a gap.
struct Direct {
    state: CmafState,
    demuxer: TsDemuxer,
    config: CmafOutputConfig,
    base_url: String,
    stats: OutputStatsAccumulator,
    events: EventSender,
    rx: mpsc::Receiver<Event>,
    frame: u64,
    /// The arrival clock's zero.
    epoch: std::time::Instant,
    /// When the next access unit arrives, from `epoch`.
    clock: Duration,
    /// The flow the output is on: the key its segments are dated under
    /// (`FLOW_EPOCHS`), shared with every test that keeps the default.
    flow: &'static str,
    origin: Arc<Origin>,
    _server: tokio::task::JoinHandle<()>,
}

impl Direct {
    async fn new() -> Self {
        Self::on(origin().await)
    }

    fn on((origin, ingest_url, server): Running) -> Self {
        let (events, rx) = crate::manager::events::event_channel();
        Self {
            state: CmafState::new(),
            demuxer: TsDemuxer::new(None),
            config: config(&ingest_url),
            base_url: ingest_url,
            stats: OutputStatsAccumulator::new("o".into(), "o".into(), "cmaf".into()),
            events,
            rx,
            frame: 0,
            epoch: std::time::Instant::now().checked_sub(HORIZON).expect("a host up a minute"),
            clock: Duration::ZERO,
            flow: "edge212-direct",
            origin,
            _server: server,
        }
    }

    /// On a flow of its own, its arrival clock reaching `horizon` back: for
    /// a test that reads dates, or feeds more than [`HORIZON`] of video.
    async fn on_flow(flow: &'static str, horizon: Duration) -> Self {
        let mut out = Self::new().await;
        out.flow = flow;
        out.epoch = std::time::Instant::now().checked_sub(horizon).expect("a host up that long");
        out
    }

    /// The next access unit, 25 fps on from the last.
    async fn au(&mut self, nalus: Vec<Vec<u8>>) {
        self.picture(nalus, false).await;
    }

    /// The next access unit, an IDR.
    async fn idr(&mut self, nalus: Vec<Vec<u8>>) {
        self.picture(nalus, true).await;
    }

    async fn picture(&mut self, nalus: Vec<Vec<u8>>, is_keyframe: bool) {
        let pts = BASE + self.frame * 3_600;
        self.at(false, nalus, is_keyframe, pts, None).await;
    }

    /// The next access unit, H.264 or HEVC, presenting at `pts` and decoding
    /// at `dts` (`None`: as it presents).
    async fn at(
        &mut self,
        hevc: bool,
        nalus: Vec<Vec<u8>>,
        is_keyframe: bool,
        pts: u64,
        dts: Option<u64>,
    ) {
        self.frame += 1;
        let frame = if hevc {
            DemuxedFrame::H265 { nalus, pts, is_keyframe, pts_known: true, dts }
        } else {
            DemuxedFrame::H264 { nalus, pts, is_keyframe, pts_known: true, dts }
        };
        self.frame_in(frame).await;
        self.clock += TICK;
    }

    /// `n` access units, 25 fps apart: the `i`th is `nalus(i)`.
    async fn run(&mut self, n: usize, mut nalus: impl FnMut(usize) -> Vec<Vec<u8>>) {
        for i in 0..n {
            self.au(nalus(i)).await;
        }
    }

    /// Nothing arrives for `gap`: the input stopped sending.
    fn gap(&mut self, gap: Duration) {
        self.clock += gap;
    }

    /// `frame`, which arrived at `epoch + clock` and waited in the intake
    /// from then until now.
    async fn frame_in(&mut self, frame: DemuxedFrame) {
        let arrived = self.epoch + self.clock;
        self.state.intake_wait = std::time::Instant::now().saturating_duration_since(arrived);
        let base = self.base_url.clone();
        handle_frame(
            frame,
            &mut self.state,
            &mut self.demuxer,
            &self.config,
            &base,
            &format!("{base}/init.mp4"),
            "init.mp4",
            &format!("{base}/manifest.m3u8"),
            &format!("{base}/manifest.mpd"),
            true,
            false,
            &self.stats,
            &self.events,
            self.flow,
            0,
        )
        .await;
    }

    fn segment_open(&self) -> bool {
        self.state.video_seg.as_ref().is_some_and(|s| s.open_segment_base_dts_90k().is_some())
    }

    /// An H.264 access unit presenting at `pts` straight into the video
    /// segmenter, past the output's timeline, which takes a step back of
    /// seconds behind the pictures before it as a jump and carries the
    /// timeline on across it: a restart reaches the segmenter only where
    /// the two placed pictures without a timestamp seconds apart, which
    /// this stands in for.
    async fn pushed(&mut self, nalus: Vec<Vec<u8>>, is_keyframe: bool, pts: u64) {
        let arrived = self.epoch + self.clock;
        self.state.intake_wait = std::time::Instant::now().saturating_duration_since(arrived);
        let base = self.base_url.clone();
        push_video_sample(
            &mut self.state,
            VideoCodec::H264,
            nalus,
            Some(pts),
            0,
            is_keyframe,
            &self.config,
            &base,
            &format!("{base}/init.mp4"),
            "init.mp4",
            &format!("{base}/manifest.m3u8"),
            &format!("{base}/manifest.mpd"),
            true,
            false,
            &self.stats,
            &self.events,
            self.flow,
            0,
        )
        .await;
        self.clock += TICK;
    }

    /// An AAC frame of `source`'s, numbered `n` ([`aac_frame`]), straight
    /// into the audio path at `pts`, past the output's timeline, as
    /// [`Self::pushed`] puts a picture.
    fn aac_pushed(&mut self, source: u8, n: u64, pts: u64) {
        let DemuxedFrame::Aac { data, pts, config } = aac_frame(source, n, pts) else {
            unreachable!("an AAC frame");
        };
        handle_audio_frame(
            &mut self.state,
            &self.demuxer,
            &self.config,
            &data,
            pts,
            config,
            &self.events,
            self.flow,
        );
    }
}

/// Ten seconds of access units at 25 fps: the threshold for one-second
/// segments. The watch reports at the first access unit at or past it.
const THRESHOLD_AUS: usize = 250;
/// A little more than that, and a little less: clear of the microseconds
/// between the test stamping an access unit's arrival and the output reading
/// it, which put the access unit at the threshold either side of it.
const PAST: usize = THRESHOLD_AUS + 10;
const SHORT: usize = THRESHOLD_AUS - 10;

/// What a `cmaf_no_random_access` counted: its access units and, among
/// them, its gradual-refresh points. The report comes at the access unit at
/// the threshold or the one after it, and a wait that starts again at a
/// discontinuity counts the step into its first access unit.
fn counted(details: &serde_json::Value) -> (usize, usize) {
    let access_units = details["access_units"].as_u64().unwrap() as usize;
    assert!((THRESHOLD_AUS..=THRESHOLD_AUS + 2).contains(&access_units), "{details}");
    let waited = details["waited_secs"].as_f64().unwrap();
    assert!((10.0..10.1).contains(&waited), "{details}");
    (access_units, details["gradual_refresh_points"].as_u64().unwrap() as usize)
}

fn p() -> Vec<Vec<u8>> {
    vec![AUD.to_vec(), slice(Pic::P)]
}

/// An IDR slice (`nal_unit_type` 5) naming PPS 0, filler behind its header.
fn idr_slice() -> Vec<u8> {
    let mut nal = Bits::new(&[0x65]).ue(0).ue(7).ue(0).put(0x5A, 8).done();
    nal.extend((0..200u32).map(|i| (i as u8) | 1));
    nal
}

/// A source whose only recovery points are gradual decoding refresh starts
/// no segment, and is reported once, as such; the first recovery point with
/// a count of 0 starts one and ends the report. A stream discontinuity
/// arms the watch again, and a new source with no random access at all,
/// behind the segment the old one opened, is reported again — as a segment
/// that cannot close. Before this fix nothing was ever reported.
#[tokio::test]
async fn a_source_with_no_random_access_point_is_reported_once_per_wait() {
    let mut out = Direct::new().await;
    out.run(PAST, |i| {
        let pic = if i as i64 % GOP == 0 { Pic::I } else { Pic::P };
        access_unit(pic, SEI_GDR)
    })
    .await;
    assert!(!out.segment_open(), "gradual decoding refresh starts no segment");
    let raised = random_access_events(&mut out.rx);
    assert_eq!(raised.len(), 1, "{raised:?}");
    let (code, details, message) = &raised[0];
    assert_eq!(code, "cmaf_no_random_access");
    assert_eq!(details["reason"], "gradual_refresh_only");
    let (access_units, gradual_refresh) = counted(details);
    assert_eq!(gradual_refresh, access_units.div_ceil(GOP as usize), "the I pictures among them");
    assert_eq!(details["segment_open"], false);
    assert_eq!(details["flow_id"], "edge212-direct");
    assert!(message.contains("no segment can start"), "{message}");
    assert!(message.contains("nothing is published"), "{message}");

    // A recovery point with a count of 0 opens a segment and ends the wait.
    out.au(access_unit(Pic::I, SEI_RP)).await;
    assert!(out.segment_open());
    let raised = random_access_events(&mut out.rx);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].0, "cmaf_random_access_found");
    let waited = raised[0].1["waited_secs"].as_f64().unwrap();
    assert!((10.3..10.5).contains(&waited), "{waited}");
    out.run(GOP as usize, |_| p()).await;
    assert!(random_access_events(&mut out.rx).is_empty());

    // An input switch to a source of P pictures alone: nothing it sends is
    // published (edge#212), and the segment open at the switch, holding the
    // old source's pictures, waits for a random-access point to close, or
    // for the cap, 60 s from its start.
    out.frame_in(DemuxedFrame::Discontinuity).await;
    out.run(PAST, |_| p()).await;
    assert!(out.segment_open());
    assert!(out.state.video_seg.as_ref().unwrap().awaiting_random_access());
    let raised = random_access_events(&mut out.rx);
    assert_eq!(raised.len(), 1, "{raised:?}");
    let (code, details, message) = &raised[0];
    assert_eq!(code, "cmaf_no_random_access");
    assert_eq!(details["reason"], "no_random_access_point");
    assert_eq!(counted(details).1, 0);
    assert_eq!(details["segment_open"], true);
    assert!(message.contains("the open segment cannot close"), "{message}");
    assert!(message.contains("it is closed 60 s from its start"), "{message}");
    assert!(!message.contains("nothing is published"), "{message}");
    // Every access unit is dropped: no low-latency part goes out either.
    assert!(message.contains("the video is dropped"), "{message}");
    assert!(message.contains("no part or segment is published"), "{message}");
}

/// An intra-refresh encoder joined after its one IDR: its recovery points
/// ride P pictures, which is gradual decoding refresh too.
#[tokio::test]
async fn an_intra_refresh_source_is_reported_as_gradual_refresh() {
    let mut out = Direct::new().await;
    out.au(vec![sky_sps(), sky_pps(), SEI_RP.to_vec(), slice(Pic::P)]).await;
    out.run(PAST, |_| vec![SEI_RP.to_vec(), slice(Pic::P)]).await;
    assert!(!out.segment_open());
    let raised = random_access_events(&mut out.rx);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].1["reason"], "gradual_refresh_only");
    let (access_units, gradual_refresh) = counted(&raised[0].1);
    assert_eq!(gradual_refresh, access_units);
}

/// An intra-refresh encoder caught at its one IDR: the IDR opens a segment
/// and nothing after it can close it — until the open-segment cap does, a
/// minute in (the next test) — and that is reported, ahead of the cap. The
/// watch used to switch off at the first random-access point, and said
/// nothing.
#[tokio::test]
async fn an_intra_refresh_source_caught_at_its_idr_is_reported() {
    let mut out = Direct::new().await;
    out.idr(vec![AUD.to_vec(), sky_sps(), sky_pps(), idr_slice()]).await;
    assert!(out.segment_open());
    let gdr = || vec![AUD.to_vec(), SEI_RP.to_vec(), slice(Pic::P)];
    out.run(PAST, |_| gdr()).await;
    let raised = random_access_events(&mut out.rx);
    assert_eq!(raised.len(), 1, "{raised:?}");
    let (code, details, message) = &raised[0];
    assert_eq!(code, "cmaf_no_random_access");
    assert_eq!(details["reason"], "gradual_refresh_only");
    let (access_units, gradual_refresh) = counted(details);
    assert_eq!(gradual_refresh, access_units);
    assert_eq!(details["segment_open"], true);
    assert!(message.contains("no random-access point to close on for 10 s"), "{message}");
    assert!(message.contains("it is closed at 60 s (or 48 MiB)"), "{message}");
    // The access units go into the open segment until the cap: nothing says
    // they are dropped now.
    assert!(!message.contains("the video is dropped"), "{message}");
    assert!(!message.contains("nothing is added"), "{message}");
    assert!(
        !out.origin.puts.lock().unwrap().iter().any(|(path, _)| path.ends_with(".m4s")),
        "no segment closed",
    );
    // Once a wait: twenty seconds more is not reported again.
    out.run(500, |_| gdr()).await;
    assert!(random_access_events(&mut out.rx).is_empty());
}

// ── The open-segment cap (edge#212) ─────────────────────────────────────

/// Every playlist the origin took, in order.
fn playlists(origin: &Origin) -> Vec<String> {
    origin
        .puts
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.ends_with("/manifest.m3u8"))
        .map(|(_, body)| String::from_utf8(body.to_vec()).unwrap())
        .collect()
}

/// A playlist's rows — each one's URI, `#EXTINF` and whether an
/// `#EXT-X-DISCONTINUITY` opens it — and the parts listed after the last,
/// each one's URI and whether it is independent.
fn rows(playlist: &str) -> (Vec<(String, f64, bool)>, Vec<(String, bool)>) {
    let (mut rows, mut parts) = (Vec::new(), Vec::new());
    let mut discontinuity = false;
    let mut lines = playlist.lines();
    while let Some(line) = lines.next() {
        if line == "#EXT-X-DISCONTINUITY" {
            discontinuity = true;
        } else if let Some(extinf) = line.strip_prefix("#EXTINF:") {
            let secs = extinf.trim_end_matches(',').parse().unwrap();
            let uri = lines.next().unwrap().to_string();
            rows.push((uri, secs, std::mem::take(&mut discontinuity)));
        } else if let Some(part) = line.strip_prefix("#EXT-X-PART:") {
            let uri = part.split("URI=\"").nth(1).unwrap().split('"').next().unwrap().to_string();
            parts.push((uri, part.ends_with(",INDEPENDENT=YES")));
        }
    }
    (rows, parts)
}

/// A playlist's `#EXT-X-TARGETDURATION`.
fn target_duration(playlist: &str) -> u64 {
    playlist.lines().find_map(|l| l.strip_prefix("#EXT-X-TARGETDURATION:")).unwrap().parse().unwrap()
}

/// The IDR the tests of the cap send, carrying the capture's sets.
fn cap_idr() -> Vec<Vec<u8>> {
    vec![AUD.to_vec(), sky_sps(), sky_pps(), idr_slice()]
}

/// An intra-refresh encoder's picture: a recovery point on a P picture.
fn intra_refresh() -> Vec<Vec<u8>> {
    vec![AUD.to_vec(), SEI_RP.to_vec(), slice(Pic::P)]
}

/// An intra-refresh encoder caught at its one IDR publishes the segment the
/// IDR opened when the open-segment cap closes it, a minute in: one
/// segment, opening on the IDR, listed at its 60 s, and nothing after it
/// while the source sends no random-access point — the Warning about it
/// first. The next random-access point opens a segment after the gap, its
/// row behind an `#EXT-X-DISCONTINUITY`. The segment used to stay open,
/// unpublished, growing at the source's bitrate for as long as the source
/// ran.
#[tokio::test]
async fn an_intra_refresh_source_publishes_its_segment_at_the_cap() {
    let mut out = Direct::on_flow("edge212-cap", Duration::from_secs(300)).await;
    out.state.audio_muxing = Some(false);
    out.idr(cap_idr()).await;
    out.run(25 * 91 - 1, |_| intra_refresh()).await;
    let segs = published(&out.origin);
    assert_eq!(segs.len(), 1, "one segment, closed at the cap");
    assert_eq!((segs[0].base_dts, segs[0].samples.len()), (BASE, 1_500));
    assert_eq!(duration(&segs[0]), 60 * 90_000);
    assert_eq!(segs[0].first_flags, 0x0200_0000, "it opens on the IDR");
    assert_eq!(segs[0].default_flags, 0x0101_0000);
    assert!(!out.segment_open());
    let lists = playlists(&out.origin);
    let (listed, parts) = rows(lists.last().unwrap());
    assert_eq!(listed, [("seg-00000.m4s".to_string(), 60.0, false)]);
    assert!(parts.is_empty());
    let raised = random_access_events(&mut out.rx);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert!(raised[0].2.contains("it is closed at 60 s"), "{}", raised[0].2);

    let gap_end = out.frame;
    out.idr(cap_idr()).await;
    out.run(24, |_| p()).await;
    out.idr(cap_idr()).await;
    let segs = published(&out.origin);
    assert_eq!(segs.len(), 2);
    assert_eq!(segs[1].base_dts, BASE + gap_end * 3_600, "it opens on the random-access point");
    assert_eq!(segs[1].first_flags, 0x0200_0000);
    assert_eq!(duration(&segs[1]), 25 * 3_600);
    let (listed, _) = rows(playlists(&out.origin).last().unwrap());
    assert_eq!(
        listed,
        [("seg-00000.m4s".to_string(), 60.0, false), ("seg-00001.m4s".to_string(), 1.0, true)],
    );
    let raised = random_access_events(&mut out.rx);
    assert_eq!(raised.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["cmaf_random_access_found"]);
}

/// The minute the cap closes is uploaded under a deadline sized to it
/// (`upload::segment_put_deadline`): here the origin takes 45 s to answer
/// it, as an uplink carrying a 5 Mb/s source at 7 Mb/s would, and it is
/// published. Under the client's 30 s, which a two-second segment was
/// sized for, its PUT failed and it was never advertised — on an
/// intra-refresh source, the one segment it would publish. On tokio's
/// paused clock, so the 45 s takes none.
#[tokio::test(start_paused = true)]
async fn a_capped_segment_slow_to_upload_is_published() {
    let stall = Duration::from_secs(45);
    let mut out = Direct::on(serving(Origin { segment_stall: stall, ..Origin::default() }).await);
    out.flow = "edge212-cap-slow";
    out.epoch = std::time::Instant::now()
        .checked_sub(Duration::from_secs(300))
        .expect("a host up that long");
    out.state.audio_muxing = Some(false);
    let began = tokio::time::Instant::now();
    out.idr(cap_idr()).await;
    out.run(25 * 61, |_| intra_refresh()).await;
    assert!(began.elapsed() >= stall, "the origin took {stall:?} to answer");
    let lists = playlists(&out.origin);
    let (listed, _) = rows(lists.last().expect("a playlist"));
    assert_eq!(
        listed,
        [("seg-00000.m4s".to_string(), 60.0, false)],
        "the capped segment advertised"
    );
}

/// The same through a low-latency output, whose PUT and parts are those of
/// the segment while it is open. The cap closes and publishes it — listed
/// at its 60 s with no open row after it, where its parts were listed
/// without end — and no playlist lists more parts than the cap holds. The
/// next random-access point opens a segment after the gap, its first part
/// independent and its row, open and closed, behind an
/// `#EXT-X-DISCONTINUITY`; the target duration stays at the cap's. The
/// open segment's PUT used to run until the client's 30 s deadline cut it
/// (57 parts of 500 ms), and nothing was published after it.
#[tokio::test]
async fn a_low_latency_intra_refresh_source_publishes_its_segment_at_the_cap() {
    let mut out = Direct::on_flow("edge212-cap-ll", Duration::from_secs(300)).await;
    out.config.low_latency = true;
    out.config.chunk_duration_ms = 500;
    out.idr(cap_idr()).await;
    out.run(25 * 91 - 1, |_| intra_refresh()).await;
    let gap_end = out.frame;
    out.idr(cap_idr()).await;
    out.run(24, |_| p()).await;
    out.idr(cap_idr()).await;
    out.run(24, |_| p()).await;

    let segs = published(&out.origin);
    assert_eq!(segs.len(), 2, "the capped segment and the one after the gap");
    assert_eq!(segs[0].base_dts, BASE);
    assert_eq!(segs[1].base_dts, BASE + gap_end * 3_600);
    assert!(segs.iter().all(|s| s.first_flags == 0x0200_0000));
    let capped = out
        .origin
        .puts
        .lock()
        .unwrap()
        .iter()
        .find(|(path, _)| path.ends_with("/seg-00000.m4s"))
        .map(|(_, body)| ll_samples(body))
        .unwrap();
    assert_eq!(capped.len(), 1_500, "every picture up to the cap, its last part included");
    assert_eq!(capped.iter().map(|s| u64::from(s.0)).sum::<u64>(), 60 * 90_000);
    assert_eq!(capped.iter().filter(|s| s.1).count(), 1, "it opens on the IDR alone");
    let lists = playlists(&out.origin);
    let at_cap = [("seg-00000.m4s".to_string(), 60.0, false)];
    assert!(
        lists.iter().any(|l| rows(l) == (at_cap.to_vec(), Vec::new())),
        "the capped segment's row was published with none open after it",
    );
    let most = (OPEN_SEGMENT_MAX_RUN_SECS * 1_000.0 / 500.0).ceil() as usize;
    for list in &lists {
        assert!(rows(list).1.len() <= most, "{list}");
        assert!(target_duration(list) <= OPEN_SEGMENT_MAX_RUN_SECS as u64, "{list}");
    }
    let open_after_gap = lists
        .iter()
        .map(|l| rows(l))
        .find(|(listed, parts)| listed.len() == 2 && !parts.is_empty())
        .expect("the segment after the gap listed open");
    assert_eq!(open_after_gap.0[1].0, "seg-00001.m4s");
    assert!(open_after_gap.0[1].2, "the open row after the gap breaks the chain");
    assert_eq!(open_after_gap.1[0], ("seg-00001.m4s?part=0".to_string(), true));
    let (listed, _) = rows(lists.last().unwrap());
    assert_eq!(
        listed.iter().map(|r| (r.0.as_str(), r.2)).collect::<Vec<_>>(),
        [("seg-00000.m4s", false), ("seg-00001.m4s", true), ("seg-00002.m4s", false)],
        "the closed row after the gap keeps its tag; the next carries none",
    );
}

/// An input switch to a source that sends no random-access point for a
/// minute: the old source's segment, held open while the output drops what
/// the new source sends, is closed and published at the cap, 60 s from its
/// start — its last picture held to there — and the new source's
/// random-access point opens the next segment after the gap, behind an
/// `#EXT-X-DISCONTINUITY`; a low-latency output lists no part of the held
/// segment past its start's minute. The cap was judged only as a picture
/// was added to the segment, which the wait adds none to: the segment
/// stayed open, unpublished, for as long as the wait ran, and was published
/// as long as that, raising `#EXT-X-TARGETDURATION` for the output's life.
#[tokio::test]
async fn a_switch_to_a_source_with_no_random_access_point_closes_the_held_segment_at_the_cap() {
    for low_latency in [false, true] {
        let flow = if low_latency { "edge212-cap-wait-ll" } else { "edge212-cap-wait" };
        let mut out = Direct::on_flow(flow, Duration::from_secs(300)).await;
        out.config.low_latency = low_latency;
        out.config.chunk_duration_ms = 500;
        out.state.audio_muxing = Some(false);
        out.idr(cap_idr()).await;
        out.run(24, |_| p()).await;
        out.frame_in(DemuxedFrame::Discontinuity).await;
        out.run(25 * 61, |_| p()).await;
        assert!(!out.segment_open(), "low latency {low_latency}: closed at the cap");
        let gap_end = out.frame;
        out.idr(cap_idr()).await;
        out.run(24, |_| p()).await;
        out.idr(cap_idr()).await;
        out.run(24, |_| p()).await;

        let lists = playlists(&out.origin);
        let (listed, _) = rows(lists.last().unwrap());
        assert_eq!(
            listed[..2],
            [("seg-00000.m4s".to_string(), 60.0, false), ("seg-00001.m4s".to_string(), 1.0, true)],
            "low latency {low_latency}",
        );
        let most = (OPEN_SEGMENT_MAX_RUN_SECS * 1_000.0 / 500.0).ceil() as usize;
        for list in &lists {
            assert!(rows(list).1.len() <= most, "{list}");
            assert!(target_duration(list) <= OPEN_SEGMENT_MAX_RUN_SECS as u64, "{list}");
        }
        let raised = random_access_events(&mut out.rx);
        let (_, details, message) = raised
            .iter()
            .find(|r| r.0 == "cmaf_no_random_access")
            .expect("reported");
        assert_eq!(details["segment_open"], true);
        assert!(message.contains("it is closed 60 s from its start"), "{message}");
        if !low_latency {
            let segs = published(&out.origin);
            assert_eq!(
                (segs[0].base_dts, segs[0].samples.len()),
                (BASE, 25),
                "the old source's pictures alone"
            );
            assert_eq!(duration(&segs[0]), 60 * 90_000);
            assert_eq!(
                segs[1].base_dts,
                BASE + gap_end * 3_600,
                "the new source's random-access point"
            );
            assert_eq!(segs[1].first_flags, 0x0200_0000);
        }
    }
}

/// A restart the video segmenter meets — a stamp a minute behind the last
/// decode time, on a picture that is no random-access point — closes the
/// segment open where its pictures end, and the output publishes it then,
/// listed at its second with no row open after it: a low-latency output
/// finishes its PUT, the tail its parts left included. The source's video
/// is dropped until a random-access point, which opens the next segment
/// after the gap, behind an `#EXT-X-DISCONTINUITY`. The restarted picture
/// used to go into the open segment behind the last, and the segment,
/// closed at the restarted timeline's random-access point, was listed 0 s
/// long, the next stepping back with no tag; a low-latency output finished
/// a PUT with no segment opening only at the cap.
#[tokio::test]
async fn a_restart_is_published_where_it_ends_and_the_next_segment_follows_a_gap() {
    const BACK: u64 = BASE - 60 * 90_000;
    for low_latency in [false, true] {
        let flow = if low_latency { "edge212-restart-ll" } else { "edge212-restart" };
        let mut out = Direct::on_flow(flow, Duration::from_secs(300)).await;
        out.config.low_latency = low_latency;
        out.config.chunk_duration_ms = 500;
        out.state.audio_muxing = Some(false);
        out.idr(cap_idr()).await;
        out.run(24, |_| p()).await;
        out.pushed(p(), false, BACK).await;
        assert!(!out.segment_open(), "low latency {low_latency}: closed at the restart");
        let (listed, parts) = rows(playlists(&out.origin).last().unwrap());
        let closed = ("seg-00000.m4s".to_string(), 1.0, false);
        assert_eq!(listed, std::slice::from_ref(&closed), "low latency {low_latency}");
        assert!(parts.is_empty(), "low latency {low_latency}: no row open after it");
        for i in 1..5 {
            out.pushed(p(), false, BACK + i * 3_600).await;
        }
        assert!(!out.segment_open(), "low latency {low_latency}: dropped to a random-access point");
        out.pushed(cap_idr(), true, BACK + 5 * 3_600).await;
        for i in 6..30 {
            out.pushed(p(), false, BACK + i * 3_600).await;
        }
        out.pushed(cap_idr(), true, BACK + 30 * 3_600).await;

        let (listed, _) = rows(playlists(&out.origin).last().unwrap());
        assert_eq!(
            listed,
            [closed, ("seg-00001.m4s".to_string(), 1.0, true)],
            "low latency {low_latency}",
        );
        if low_latency {
            let samples = |name: &str| {
                out.origin
                    .puts
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(path, _)| path.ends_with(name))
                    .map(|(_, body)| ll_samples(body))
                    .unwrap()
            };
            let first = samples("/seg-00000.m4s");
            assert_eq!(first.len(), 25, "every picture, the tail included");
            assert!(first.iter().all(|s| s.0 == 3_600), "{first:?}");
            assert_eq!(samples("/seg-00001.m4s")[0], (3_600, true), "it opens on the point");
        } else {
            let segs = published(&out.origin);
            assert_eq!((segs[0].base_dts, segs[0].samples.len()), (BASE, 25));
            assert_eq!(duration(&segs[0]), 25 * 3_600);
            assert_eq!(segs[1].base_dts, BACK + 5 * 3_600, "the restarted timeline's point");
            assert_eq!(segs[1].first_flags, 0x0200_0000);
        }
    }
}

/// Every video sample of a low-latency segment's PUT, part by part: each
/// one's duration and whether it is a sync sample.
fn ll_samples(body: &[u8]) -> Vec<(u32, bool)> {
    let mut samples = Vec::new();
    for (fourcc, moof) in boxes(body) {
        if &fourcc != b"moof" {
            continue;
        }
        let trun = child(child(moof, b"traf"), b"trun");
        let count = u32_at(trun, 4) as usize;
        let first_flags = u32_at(trun, 12);
        for i in 0..count {
            let duration = u32_at(trun, 16 + 12 * i);
            samples.push((duration, i == 0 && first_flags == 0x0200_0000));
        }
    }
    samples
}

/// The longest a capped segment runs, in seconds.
const OPEN_SEGMENT_MAX_RUN_SECS: f64 = segmenter::OPEN_SEGMENT_MAX_RUN_90K as f64 / 90_000.0;

/// A muxed output's audio through the cap: the capped segment carries its
/// audio up to where its video ends — as much of it as has arrived — the
/// audio of the stretch whose video was dropped is dropped with it, and the
/// segment after the gap carries audio from its first picture on. Kept,
/// that stretch's ten seconds went into the fragment after the gap, ahead
/// of its first picture. So too where each picture arrives ahead of the
/// audio presenting with it, by 450 ms here, as a broadcast multiplexer
/// sends them: the stretch's last 450 ms of audio arrives after the
/// random-access point that ends the gap, and went into that fragment all
/// the same, ahead of its picture, until it was dropped as it came.
#[tokio::test]
async fn the_first_fragment_after_a_gap_carries_no_audio_before_its_video() {
    for lag in [0, 40_500] {
        let flow = if lag == 0 { "edge212-cap-audio" } else { "edge212-cap-audio-lag" };
        let mut out = Direct::on_flow(flow, Duration::from_secs(300)).await;
        let mut n = 0;
        for i in 0..1_800u64 {
            while n * AAC_90K + lag <= i * PIC_90K {
                out.frame_in(aac_frame(A, n, BASE + n * AAC_90K)).await;
                n += 1;
            }
            let key = i == 0 || i == 1_750 || i == 1_775;
            let au = if key { cap_idr() } else if i < 1_750 { intra_refresh() } else { p() };
            out.at(false, au, key, BASE + i * PIC_90K, None).await;
        }
        let segs = published_runs(&out.origin);
        assert_eq!(segs.len(), 2, "lag {lag}: the capped segment and the one after the gap");
        let capped = audio_frames(&segs[0]);
        let cap_end = ts_48k(BASE + 1_500 * PIC_90K);
        let arrived = ts_48k(BASE + 1_500 * PIC_90K - lag);
        let last = capped.last().expect("the capped segment carries its audio");
        assert!(
            last.0 < cap_end && last.0 + 1_024 >= arrived,
            "lag {lag}: up to its video's end: {last:?}"
        );
        let video_base = segs[1][&fmp4::VIDEO_TRACK_ID].base;
        assert_eq!(video_base, BASE + 1_750 * PIC_90K);
        let after = audio_frames(&segs[1]);
        let first = after.first().expect("the segment after the gap carries audio");
        assert!(
            first.0 >= ts_48k(video_base) && first.0 < ts_48k(video_base) + 1_024,
            "lag {lag}: its audio starts with its video: {first:?} against {}",
            ts_48k(video_base),
        );
    }
}

/// The output's first segment starts its audio with its first picture: the
/// twenty seconds of audio that came before any video are not in its
/// fragment, nor the audio presenting before that picture which arrives
/// after it (each picture 450 ms ahead of its audio, as a broadcast
/// multiplexer sends them). It carried all of it, up to the shed bound —
/// four segments until edge#212, a minute since — ahead of its video.
#[tokio::test]
async fn the_outputs_first_fragment_carries_no_audio_before_its_first_picture() {
    let mut out = Direct::on_flow("edge212-first-audio", Duration::from_secs(300)).await;
    const LAG: u64 = 40_500;
    const VIDEO_FROM: u64 = 500;
    let mut n = 0;
    for i in 0..VIDEO_FROM + 75 {
        while n * AAC_90K + LAG <= i * PIC_90K {
            out.frame_in(aac_frame(A, n, BASE + n * AAC_90K)).await;
            n += 1;
        }
        if i >= VIDEO_FROM {
            let key = (i - VIDEO_FROM).is_multiple_of(25);
            out.at(false, if key { cap_idr() } else { p() }, key, BASE + i * PIC_90K, None).await;
        }
    }
    let segs = published_runs(&out.origin);
    assert_eq!(segs.len(), 2);
    let video_base = segs[0][&fmp4::VIDEO_TRACK_ID].base;
    assert_eq!(video_base, BASE + VIDEO_FROM * PIC_90K);
    let first = audio_frames(&segs[0]);
    let head = first.first().expect("the first segment carries audio");
    assert!(
        head.0 >= ts_48k(video_base) && head.0 < ts_48k(video_base) + 1_024,
        "its audio starts with its video: {head:?} against {}",
        ts_48k(video_base),
    );
    let track: Vec<_> = segs.iter().flat_map(audio_frames).collect();
    for w in track.windows(2) {
        assert_eq!(w[0].0 + u64::from(w[0].1), w[1].0, "no gap and no overlap");
    }
}

/// Audio frames that run on from one another, the first starting within a
/// frame of `from` (90 kHz), every one `source`'s.
fn audio_from(frames: &[(u64, u32, u8, u32)], from: u64, source: u8, what: &str) {
    let first = frames.first().unwrap_or_else(|| panic!("{what}: carries audio"));
    assert!(
        first.0 >= ts_48k(from) && first.0 < ts_48k(from) + 1_024,
        "{what}: its audio starts with its video: {first:?} against {}",
        ts_48k(from),
    );
    assert!(frames.iter().all(|f| f.2 == source), "{what}: all {source:#x}'s: {frames:?}");
    for w in frames.windows(2) {
        assert_eq!(w[0].0 + u64::from(w[0].1), w[1].0, "{what}: no gap and no overlap");
    }
}

/// A restart's audio, through a muxed output: the segment the restart
/// closes carries its audio from its first picture to where its pictures
/// end, and the segment after the gap carries the restarted source's audio
/// from its first picture on, and none of the old timeline's — the restart
/// on a random-access point, which closes the one segment and opens the
/// next in one push; on another picture, the source's video dropped until
/// one; or in an input switch's wait. The old timeline's audio arrives
/// 300 ms ahead of its pictures, so it runs on past the segment the restart
/// closes; the restarted source's with its pictures. Opened in the push
/// that closed it, the segment after the restart had the audio before its
/// picture dropped as a gap's before the closed segment's fragment had
/// taken it — the first half second of that segment's audio; a switch's
/// hold left the closed segment's audio short of its pictures by the second
/// held back for the new source's audio, which never lands there; and the
/// restarted source's audio was dropped behind the old timeline's newest,
/// the segment after the gap carrying none.
#[tokio::test]
async fn a_restart_keeps_each_timeline_in_its_own_audio() {
    // Four-second GOPs at one-second segments: the segment the restart
    // closes runs past the three seconds a restart steps back.
    const GOP: u64 = 100;
    const LEAD: u64 = 27_000;
    // Half a second into the segment the restart closes, 3.46 s behind its
    // last picture.
    const BACK: u64 = BASE + GOP * PIC_90K + 45_000;
    for (point, switch, flow) in [
        (0, false, "edge212-restart-audio-point"),
        (5, false, "edge212-restart-audio-wait"),
        (5, true, "edge212-restart-audio-switch"),
    ] {
        let mut out = Direct::on_flow(flow, Duration::from_secs(300)).await;
        let mut n = 0;
        for i in 0..2 * GOP {
            while n * AAC_90K <= i * PIC_90K + LEAD {
                out.frame_in(aac_frame(A, n, BASE + n * AAC_90K)).await;
                n += 1;
            }
            let key = i % GOP == 0;
            out.at(false, if key { cap_idr() } else { p() }, key, BASE + i * PIC_90K, None).await;
        }
        if switch {
            out.frame_in(DemuxedFrame::Discontinuity).await;
        }
        let mut m = 0;
        for k in 0..point + 26 {
            let key = k == point || k == point + 25;
            out.pushed(if key { cap_idr() } else { p() }, key, BACK + k * PIC_90K).await;
            while m * AAC_90K <= k * PIC_90K {
                out.aac_pushed(B, m, BACK + m * AAC_90K);
                m += 1;
            }
        }

        let (listed, _) = rows(playlists(&out.origin).last().unwrap());
        assert_eq!(listed.len(), 3, "{flow}: {listed:?}");
        assert!(listed[2].2, "{flow}: the segment after the restart follows a gap");
        let segs = published_runs(&out.origin);
        assert_eq!(segs.len(), 3, "{flow}");
        let closed = &segs[1];
        let base = closed[&fmp4::VIDEO_TRACK_ID].base;
        assert_eq!(base, BASE + GOP * PIC_90K, "{flow}");
        let audio = audio_frames(closed);
        audio_from(&audio, base, A, &format!("{flow}: the segment the restart closed"));
        let end = ts_48k(BASE + 2 * GOP * PIC_90K);
        let last = audio.last().unwrap();
        assert!(
            last.0 < end && last.0 + u64::from(last.1) >= end,
            "{flow}: to its video's end: {last:?}"
        );

        let after = &segs[2];
        let base = after[&fmp4::VIDEO_TRACK_ID].base;
        assert_eq!(base, BACK + point * PIC_90K, "{flow}");
        let what = format!("{flow}: the segment after the restart");
        audio_from(&audio_frames(after), base, B, &what);
    }
}

/// A restart before the output's first segment leaves the old timeline's
/// audio behind: the first segment, opened by the restarted source's first
/// random-access point, carries the restarted source's audio from that
/// picture on. The old timeline's audio buffered past the restart went into
/// it ahead of the restarted audio, which was dropped behind it.
#[tokio::test]
async fn a_restart_before_the_first_segment_leaves_the_old_audio_behind() {
    const LEAD: u64 = 27_000;
    const BACK: u64 = BASE + 10 * PIC_90K;
    let mut out = Direct::on_flow("edge212-restart-audio-first", Duration::from_secs(300)).await;
    let mut n = 0;
    // Four seconds of pictures with the sets and no random-access point.
    let with_sets = || vec![AUD.to_vec(), sky_sps(), sky_pps(), slice(Pic::P)];
    for i in 0..100 {
        while n * AAC_90K <= i * PIC_90K + LEAD {
            out.frame_in(aac_frame(A, n, BASE + n * AAC_90K)).await;
            n += 1;
        }
        out.at(false, with_sets(), false, BASE + i * PIC_90K, None).await;
    }
    assert!(out.state.video_seg.is_some() && !out.segment_open());
    let mut m = 0;
    for k in 0..31 {
        let key = k == 5 || k == 30;
        out.pushed(if key { cap_idr() } else { p() }, key, BACK + k * PIC_90K).await;
        while m * AAC_90K <= k * PIC_90K {
            out.aac_pushed(B, m, BACK + m * AAC_90K);
            m += 1;
        }
    }
    let segs = published_runs(&out.origin);
    assert_eq!(segs.len(), 1);
    let base = segs[0][&fmp4::VIDEO_TRACK_ID].base;
    assert_eq!(base, BACK + 5 * PIC_90K);
    audio_from(&audio_frames(&segs[0]), base, B, "the first segment");
}

/// A restart of the source's video alone keeps the audio that carries on:
/// the old timeline's audio arrives 300 ms ahead of its pictures and runs on
/// on its own clock across the restart, as the output's timeline keeps
/// audio continuous across a step its video meets past its pictures. The
/// segment after the restart carries it on from where the closed segment's
/// ends, not a frame lost, in the segments whose pictures reach it; a
/// second of it on, a stray frame behind it is an overlap again. The old
/// timeline's audio was dropped whole at the restart: the 300 ms buffered
/// past the closed segment, a hole in the track.
#[tokio::test]
async fn a_restart_of_the_video_alone_keeps_the_audio_that_carries_on() {
    const GOP: u64 = 100;
    const LEAD: u64 = 27_000;
    const BACK: u64 = BASE + GOP * PIC_90K + 45_000;
    let mut out = Direct::on_flow("edge212-restart-audio-carries-on", Duration::from_secs(300)).await;
    let mut n = 0;
    // Six one-second segments after the restart, its pictures running past
    // the audio buffered at the restart.
    for i in 0..2 * GOP + 151 {
        // Once the audio has run on a second past the restart, a frame
        // 1.5 s behind it — a stray, not a restarted timeline — is dropped
        // behind what is buffered, as before the restart.
        if i == 2 * GOP + 60 {
            out.aac_pushed(B, 9_999, BASE + (n - 1) * AAC_90K - 135_000);
        }
        while n * AAC_90K <= i * PIC_90K + LEAD {
            out.frame_in(aac_frame(A, n, BASE + n * AAC_90K)).await;
            n += 1;
        }
        if i < 2 * GOP {
            let key = i % GOP == 0;
            out.at(false, if key { cap_idr() } else { p() }, key, BASE + i * PIC_90K, None).await;
        } else {
            let k = i - 2 * GOP;
            let key = k.is_multiple_of(25);
            out.pushed(if key { cap_idr() } else { p() }, key, BACK + k * PIC_90K).await;
        }
    }
    assert_eq!(out.state.restarts, 1);
    let segs = published_runs(&out.origin);
    assert_eq!(segs.len(), 8);
    audio_from(&audio_frames(&segs[1]), segs[1][&fmp4::VIDEO_TRACK_ID].base, A, "the segment the restart closed");
    let frames: Vec<_> = segs.iter().flat_map(audio_frames).collect();
    assert!(frames.iter().all(|f| f.2 == A));
    // Every frame from the first, each at its own time: the 1.5 s the
    // segments after the restart reached, and the 300 ms of it buffered
    // past the closed segment's end.
    assert!(frames.len() as u64 > 2 * GOP * PIC_90K / AAC_90K + 80, "{}", frames.len());
    for (i, f) in frames.iter().enumerate() {
        assert_eq!((f.0, f.3), (ts_48k(BASE) + i as u64 * 1_024, i as u32), "not a frame lost");
    }
}

/// A restart whose old timeline's audio arrives after the restart's
/// picture — the audio 300 ms behind its pictures in the mux, as the
/// restarted audio is — on a random-access point, or on another picture
/// with the restarted source's first random-access point arriving before
/// its audio. The segment after the restart carries the restarted audio
/// from its first picture on and none of the old timeline's. The old
/// timeline's late audio, past the segment's first picture, lifted its
/// floor and moved the overlap marker onto the old timeline: the restarted
/// audio was dropped behind it, the segment carrying the old audio 3.5 s
/// past its first picture, or, its floor gone, the restarted audio from
/// before its first picture.
#[tokio::test]
async fn a_restart_with_the_old_audio_arriving_after_it_publishes_the_restarted_audio() {
    const GOP: u64 = 100;
    const LAG: u64 = 27_000;
    const BACK: u64 = BASE + GOP * PIC_90K + 45_000;
    for (point, flow) in [(0, "edge212-restart-late-audio-point"), (5, "edge212-restart-late-audio-wait")] {
        let mut out = Direct::on_flow(flow, Duration::from_secs(300)).await;
        let mut n = 0;
        for i in 0..2 * GOP {
            let key = i % GOP == 0;
            out.at(false, if key { cap_idr() } else { p() }, key, BASE + i * PIC_90K, None).await;
            while n * AAC_90K + LAG <= i * PIC_90K {
                out.frame_in(aac_frame(A, n, BASE + n * AAC_90K)).await;
                n += 1;
            }
        }
        let mut m = 0;
        for k in 0..point + 26 {
            let key = k == point || k == point + 25;
            out.pushed(if key { cap_idr() } else { p() }, key, BACK + k * PIC_90K).await;
            // The old timeline's tail, two frames a picture — up to the
            // eighth picture, after the random-access point of the wait —
            // ahead of the restarted audio on the one PID.
            for _ in 0..2 {
                if n * AAC_90K < 2 * GOP * PIC_90K {
                    out.aac_pushed(A, n, BASE + n * AAC_90K);
                    n += 1;
                }
            }
            while m * AAC_90K + LAG <= k * PIC_90K {
                assert!(n * AAC_90K >= 2 * GOP * PIC_90K, "{flow}: the tail is all in");
                out.aac_pushed(B, m, BACK + m * AAC_90K);
                m += 1;
            }
        }
        assert_eq!(out.state.restarts, 1, "{flow}");
        let segs = published_runs(&out.origin);
        assert_eq!(segs.len(), 3, "{flow}");
        // The closed segment's audio is A's, running on: lagging its
        // pictures, it starts with what the fragment before it had yet to
        // be sent.
        let closed = audio_frames(&segs[1]);
        assert!(!closed.is_empty() && closed.iter().all(|f| f.2 == A), "{flow}: {closed:?}");
        for w in closed.windows(2) {
            assert_eq!(w[0].0 + u64::from(w[0].1), w[1].0, "{flow}: no gap and no overlap");
        }
        let after = &segs[2];
        let base = after[&fmp4::VIDEO_TRACK_ID].base;
        assert_eq!(base, BACK + point * PIC_90K, "{flow}");
        let what = format!("{flow}: the segment after the restart");
        audio_from(&audio_frames(after), base, B, &what);
    }
}

/// A restart under a mux sending its pictures 1.1 s ahead of their audio,
/// as a hardware encoder does: the old timeline's audio goes on arriving
/// for 1.1 s after the restart's picture, running a second and more past
/// where the audio was when it came. The segments after the restart carry
/// the restarted source's audio, every frame of it from the restart's first
/// picture at its own time, and none of the old timeline's (each a segment
/// late, as the audio arrives: the mux holds it more than a segment behind
/// its pictures). The rule the restart arms was ended by that tail alone,
/// taken for audio carrying on: the old audio went into the segments after
/// the restart and the restarted audio, behind it, was dropped as an
/// overlap — none of it published for four segments.
#[tokio::test]
async fn a_restart_under_a_video_lead_over_a_second_publishes_the_restarted_audio() {
    const GOP: u64 = 100;
    const LAG: u64 = 99_000;
    const BACK: u64 = BASE + GOP * PIC_90K + 45_000;
    let mut out = Direct::on_flow("edge212-restart-video-lead", Duration::from_secs(300)).await;
    let mut n = 0;
    for i in 0..2 * GOP {
        let key = i % GOP == 0;
        out.at(false, if key { cap_idr() } else { p() }, key, BASE + i * PIC_90K, None).await;
        while n * AAC_90K + LAG <= i * PIC_90K {
            out.frame_in(aac_frame(A, n, BASE + n * AAC_90K)).await;
            n += 1;
        }
    }
    let mut m = 0;
    for k in 0..126 {
        let key = k % 25 == 0;
        out.pushed(if key { cap_idr() } else { p() }, key, BACK + k * PIC_90K).await;
        // The old timeline's tail, two frames a picture, ahead of the
        // restarted audio on the one PID.
        for _ in 0..2 {
            if n * AAC_90K < 2 * GOP * PIC_90K {
                out.aac_pushed(A, n, BASE + n * AAC_90K);
                n += 1;
            }
        }
        while m * AAC_90K + LAG <= k * PIC_90K && n * AAC_90K >= 2 * GOP * PIC_90K {
            out.aac_pushed(B, m, BACK + m * AAC_90K);
            m += 1;
        }
    }
    assert_eq!(out.state.restarts, 1);
    let segs = published_runs(&out.origin);
    assert_eq!(segs.len(), 7, "two before the restart, five after");
    let after: Vec<_> = segs[2..].iter().flat_map(audio_frames).collect();
    assert!(after.iter().all(|f| f.2 == B), "none of the old timeline's: {after:?}");
    assert!(after.len() > 150, "{}", after.len());
    for (i, f) in after.iter().enumerate() {
        assert_eq!((f.0, f.3), (ts_48k(BACK) + i as u64 * 1_024, i as u32), "every restarted frame, at its own time");
    }
}

/// The source at `pics` pictures 25 fps apart, through the output as it
/// arrives, stamping only its random-access points (`gop` pictures apart)
/// and stepping its clock `step` at picture `at` on both tracks (negative:
/// back), behind a stream discontinuity there when `discontinuity` says so
/// (an input switch) — the audio from the same instant of the source's, a
/// frame every [`AAC_90K`] muxed `lead` ahead of its pictures (negative:
/// behind), source A's up to the step and B's after it.
async fn sparse_source(out: &mut Direct, gop: u64, pics: u64, at: u64, step: i64, lead: i64, discontinuity: bool) {
    let mut n = 0u64;
    let audio_upto = |n: &mut u64, upto: i64| {
        let mut frames = Vec::new();
        while (*n * AAC_90K) as i64 <= upto {
            let own = *n * AAC_90K;
            let (source, pts) =
                if own >= at * PIC_90K { (B, (BASE + own).wrapping_add_signed(step)) } else { (A, BASE + own) };
            frames.push(aac_frame(source, *n, pts));
            *n += 1;
        }
        frames
    };
    for i in 0..pics {
        let t = (i * PIC_90K) as i64 + lead;
        if lead >= 0 {
            for frame in audio_upto(&mut n, t) {
                out.frame_in(frame).await;
            }
        }
        if discontinuity && i == at {
            out.frame_in(DemuxedFrame::Discontinuity).await;
        }
        if i % gop == 0 {
            let pts = (BASE + i * PIC_90K).wrapping_add_signed(if i >= at { step } else { 0 });
            out.at(false, from(i as u8, cap_idr()), true, pts, None).await;
        } else {
            out.frame_in(DemuxedFrame::H264 { nalus: p(), pts: 0, is_keyframe: false, pts_known: false, dts: None })
                .await;
            out.clock += TICK;
        }
        if lead < 0 {
            for frame in audio_upto(&mut n, t) {
                out.frame_in(frame).await;
            }
        }
    }
}

/// A source stamping only its random-access points whose clock steps back
/// on both tracks is published as one timeline, A/V in step: 2.2 s GOPs
/// stepping back 0.9 s behind the last stamp, and 4 s GOPs stepping back
/// 2 s, the audio 300 ms ahead of its pictures in the mux, level with them
/// or 300 ms behind. Every picture a frame long from the first, no
/// `#EXT-X-DISCONTINUITY`, and every audio frame published, each segment's
/// from its first picture. The output's timeline judged a sparse stamp
/// against the last stamp alone, not where the pictures since had gone: the
/// 0.9 s step back was kept on its offset 3.1 s behind those pictures,
/// the 2 s step continued a frame past the last stamp, 4 s behind — a
/// restart either way, the GOP after it published three seconds back
/// behind a gap, its first moments of audio dropped (or all of it, the old
/// timeline's late audio holding it out) and, where the audio stayed on
/// its own clock, A/V three seconds apart in one fragment.
#[tokio::test]
async fn a_sparsely_stamped_source_stepping_back_is_published_as_one_timeline() {
    for (gop, back, lead, flow) in [
        (55, 55 * PIC_90K + 81_000, 27_000, "edge212-sparse-short-lead"),
        (55, 55 * PIC_90K + 81_000, 0, "edge212-sparse-short-level"),
        (55, 55 * PIC_90K + 81_000, -27_000, "edge212-sparse-short-lag"),
        (100, 100 * PIC_90K + 180_000, 27_000, "edge212-sparse-long-lead"),
        (100, 100 * PIC_90K + 180_000, 0, "edge212-sparse-long-level"),
        (100, 100 * PIC_90K + 180_000, -27_000, "edge212-sparse-long-lag"),
    ] {
        let mut out = Direct::on_flow(flow, Duration::from_secs(300)).await;
        sparse_source(&mut out, gop, 6 * gop, 3 * gop, -(back as i64), lead, false).await;
        assert_eq!(out.state.restarts, 0, "{flow}");
        let (listed, _) = rows(playlists(&out.origin).last().unwrap());
        assert_eq!(listed.len(), 5, "{flow}: {listed:?}");
        assert!(listed.iter().all(|row| !row.2), "{flow}: no discontinuity: {listed:?}");
        let segs = published_runs(&out.origin);
        let mut frames = Vec::new();
        for (j, seg) in segs.iter().enumerate() {
            let video = &seg[&fmp4::VIDEO_TRACK_ID];
            assert_eq!(video.base, BASE + j as u64 * gop * PIC_90K, "{flow}: segment {j}");
            assert!(video.samples.iter().all(|s| u64::from(s.0) == PIC_90K), "{flow}: segment {j}");
            let audio = audio_frames(seg);
            assert!(!audio.is_empty(), "{flow}: segment {j} carries audio");
            frames.extend(audio);
        }
        // Every audio frame from the first picture's, each at the time the
        // source had it before the step: the pictures' clock.
        assert!(frames.len() as u64 > 4 * gop * PIC_90K / AAC_90K, "{flow}: {}", frames.len());
        for (i, f) in frames.iter().enumerate() {
            assert_eq!((f.0, f.3), (ts_48k(BASE) + i as u64 * 1_024, i as u32), "{flow}: every frame, in step");
        }
    }
}

/// A source stamping only its random-access points whose clock jumps a
/// second or more between two of them, on both tracks, is published with
/// its audio and video in step after the jump, with and without a stream
/// discontinuity at it (an input switch to a backup of the same encoder on
/// another clock): 2 s forward and 1.5 s back on 2 s GOPs, 3 s back on 4 s
/// GOPs, half a GOP in, the audio 300 ms ahead of its pictures in the mux
/// or 300 ms behind. Every segment after the jump has its first picture and
/// its first audio frame on one offset from the source, the source's own
/// A/V relation, and no picture under a frame or over two. The span between
/// the stamps either side of the jump showed a plausible frame — 80 ms, or
/// 10 ms — which the output's timeline took, the GOP published stretched or
/// squashed while the audio took the jump as one: every segment after it
/// had its video two seconds ahead of its audio, or 1.5 or 3 behind, for
/// good.
#[tokio::test]
async fn a_sparsely_stamped_source_jumping_between_its_stamps_is_published_in_step() {
    for (gop, step, lead, flows) in [
        (50u64, 180_000i64, -27_000i64, ["edge212-sparse-jump-fwd-lag", "edge212-sparse-switch-fwd-lag"]),
        (50, 180_000, 27_000, ["edge212-sparse-jump-fwd-lead", "edge212-sparse-switch-fwd-lead"]),
        (50, -135_000, -27_000, ["edge212-sparse-jump-back-lag", "edge212-sparse-switch-back-lag"]),
        (50, -135_000, 27_000, ["edge212-sparse-jump-back-lead", "edge212-sparse-switch-back-lead"]),
        (100, -270_000, -27_000, ["edge212-sparse-jump-long-lag", "edge212-sparse-switch-long-lag"]),
        (100, -270_000, 27_000, ["edge212-sparse-jump-long-lead", "edge212-sparse-switch-long-lead"]),
    ] {
        for (discontinuity, flow) in [false, true].into_iter().zip(flows) {
            let mut out = Direct::on_flow(flow, Duration::from_secs(300)).await;
            let at = 3 * gop + gop / 2;
            sparse_source(&mut out, gop, 8 * gop, at, step, lead, discontinuity).await;
            let segs = published_runs(&out.origin);
            let after: Vec<_> = segs.iter().filter(|seg| audio_frames(seg).iter().any(|f| f.2 == B)).collect();
            assert!(after.len() >= 3, "{flow}: {} segments carry the source after the jump", after.len());
            // From the first segment whose audio is all the source's after
            // the jump on: its first picture and first audio frame on one
            // offset from where the source had them before the jump.
            for seg in after.iter().skip(1) {
                let video = &seg[&fmp4::VIDEO_TRACK_ID];
                let first = audio_frames(seg)[0];
                assert_eq!(first.2, B, "{flow}");
                let audio_off = first.0 as i64 - ts_48k(BASE + u64::from(first.3) * AAC_90K) as i64;
                // The random-access point opening it: picture `m * gop`,
                // marked with its number's low byte.
                let mark = video_sources(seg)[0];
                let pic = (0..8).map(|m| m * gop).find(|i| *i as u8 == mark).expect("a random-access point");
                let video_off = ts_48k(video.base) as i64 - ts_48k(BASE + pic * PIC_90K) as i64;
                assert!(
                    (video_off - audio_off).abs() <= 1_024,
                    "{flow}: picture {pic}: video {video_off}, audio {audio_off}"
                );
                let each: Vec<u32> = video.samples.iter().map(|s| s.0).collect();
                assert!(each.iter().all(|d| (PIC_90K..=2 * PIC_90K).contains(&u64::from(*d))), "{flow}: {each:?}");
            }
        }
    }
}

/// A source sending one B-frame (IBP) that stamps every picture until, at
/// picture 255, it stamps only its random-access points, 2 s apart — an
/// input switch to another encoder, with or without the stream
/// discontinuity — its clock jumping 1.5 s or 2 s forward there on both
/// tracks, the audio level with its pictures in the mux or 300 ms ahead, is
/// published with its audio and video in step after the jump: every
/// segment after it has its first picture and first audio frame on one
/// offset from the source, and no picture under a frame or over two. In
/// decode order its presentation times step by two frames and one back
/// (f, 3f, 2f, 5f, 4f): the output's timeline, learning the frame from two
/// pictures stamped in a row by their PTS, took two, placed the first GOP
/// after the jump two frames apart, its stamp a GOP behind them, and put
/// the video on an offset of its own seconds off its audio for good. It
/// learns the frame from the decode times the PES give, as the segmenter
/// places the pictures.
#[tokio::test]
async fn a_b_frame_source_that_stops_stamping_every_picture_as_its_clock_jumps_is_published_in_step() {
    const GOP: u64 = 50;
    const AT: u64 = 5 * 51;
    for (step, lead, discontinuity, flow) in [
        (180_000i64, 0i64, false, "edge212-ibp-jump-level"),
        (135_000, 27_000, false, "edge212-ibp-jump-lead"),
        (180_000, 0, true, "edge212-ibp-switch-level"),
        (135_000, 27_000, true, "edge212-ibp-switch-lead"),
    ] {
        let mut out = Direct::on_flow(flow, Duration::from_secs(300)).await;
        let mut n = 0u64;
        for i in 0..AT + 5 * GOP {
            while (n * AAC_90K) as i64 <= (i * PIC_90K) as i64 + lead {
                let own = BASE + n * AAC_90K;
                let frame = if n * AAC_90K >= AT * PIC_90K {
                    aac_frame(B, n, own.wrapping_add_signed(step))
                } else {
                    aac_frame(A, n, own)
                };
                out.frame_in(frame).await;
                n += 1;
            }
            if discontinuity && i == AT {
                out.frame_in(DemuxedFrame::Discontinuity).await;
            }
            let dts = BASE + i * PIC_90K;
            if i < AT {
                // GOPs of 51 pictures in decode order: the IDR presenting a
                // frame on, then P and B pictures by turns, each P
                // presenting two frames on and each B as it decodes.
                let (nalus, key, offset) = match i % 51 {
                    0 => (from(i as u8, cap_idr()), true, PIC_90K),
                    k if k % 2 == 1 => (p(), false, 2 * PIC_90K),
                    _ => (vec![AUD.to_vec(), slice(Pic::B)], false, 0),
                };
                out.at(false, nalus, key, dts + offset, (offset > 0).then_some(dts)).await;
            } else if (i - AT).is_multiple_of(GOP) {
                let dts = dts.wrapping_add_signed(step);
                out.at(false, from(i as u8, cap_idr()), true, dts + PIC_90K, Some(dts)).await;
            } else {
                out.frame_in(DemuxedFrame::H264 { nalus: p(), pts: 0, is_keyframe: false, pts_known: false, dts: None })
                    .await;
                out.clock += TICK;
            }
        }
        let segs = published_runs(&out.origin);
        let after: Vec<_> = segs.iter().filter(|seg| audio_frames(seg).iter().any(|f| f.2 == B)).collect();
        assert!(after.len() >= 3, "{flow}: {} segments carry the source after the jump", after.len());
        for seg in after.iter().skip(1) {
            let video = &seg[&fmp4::VIDEO_TRACK_ID];
            let first = audio_frames(seg)[0];
            assert_eq!(first.2, B, "{flow}");
            let audio_off = first.0 as i64 - ts_48k(BASE + u64::from(first.3) * AAC_90K) as i64;
            let mark = video_sources(seg)[0];
            let pic = (0..5).map(|m| AT + m * GOP).find(|i| *i as u8 == mark).expect("a random-access point");
            let video_off = ts_48k(video.base) as i64 - ts_48k(BASE + pic * PIC_90K) as i64;
            assert!((video_off - audio_off).abs() <= 1_024, "{flow}: picture {pic}: video {video_off}, audio {audio_off}");
            let each: Vec<u32> = video.samples.iter().map(|s| s.0).collect();
            assert!(each.iter().all(|d| (PIC_90K..=2 * PIC_90K).contains(&u64::from(*d))), "{flow}: {each:?}");
        }
    }
}

/// A 25 fps source with audio stamping only its IDRs, switched to a
/// video-only source at 50 fps stamping only its IDRs — 2 s GOPs either
/// side — is published on its own clock: every picture of the new source
/// a 50 fps frame, each of its segments opening at its IDR's own decode
/// time. The old source's audio, stopped at the switch, was still asked
/// about the new source's first span by its last timestamp — taken for
/// quiet only once the video's stamps had come three seconds past it, a
/// GOP late — and refused the 20 ms frame the span showed: that GOP was
/// placed 40 ms a picture, published at half speed, and every segment
/// after it 2 s off its clock.
#[tokio::test]
async fn a_switch_to_a_video_only_source_at_another_frame_rate_is_published_on_its_clock() {
    const AT: u64 = 300;
    const GOP_A: u64 = 50;
    const GOP_B: u64 = 100;
    const FRAME_50: u64 = 1_800;
    let mut out = Direct::on_flow("edge212-switch-video-only-50", Duration::from_secs(300)).await;
    let mut n = 0;
    for i in 0..AT {
        while n * AAC_90K <= i * PIC_90K {
            out.frame_in(aac_frame(A, n, BASE + n * AAC_90K)).await;
            n += 1;
        }
        if i % GOP_A == 0 {
            out.at(false, from(A, cap_idr()), true, BASE + i * PIC_90K, None).await;
        } else {
            let nalus = from(A, p());
            out.frame_in(DemuxedFrame::H264 { nalus, pts: 0, is_keyframe: false, pts_known: false, dts: None }).await;
            out.clock += TICK;
        }
    }
    out.frame_in(DemuxedFrame::Discontinuity).await;
    let start = BASE + AT * PIC_90K;
    for k in 0..6 * GOP_B {
        let (nalus, pts_known) = if k % GOP_B == 0 {
            // Each IDR marked with its GOP's number.
            (from(0xC0 + (k / GOP_B) as u8, cap_idr()), true)
        } else {
            (from(B, p()), false)
        };
        let pts = if pts_known { start + k * FRAME_50 } else { 0 };
        out.frame_in(DemuxedFrame::H264 { nalus, pts, is_keyframe: pts_known, pts_known, dts: None }).await;
        out.clock += Duration::from_millis(20);
    }
    let segs = published_runs(&out.origin);
    let new: Vec<_> = segs.iter().filter(|seg| video_sources(seg).first().is_some_and(|m| m & 0xF0 == 0xC0)).collect();
    assert!(new.len() >= 4, "{} segments of the new source", new.len());
    for seg in new {
        let video = &seg[&fmp4::VIDEO_TRACK_ID];
        let gop = u64::from(video_sources(seg)[0] - 0xC0);
        assert_eq!(video.base, start + gop * GOP_B * FRAME_50, "GOP {gop}: on the source's clock");
        let each: Vec<u32> = video.samples.iter().map(|s| s.0).collect();
        assert!(each.iter().all(|d| u64::from(*d) == FRAME_50), "GOP {gop}: {each:?}");
    }
}

/// A 25 fps source with audio switched to a video-only source stamping only
/// its IDRs, the switch landing mid-GOP of the new one — 1.88 s or 1.2 s
/// before its first IDR at 25 fps, 1.4 s at 50 fps, 3.88 s on 4 s GOPs — is
/// published on its own clock, on a standard output and a low-latency one:
/// each segment of the new source opens at its IDR's own decode time, every
/// picture a frame. The new source's pictures before its first IDR, which
/// the output drops, are not counted by the timeline, and that IDR, 1.88 s
/// past the old source's last picture, was put in doubt by the old source's
/// stopped audio: placed a frame past that picture, the next IDR back on the
/// clock, the first GOP published at half speed from 1.9 s early — and on
/// the low-latency output the next GOP's first part at that speed too, and
/// every segment after it 1.8 s ahead of its clock for over a minute.
#[tokio::test]
async fn a_switch_mid_gop_of_a_video_only_source_stamping_only_its_idrs_is_published_on_its_clock() {
    const AT: u64 = 300;
    const GOP_A: u64 = 50;
    // (the new source's GOP and frame, its picture arriving at the switch,
    // low latency, the flow)
    let cases = [
        (50u64, PIC_90K, 3u64, false, "edge212-mid-gop-25"),
        (50, PIC_90K, 3, true, "edge212-mid-gop-25-ll"),
        (50, PIC_90K, 20, false, "edge212-mid-gop-25-1s2"),
        (100, 1_800, 30, false, "edge212-mid-gop-50"),
        (100, 1_800, 30, true, "edge212-mid-gop-50-ll"),
        (100, PIC_90K, 3, false, "edge212-mid-gop-25-4s"),
    ];
    for (gop_b, frame_b, phase, ll, flow) in cases {
        let mut out = Direct::on_flow(flow, Duration::from_secs(300)).await;
        if ll {
            out.config.low_latency = true;
            out.config.chunk_duration_ms = 500;
        }
        let mut n = 0;
        for i in 0..AT {
            while n * AAC_90K <= i * PIC_90K {
                out.frame_in(aac_frame(A, n, BASE + n * AAC_90K)).await;
                n += 1;
            }
            let key = i % GOP_A == 0;
            out.at(false, from(A, if key { cap_idr() } else { p() }), key, BASE + i * PIC_90K, None).await;
        }
        out.frame_in(DemuxedFrame::Discontinuity).await;
        // The new source's picture `phase` arrives at the switch, presenting
        // where the old source's next would have.
        let start = BASE + AT * PIC_90K;
        for k in phase..phase + 6 * gop_b {
            let pts_known = k % gop_b == 0;
            // Each IDR marked with its GOP's number.
            let nalus = if pts_known { from(0xC0 + (k / gop_b) as u8, cap_idr()) } else { from(B, p()) };
            let pts = if pts_known { start + (k - phase) * frame_b } else { 0 };
            out.frame_in(DemuxedFrame::H264 { nalus, pts, is_keyframe: pts_known, pts_known, dts: None }).await;
            out.clock += Duration::from_millis(frame_b / 90);
        }
        let segs = published_runs(&out.origin);
        let new: Vec<_> = segs.iter().filter(|seg| video_sources(seg).first().is_some_and(|m| m & 0xF0 == 0xC0)).collect();
        assert!(new.len() >= 4, "{flow}: {} segments of the new source", new.len());
        for seg in new {
            let video = &seg[&fmp4::VIDEO_TRACK_ID];
            let gop = u64::from(video_sources(seg)[0] - 0xC0);
            let each: Vec<u32> = video.samples.iter().map(|s| s.0).collect();
            assert_eq!(
                video.base as i64 - start as i64,
                ((gop * gop_b - phase) * frame_b) as i64,
                "{flow}: GOP {gop} on the source's clock: {each:?}"
            );
            assert!(each.iter().all(|d| u64::from(*d) == frame_b), "{flow}: GOP {gop}: {each:?}");
        }
    }
}

/// A video-only source at 50 fps stamping only its IDRs, 2 s or 1.2 s
/// apart, is published on its own clock: each segment a GOP, every picture
/// a frame. Each stamp was a step past the video's own window, which the
/// timeline closes a frame on with no other track beside it: every segment
/// behind an `#EXT-X-DISCONTINUITY`, 3 003 ticks on from the last, the
/// segments overlapping (playing at 0.6x) or stepping back.
#[tokio::test]
async fn a_video_only_source_stamping_only_its_idrs_is_published_on_its_clock() {
    const FRAME_50: u64 = 1_800;
    for (gop, flow) in [(100u64, "edge212-idr-stamps-2s"), (60, "edge212-idr-stamps-1s2")] {
        let mut out = Direct::on_flow(flow, Duration::from_secs(300)).await;
        out.state.audio_muxing = Some(false);
        for i in 0..8 * gop {
            if i % gop == 0 {
                out.frame_in(DemuxedFrame::H264 {
                    nalus: cap_idr(),
                    pts: BASE + i * FRAME_50,
                    is_keyframe: true,
                    pts_known: true,
                    dts: None,
                })
                .await;
            } else {
                out.frame_in(DemuxedFrame::H264 { nalus: p(), pts: 0, is_keyframe: false, pts_known: false, dts: None })
                    .await;
            }
            out.clock += Duration::from_millis(20);
        }
        let (listed, _) = rows(playlists(&out.origin).last().unwrap());
        assert_eq!(listed.len(), 7, "{flow}: {listed:?}");
        assert!(listed.iter().all(|row| !row.2), "{flow}: no discontinuity: {listed:?}");
        for (j, seg) in published(&out.origin).iter().enumerate() {
            assert_eq!(seg.base_dts, BASE + j as u64 * gop * FRAME_50, "{flow}: segment {j}");
            assert_eq!(seg.samples.len() as u64, gop, "{flow}: segment {j}");
            let each = durations(seg);
            assert!(each.iter().all(|d| u64::from(*d) == FRAME_50), "{flow}: segment {j}: {each:?}");
        }
    }
}

/// A video-only output — low latency, here — buffers no audio: no fragment
/// of it carries any, and it was held until shed, up to a minute of it
/// once the shed bound rose to the cap.
#[tokio::test]
async fn a_video_only_output_buffers_no_audio() {
    let mut out = Direct::on_flow("edge212-cap-video-only", Duration::from_secs(300)).await;
    out.config.low_latency = true;
    out.config.chunk_duration_ms = 500;
    let mut n = 0;
    for i in 0..750u64 {
        while n * AAC_90K <= i * PIC_90K {
            out.frame_in(aac_frame(A, n, BASE + n * AAC_90K)).await;
            n += 1;
        }
        let key = i % 25 == 0;
        out.at(false, if key { cap_idr() } else { p() }, key, BASE + i * PIC_90K, None).await;
    }
    assert_eq!(out.state.audio_muxing, Some(false));
    let audio = out.state.audio_seg.as_mut().expect("the audio track was seen");
    assert!(audio.take_pending_samples(u64::MAX).is_none(), "audio buffered for nothing");
    assert_eq!(out.state.last_audio_buffered_90k, None);
}

/// A source with no parameter sets at all is reported as that.
#[tokio::test]
async fn a_source_with_no_parameter_sets_is_reported_as_such() {
    let mut out = Direct::new().await;
    out.au(vec![SEI_RP.to_vec(), slice(Pic::I)]).await;
    out.run(PAST, |_| vec![slice(Pic::P)]).await;
    let raised = random_access_events(&mut out.rx);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].1["reason"], "no_parameter_sets");
    assert_eq!(raised[0].1["segment_open"], false);
}

/// A recovery point with a count of 0 is the random-access point the wait
/// is for: it ends one wait and starts the next, and a source joined
/// mid-GOP whose recovery points come a little under the threshold apart is
/// not reported. Its segment opens on the first. Judged by the IDR alone,
/// the wait would have run on through the recovery point and been reported.
#[tokio::test]
async fn a_recovery_point_ends_the_wait_unreported() {
    let mut out = Direct::new().await;
    out.run(SHORT, |_| p()).await;
    out.au(access_unit(Pic::I, SEI_RP)).await;
    assert!(out.segment_open());
    let base = out.state.video_seg.as_ref().unwrap().open_segment_base_pts_90k();
    assert_eq!(base, Some(BASE + SHORT as u64 * 3_600), "the segment opens on the recovery point");
    out.run(SHORT, |_| p()).await;
    let raised = random_access_events(&mut out.rx);
    assert!(raised.is_empty(), "{raised:?}");
}

/// An input that stops sending is not a source without random access. A
/// source joined mid-GOP that drops for fifteen seconds and comes back,
/// with no discontinuity to say so (an SRT caller reconnecting), brings its
/// recovery point within a second of video and is not reported. The wait
/// used to be wall time from its first access unit, gap and all.
#[tokio::test]
async fn a_gap_in_the_input_is_not_a_source_without_random_access() {
    let mut out = Direct::new().await;
    out.run(10, |_| p()).await;
    out.gap(Duration::from_secs(15));
    out.run(GOP as usize, |_| p()).await;
    out.au(access_unit(Pic::I, SEI_RP)).await;
    assert!(out.segment_open());
    // The same after a random-access point.
    out.run(10, |_| p()).await;
    out.gap(Duration::from_secs(15));
    out.run(GOP as usize, |_| p()).await;
    out.au(access_unit(Pic::I, SEI_RP)).await;
    let raised = random_access_events(&mut out.rx);
    assert!(raised.is_empty(), "{raised:?}");
}

/// The wait is timed by when each access unit arrived, read before the push
/// — which can wait on the origin: here the init's first upload, which an
/// origin takes a second and a half to answer. Read after it, the stall
/// counted as video with no random-access point in it.
#[tokio::test]
async fn an_origin_stall_is_not_counted_as_video() {
    let stall = Duration::from_millis(1_500);
    let mut out = Direct::on(stalling_origin(stall).await);
    // The init goes up as soon as the track exists, video only.
    out.state.audio_muxing = Some(false);
    out.au(p()).await;
    let started = std::time::Instant::now();
    // The first parameter sets: the track is built and the init published.
    out.au(vec![AUD.to_vec(), sky_sps(), sky_pps(), slice(Pic::P)]).await;
    assert!(started.elapsed() >= stall, "the push waited on the origin");
    assert!(
        out.origin.puts.lock().unwrap().iter().any(|(path, _)| path.ends_with("/init.mp4")),
        "the init was published",
    );
    let waited = out.state.random_access.waited();
    assert!(waited <= 2 * TICK, "one picture's wait, not the origin's: {waited:?}");
}

/// The parameter-set rule at a recovery point is an IDR's: one carrying a
/// changed SPS opens a new init generation there, cutting the open segment
/// at it, and one re-sending the same sets changes nothing.
#[tokio::test]
async fn a_recovery_point_with_new_parameter_sets_opens_a_generation_there() {
    let mut out = Direct::new().await;
    let rp = |tag: u8| vec![h264_sps(0, tag), h264_pps(0, 1), SEI_RP.to_vec(), slice(Pic::I)];
    for gop in 0..3 {
        out.au(rp(1)).await;
        out.run(24, |_| vec![slice(Pic::P)]).await;
        assert_eq!(out.state.video_seg.as_ref().unwrap().generation(), 0, "GOP {gop}");
    }
    let at = BASE + out.frame * 3_600;
    out.au(rp(2)).await;
    let seg = out.state.video_seg.as_ref().unwrap();
    assert_eq!(seg.generation(), 1, "a new generation at the recovery point");
    assert_eq!(seg.open_segment_base_pts_90k(), Some(at), "its segment opens there");
    assert!(seg.open_segment_first_of_generation());
}

// ── An input switch (edge#212) ──────────────────────────────────────────

/// The two sources of a switch, told apart by the last byte of each slice.
const A: u8 = 0xA1;
const B: u8 = 0xB3;

/// `nalus` marked as `source`'s: the last byte of its last NAL unit.
fn from(source: u8, mut nalus: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    if let Some(byte) = nalus.last_mut().and_then(|n| n.last_mut()) {
        *byte = source;
    }
    nalus
}

/// Which source a published sample came from.
fn source_of(nalus: &[Vec<u8>]) -> u8 {
    *nalus.last().and_then(|n| n.last()).expect("a slice")
}

/// Every video segment the origin holds, in order.
fn published(origin: &Origin) -> Vec<Fragment> {
    let segs: std::collections::BTreeMap<String, Bytes> = origin
        .puts
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.contains("/seg-") && path.ends_with(".m4s"))
        .cloned()
        .collect();
    segs.values().map(|seg| fragment(seg)).collect()
}

/// The source each sample of a segment came from.
fn sources(seg: &Fragment) -> Vec<u8> {
    seg.samples.iter().map(|(_, _, nalus)| source_of(nalus)).collect()
}

/// How long a segment runs.
fn duration(seg: &Fragment) -> u64 {
    seg.samples.iter().map(|(d, _, _)| u64::from(*d)).sum()
}

/// An HEVC access unit: the parameter sets of a real broadcast (770_H_8000_2)
/// ahead of a slice of `nal_type`, or the slice alone.
fn hevc_au(nal_type: u8, with_sets: bool) -> Vec<Vec<u8>> {
    let mut au = Vec::new();
    if with_sets {
        let (vps, sps, pps) = super::param_sets::tests::h770();
        au.extend([vps, sps]);
        au.extend(pps);
    }
    au.push(super::param_set_tests::hevc_slice(nal_type, 0));
    au
}

/// Source A, 25 fps from frame 0: a GOP from an IDR carrying its sets, then
/// the next IDR and ten pictures after it — the segment open at the switch,
/// frames 25 to 35.
async fn source_a(out: &mut Direct, hevc: bool) {
    let (idr, p) = if hevc {
        (hevc_au(19, true), hevc_au(1, false))
    } else {
        (vec![AUD.to_vec(), sky_sps(), sky_pps(), idr_slice()], p())
    };
    for i in 0..36 {
        let key = i % 25 == 0;
        let au = from(A, if key { idr.clone() } else { p.clone() });
        out.at(hevc, au, key, BASE + i * 3_600, None).await;
    }
}

/// An input switch to a source joined mid-GOP: nothing the new source sends
/// before its first random-access point is published, and the segment open
/// at the switch is cut there — eleven pictures, well short of its second —
/// although the new source's parameter sets are the old one's, so no new
/// init is published. The new source's pictures before its IDR used to go
/// into that segment, decoding against the old source's references, and the
/// IDR, short of the target, did not cut it.
#[tokio::test]
async fn an_input_switch_publishes_nothing_of_the_new_source_before_its_random_access_point() {
    let mut out = Direct::new().await;
    source_a(&mut out, false).await;
    out.frame_in(DemuxedFrame::Discontinuity).await;
    out.run(12, |_| from(B, p())).await;
    assert!(out.state.video_seg.as_ref().unwrap().awaiting_random_access());
    let idr = from(B, vec![AUD.to_vec(), sky_sps(), sky_pps(), idr_slice()]);
    out.idr(idr.clone()).await;
    out.run(24, |_| from(B, p())).await;
    out.idr(idr).await;

    let segs = published(&out.origin);
    assert_eq!(segs.len(), 3, "A's GOP, A's cut short, B's GOP");
    assert_eq!(sources(&segs[1]), [A; 11], "nothing of B's before its IDR");
    assert_eq!(duration(&segs[1]), 23 * 3_600, "the last picture runs to B's IDR");
    assert_eq!(segs[2].base_dts, segs[1].base_dts + duration(&segs[1]));
    assert_eq!(sources(&segs[2]), [B; 25]);
    assert_eq!(segs[2].first_flags, 0x0200_0000, "opens on B's IDR");
    let puts = out.origin.puts.lock().unwrap();
    assert!(!puts.iter().any(|(path, _)| path.contains("init-")), "no new generation");
}

/// The new source's first random-access point after a switch is an open-GOP
/// one — an H.264 intra picture with a recovery point, an HEVC CRA — and its
/// leading pictures, which reference the new source's pictures before it,
/// are not published; the GOP's other pictures are. Without a switch they
/// are (`an_idr_less_source_publishes_segments_from_its_recovery_points`).
#[tokio::test]
async fn leading_pictures_after_a_switch_are_not_published() {
    for hevc in [false, true] {
        let mut out = Direct::new().await;
        source_a(&mut out, hevc).await;
        out.frame_in(DemuxedFrame::Discontinuity).await;
        // An open GOP decoding from frame 36, M = 3: the random-access point
        // presenting two frames on and its two leading pictures, then P and
        // two B pictures at a time; the next random-access point at 30.
        let at = |i: i64| (BASE as i64 + (38 + i) * 3_600) as u64;
        for d in 0..=30i64 {
            let (au, key, pts) = match d {
                0 | 30 if hevc => (hevc_au(21, true), true, d + 2),
                0 | 30 => (access_unit(Pic::I, SEI_RP), false, d + 2),
                1 | 2 if hevc => (hevc_au(8, false), false, d - 1),
                _ if hevc => (hevc_au(1, false), false, if d % 3 == 0 { d + 2 } else { d - 1 }),
                _ if d % 3 == 0 => (access_unit(Pic::P, SEI_RP), false, d + 2),
                _ => (access_unit(Pic::B, SEI_RP), false, d - 1),
            };
            out.at(hevc, from(B, au), key, at(pts), Some(at(d - 2))).await;
        }
        let segs = published(&out.origin);
        assert_eq!(segs.len(), 3, "hevc {hevc}");
        assert_eq!(sources(&segs[1]), [A; 11], "hevc {hevc}");
        assert_eq!(sources(&segs[2]), [B; 28], "hevc {hevc}: the GOP but its two leading pictures");
        let first: Vec<i32> = segs[2].samples.iter().take(3).map(|(_, cto, _)| *cto).collect();
        assert_eq!(first, [4 * 3_600, 4 * 3_600, 3_600], "hevc {hevc}: the point, then P and B");
    }
}

/// An H.264 leading picture that is a reference picture — the middle B of a
/// B-pyramid ahead of an open-GOP recovery point — is dropped after a switch
/// like the others: it references the new source's pictures before the
/// switch, so published it would show the old source's, or nothing, in their
/// place. Its `frame_num` is then missing from the stream, the next
/// reference picture's one past the gap; a decoder fills it with a
/// "non-existing" frame (H.264 §8.2.5.2, which FFmpeg applies whatever
/// `gaps_in_frame_num_value_allowed_flag` says), as it does at the switch's
/// recovery point itself, whose `frame_num` follows nothing the old source
/// sent. No picture presenting at or after a recovery point of count 0
/// references a leading picture that does not decode, so nothing else is
/// decoded wrong for it.
#[tokio::test]
async fn a_reference_leading_picture_after_a_switch_is_dropped_too() {
    let mut out = Direct::new().await;
    source_a(&mut out, false).await;
    out.frame_in(DemuxedFrame::Discontinuity).await;
    let at = |i: i64| (BASE as i64 + (38 + i) * 3_600) as u64;
    let reference_b = || {
        let mut nal = slice(Pic::B);
        nal[0] = 0x21; // nal_ref_idc 1
        vec![AUD.to_vec(), nal]
    };
    for d in 0..=30i64 {
        let (au, pts) = match d {
            0 | 30 => (access_unit(Pic::I, SEI_RP), d + 2),
            1 => (reference_b(), d),
            2 => (access_unit(Pic::B, SEI_RP), d - 2),
            _ if d % 3 == 0 => (access_unit(Pic::P, SEI_RP), d + 2),
            _ => (access_unit(Pic::B, SEI_RP), d - 1),
        };
        out.at(false, from(B, au), false, at(pts), Some(at(d - 2))).await;
    }
    let segs = published(&out.origin);
    assert_eq!(segs.len(), 3);
    assert_eq!(sources(&segs[1]), [A; 11]);
    assert_eq!(sources(&segs[2]), [B; 28], "the GOP but its two leading pictures, the reference one too");
}

/// While the `video_encode` re-encoder waits after a switch, an H.264
/// gradual-refresh recovery point ends its wait as a random-access point
/// does: an intra-refresh encoder sends nothing else after its first IDR,
/// and waited on for a random-access point alone its video stopped for good.
/// Nothing else does, nor does any HEVC picture.
#[test]
fn a_gradual_refresh_point_ends_the_re_encoders_wait() {
    let au = |sei: &[u8], pic: Pic| vec![AUD.to_vec(), sei.to_vec(), slice(pic)];
    assert!(ends_reencode_wait(VideoCodec::H264, &au(SEI_RP, Pic::P)), "on a P picture");
    assert!(ends_reencode_wait(VideoCodec::H264, &au(SEI_GDR, Pic::I)), "a count above 0");
    assert!(!ends_reencode_wait(VideoCodec::H264, &p()), "no recovery point");
    assert!(!ends_reencode_wait(VideoCodec::H265, &au(SEI_RP, Pic::P)));
}

/// A random-access point whose parameter sets have not all arrived since the
/// switch does not end the wait — no decoder could start on it — and the
/// next one that brings them does.
#[tokio::test]
async fn a_random_access_point_without_its_parameter_sets_does_not_end_the_wait() {
    let mut out = Direct::new().await;
    source_a(&mut out, false).await;
    out.frame_in(DemuxedFrame::Discontinuity).await;
    out.idr(from(B, vec![AUD.to_vec(), idr_slice()])).await;
    out.run(11, |_| from(B, p())).await;
    assert!(out.state.video_seg.as_ref().unwrap().awaiting_random_access());
    let idr = from(B, vec![AUD.to_vec(), sky_sps(), sky_pps(), idr_slice()]);
    out.idr(idr.clone()).await;
    out.run(24, |_| from(B, p())).await;
    out.idr(idr).await;

    let segs = published(&out.origin);
    assert_eq!(segs.len(), 3);
    assert_eq!(sources(&segs[1]), [A; 11]);
    assert_eq!(duration(&segs[1]), 23 * 3_600, "cut at the IDR that brought its sets");
    assert_eq!(sources(&segs[2]), [B; 25]);
}

/// Parameter sets the new source sends ahead of its random-access point, in
/// an access unit the wait drops, still count: the random-access point after
/// them, carrying none, ends the wait.
#[tokio::test]
async fn parameter_sets_sent_ahead_of_the_random_access_point_end_the_wait_on_it() {
    let mut out = Direct::new().await;
    source_a(&mut out, false).await;
    out.frame_in(DemuxedFrame::Discontinuity).await;
    out.run(5, |_| from(B, p())).await;
    out.au(vec![AUD.to_vec(), sky_sps(), sky_pps()]).await;
    let idr = from(B, vec![AUD.to_vec(), idr_slice()]);
    out.idr(idr.clone()).await;
    out.run(24, |_| from(B, p())).await;
    out.idr(idr).await;

    let segs = published(&out.origin);
    assert_eq!(segs.len(), 3);
    assert_eq!(sources(&segs[1]), [A; 11]);
    assert_eq!(duration(&segs[1]), 17 * 3_600, "cut at the IDR after the sets");
    assert_eq!(sources(&segs[2]), [B; 25]);
}

// ── A random-access point stepping back (edge#212) ─────────────────────

/// No sample of `segs` runs less than a quarter of a frame, and each
/// segment starts where the one before it ended.
fn no_tick_samples(segs: &[Fragment]) {
    for (i, seg) in segs.iter().enumerate() {
        assert!(seg.samples.iter().all(|(d, _, _)| *d >= 900), "segment {i}: {:?}", durations(seg));
    }
    for w in segs.windows(2) {
        assert_eq!(w[1].base_dts, w[0].base_dts + duration(&w[0]));
    }
}

fn durations(seg: &Fragment) -> Vec<u32> {
    seg.samples.iter().map(|(d, _, _)| *d).collect()
}

/// `n` access units of `source`, 25 fps from frame `from_frame`, an IDR
/// carrying its sets every 25 from the first.
async fn gops(out: &mut Direct, source: u8, from_frame: u64, n: u64) {
    let idr = from(source, vec![AUD.to_vec(), sky_sps(), sky_pps(), idr_slice()]);
    for i in 0..n {
        let key = i % 25 == 0;
        let au = if key { idr.clone() } else { from(source, p()) };
        out.at(false, au, key, BASE + (from_frame + i) * 3_600, None).await;
    }
}

/// An input switch to a source whose video lead is shorter: its first IDR
/// presents six frames behind the old source's newest picture, within the
/// output timeline's own window, which keeps it where it is. The new source
/// wins: the old source's pictures from there on are not published, the
/// segment open at the switch ends at the IDR, and the new source runs from
/// it at its own times. The IDR and the pictures after it used to be held a
/// tick past the old source's last decode time until their own climbed past
/// it — six samples of one tick, the old source's last picture among them.
#[tokio::test]
async fn an_input_switch_stepping_back_publishes_the_new_source_from_its_random_access_point() {
    let mut out = Direct::new().await;
    source_a(&mut out, false).await;
    out.frame_in(DemuxedFrame::Discontinuity).await;
    gops(&mut out, B, 30, 51).await;

    let segs = published(&out.origin);
    assert_eq!(segs.len(), 4, "A's GOP, A's cut at B's IDR, B's two GOPs");
    assert_eq!(sources(&segs[1]), [A; 5], "A's frames 25 to 29");
    assert_eq!(durations(&segs[1]), [3_600; 5]);
    assert_eq!(segs[2].base_dts, segs[1].base_dts + 5 * 3_600, "B's IDR at its own time");
    assert_eq!(sources(&segs[2]), [B; 25]);
    assert_eq!(segs[2].first_flags, 0x0200_0000, "opens on B's IDR");
    no_tick_samples(&segs);
}

/// A switch whose first IDR steps back behind the open segment's first
/// picture: the overlap reaches the segment before it, which cannot be taken
/// back. The new source's video is not published until a random-access point
/// past the old source's newest picture, which the old one is held to, and
/// the segment is cut there.
#[tokio::test]
async fn an_input_switch_stepping_back_behind_the_open_segment_waits_for_a_point_past_it() {
    let mut out = Direct::new().await;
    source_a(&mut out, false).await;
    out.frame_in(DemuxedFrame::Discontinuity).await;
    gops(&mut out, B, 20, 51).await;

    let segs = published(&out.origin);
    assert_eq!(segs.len(), 3, "A's GOP, A's held to B's IDR at 45, B's GOP");
    assert_eq!(sources(&segs[1]), [A; 11]);
    assert_eq!(durations(&segs[1]).last(), Some(&(10 * 3_600)), "frame 35 held to 45");
    assert_eq!(segs[2].base_dts, segs[0].base_dts + 45 * 3_600, "B's IDR at its own time");
    assert_eq!(sources(&segs[2]), [B; 25]);
    no_tick_samples(&segs);
}

/// A splice with no stream discontinuity — a loop or an edit stepping back at
/// an IDR, within the output timeline's own window — is a seam too: the
/// pictures before it that the IDR overlaps are dropped, and the segment
/// runs on through it — the IDR five frames in, short of the target — to the
/// next, every sample a frame long.
#[tokio::test]
async fn a_splice_stepping_back_at_a_random_access_point_trims_the_outgoing_pictures() {
    let mut out = Direct::new().await;
    source_a(&mut out, false).await;
    gops(&mut out, B, 30, 26).await;

    let segs = published(&out.origin);
    assert_eq!(segs.len(), 2);
    let expected: Vec<u8> = [[A; 5].as_slice(), [B; 25].as_slice()].concat();
    assert_eq!(sources(&segs[1]), expected, "A's 25 to 29, then B's from 30");
    assert_eq!(durations(&segs[1]), [3_600; 30]);
    no_tick_samples(&segs);
}

/// A seam's wait drops the source's random-access points until one lies
/// past the media the seam left. They are the source's own, and the watch
/// counts them: a splice whose first point the wait drops, on a source whose
/// next comes a GOP later, is not reported as a source that has sent none.
/// Counted as missing, the outgoing source's GOP up to the seam and the new
/// one's after it made one wait, and `cmaf_no_random_access` said "the
/// source has sent no IDR".
#[tokio::test]
async fn a_random_access_point_a_seams_wait_drops_is_not_missing() {
    let mut out = Direct::new().await;
    let idr = |source| from(source, vec![AUD.to_vec(), sky_sps(), sky_pps(), idr_slice()]);
    // A's IDRs at 0 and 25, and pictures to 35, the last ten arriving 0.6 s
    // apart: 6 s since the point the segmenter took.
    for i in 0..36 {
        let key = i % 25 == 0;
        if i > 25 {
            out.gap(Duration::from_millis(560));
        }
        let au = if key { idr(A) } else { from(A, p()) };
        out.at(false, au, key, BASE + i * 3_600, None).await;
    }
    // A splice: B's IDR presents at frame 20, behind the open segment's
    // first picture, and the seam waits for a point past A's newest.
    out.at(false, idr(B), true, BASE + 20 * 3_600, None).await;
    assert!(out.state.video_seg.as_ref().unwrap().awaiting_past_a_seam());
    // B's pictures 0.2 s apart, and its next IDR, 5 s on: 11 s since A's.
    for i in 21..45 {
        out.gap(Duration::from_millis(160));
        out.at(false, from(B, p()), false, BASE + i * 3_600, None).await;
    }
    out.gap(Duration::from_millis(160));
    out.at(false, idr(B), true, BASE + 45 * 3_600, None).await;
    assert!(!out.state.video_seg.as_ref().unwrap().awaiting_random_access(), "past A's newest");
    assert_eq!(random_access_events(&mut out.rx), []);
}

/// A seam's wait on a source that sends no random-access point after the one
/// the wait dropped — an intra-refresh encoder restarted behind the open
/// segment's first picture, its only IDR the one the seam drops — ends on
/// its first gradual-refresh recovery point past the old source's newest
/// picture, appended to the open segment, which the old source's last
/// picture runs up to. Waited on for a random-access point alone, the new
/// source's video stopped there for good (here, until a later IDR).
#[tokio::test]
async fn a_seams_wait_ends_on_a_gradual_refresh_point_past_it() {
    let mut out = Direct::new().await;
    source_a(&mut out, false).await;
    let idr = || from(B, vec![AUD.to_vec(), sky_sps(), sky_pps(), idr_slice()]);
    out.at(false, idr(), true, BASE + 20 * 3_600, None).await;
    assert!(out.state.video_seg.as_ref().unwrap().awaiting_past_a_seam());
    // A recovery point every ten pictures: the first past A's newest, 35,
    // is at 40.
    for i in 21..60 {
        let au = if i % 10 == 0 {
            vec![AUD.to_vec(), SEI_GDR.to_vec(), slice(Pic::P)]
        } else {
            p()
        };
        out.at(false, from(B, au), false, BASE + i * 3_600, None).await;
    }
    out.at(false, idr(), true, BASE + 60 * 3_600, None).await;

    let segs = published(&out.origin);
    assert_eq!(segs.len(), 2);
    let expected: Vec<u8> = [[A; 11].as_slice(), [B; 20].as_slice()].concat();
    assert_eq!(sources(&segs[1]), expected, "A's 25 to 35, then B's from 40");
    let mut held = vec![3_600; 31];
    held[10] = 5 * 3_600;
    assert_eq!(durations(&segs[1]), held, "frame 35 held to 40");
    assert_eq!(random_access_events(&mut out.rx), []);
}

/// A random-access point a seam's wait drops does not end a wait the watch
/// has already reported: it starts no segment, and the source may send no
/// other. On a low-latency output of a source whose one IDR left its
/// segment open, reported, an encoder restart stepping back into a part
/// already published is held by the seam's wait; nothing is found until a
/// random-access point past it is taken. Counted as one taken, it raised
/// `cmaf_random_access_found` ("segments start from it") while the seam's
/// wait held every picture back, and turned reporting off for good.
#[tokio::test]
async fn a_point_a_seams_wait_drops_does_not_end_a_reported_wait() {
    let mut out = Direct::new().await;
    out.config.low_latency = true;
    out.config.chunk_duration_ms = 200;
    let idr = || from(A, vec![AUD.to_vec(), sky_sps(), sky_pps(), idr_slice()]);
    let n = PAST as u64;
    out.at(false, idr(), true, BASE, None).await;
    for i in 1..n {
        out.at(false, from(A, p()), false, BASE + i * 3_600, None).await;
    }
    let raised = random_access_events(&mut out.rx);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].0, "cmaf_no_random_access");
    assert_eq!(raised[0].1["segment_open"], true);
    // The encoder restarts ten pictures back, behind a published part.
    out.at(false, idr(), true, BASE + (n - 10) * 3_600, None).await;
    assert!(out.state.video_seg.as_ref().unwrap().awaiting_past_a_seam());
    for i in n - 9..n + 40 {
        out.at(false, from(A, p()), false, BASE + i * 3_600, None).await;
    }
    assert_eq!(random_access_events(&mut out.rx), [], "no segment started: nothing found");
    out.at(false, idr(), true, BASE + (n + 40) * 3_600, None).await;
    assert!(!out.state.video_seg.as_ref().unwrap().awaiting_random_access());
    let raised = random_access_events(&mut out.rx);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].0, "cmaf_random_access_found");
}

/// A seam's wait reported while it runs — the source's pictures arriving
/// slower than they present, so the wait's video counts past the threshold
/// before the seam's own limit on the source's decode time — says what ends
/// it: a random-access point past the media the seam left, an H.264
/// gradual-refresh recovery point past it, or any picture once the limit
/// has run since the seam. It said "until one arrives", a random-access
/// point alone, as of a switch's wait — which a switch's wait a seam met,
/// giving way to nothing else, still says.
#[tokio::test]
async fn a_seams_wait_reported_says_what_ends_it() {
    for switch in [false, true] {
        let mut out = Direct::new().await;
        out.config.low_latency = true;
        out.config.chunk_duration_ms = 200;
        let idr = |source| from(source, vec![AUD.to_vec(), sky_sps(), sky_pps(), idr_slice()]);
        out.at(false, idr(A), true, BASE, None).await;
        for i in 1..50 {
            out.at(false, from(A, p()), false, BASE + i * 3_600, None).await;
        }
        if switch {
            out.frame_in(DemuxedFrame::Discontinuity).await;
        }
        // The encoder restarts ten pictures back, behind a published part.
        out.at(false, idr(B), true, BASE + 40 * 3_600, None).await;
        let seg = out.state.video_seg.as_ref().unwrap();
        assert!(seg.awaiting_past_a_seam(), "switch {switch}");
        assert_eq!(seg.awaiting_past_a_seam_alone(), !switch);
        assert_eq!(random_access_events(&mut out.rx), []);
        for i in 41..60 {
            out.gap(Duration::from_millis(560));
            out.at(false, from(B, p()), false, BASE + i * 3_600, None).await;
        }
        assert!(out.state.video_seg.as_ref().unwrap().awaiting_past_a_seam());
        let raised = random_access_events(&mut out.rx);
        assert_eq!(raised.len(), 1, "switch {switch}: {raised:?}");
        let (code, details, message) = &raised[0];
        assert_eq!(code, "cmaf_no_random_access");
        assert_eq!(details["segment_open"], true);
        assert!(message.contains("the open segment cannot close"), "{message}");
        let gives_way = [
            "past the media a seam left",
            "gradual-refresh recovery point past it",
            "once 10 s of the source's video has run since the seam",
        ];
        for words in gives_way {
            assert_eq!(message.contains(words), !switch, "switch {switch}: {message}");
        }
        assert_eq!(message.contains("until one arrives"), switch, "switch {switch}: {message}");
    }
}

/// After an input switch, a source whose random-access points come without
/// the parameter sets a decoder starts from — the sets sent only at its
/// start, or out of band — has its points dropped by the switch's wait, and
/// the report says so: `no_parameter_sets`, counting them. It said the
/// source had sent no IDR.
#[tokio::test]
async fn random_access_points_without_their_sets_are_reported_as_such() {
    let mut out = Direct::new().await;
    out.idr(vec![AUD.to_vec(), sky_sps(), sky_pps(), idr_slice()]).await;
    out.run(GOP as usize, |_| p()).await;
    out.frame_in(DemuxedFrame::Discontinuity).await;
    for i in 0..PAST {
        if i % GOP as usize == 0 {
            out.idr(vec![AUD.to_vec(), idr_slice()]).await;
        } else {
            out.au(p()).await;
        }
    }
    assert!(out.state.video_seg.as_ref().unwrap().awaiting_random_access());
    let raised = random_access_events(&mut out.rx);
    assert_eq!(raised.len(), 1, "{raised:?}");
    let (code, details, message) = &raised[0];
    assert_eq!(code, "cmaf_no_random_access");
    assert_eq!(details["reason"], "no_parameter_sets");
    let (access_units, _) = counted(details);
    let points = access_units.div_ceil(GOP as usize);
    assert!(
        message.contains(&format!("its {points} random-access points came without the SPS / PPS")),
        "{message}"
    );
    assert!(!message.contains("has sent no IDR"), "{message}");
}

/// A change of parameter sets asked for at a random-access point the
/// segmenter then drops — a seam's gate here, the point stepping back behind
/// the open segment's first picture — waits for the next point, and takes
/// that point's sets, not the dropped one's: after a switch to a source with
/// other sets, a generation of the new source's; after a switch to a source
/// with the init's own sets, none; and on the same source's next point
/// bringing sets of its own, a generation of those. The dropped point's
/// track was applied at the next whatever it brought: the new source's first
/// GOP went out under another source's SPS and PPS, undecodable, until its
/// next random-access point opened yet another generation.
#[tokio::test]
async fn a_rotation_a_dropped_point_left_waiting_takes_the_next_points_sets() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Next {
        SwitchToOther,
        SwitchToTheInits,
        SameSourceChanged,
    }
    let idr_with = |tag: u8| vec![AUD.to_vec(), h264_sps(0, tag), h264_pps(0, tag), idr_slice()];
    for next in [Next::SwitchToOther, Next::SwitchToTheInits, Next::SameSourceChanged] {
        let mut out = Direct::new().await;
        out.config.segment_duration_secs = 2.0;
        for i in 0..60u64 {
            let key = i % 50 == 0;
            out.at(false, from(A, if key { sky_idr() } else { p() }), key, BASE + i * PIC_90K, None).await;
        }
        // Sets 0xB2 on a point half a second back, behind the open
        // segment's first picture (50): gated, its rotation left waiting.
        let back = BASE + 59 * PIC_90K - 45_000;
        out.at(false, from(A, idr_with(0xB2)), true, back, None).await;
        let seg = out.state.video_seg.as_ref().unwrap();
        assert!(seg.awaiting_random_access() && seg.rotation_pending(), "{next:?}");
        for i in 1..5u64 {
            out.at(false, from(A, p()), false, back + i * PIC_90K, None).await;
        }
        let (source, point) = match next {
            Next::SwitchToOther => (B, idr_with(0xC3)),
            Next::SwitchToTheInits => (B, sky_idr()),
            Next::SameSourceChanged => (A, idr_with(0xC3)),
        };
        if next != Next::SameSourceChanged {
            out.frame_in(DemuxedFrame::Discontinuity).await;
        }
        // The next point, well past what the gate left, and a GOP of it.
        let from_pts = BASE + 70 * PIC_90K;
        for k in 0..=50u64 {
            let key = k % 50 == 0;
            let au = if key { point.clone() } else { p() };
            out.at(false, from(source, au), key, from_pts + k * PIC_90K, None).await;
        }
        let seg = out.state.video_seg.as_ref().unwrap();
        assert!(!seg.rotation_pending(), "{next:?}");
        // The track every init of the generation is built from.
        let sps: Vec<Vec<u8>> = seg.track.param_sets.sps.iter().map(|s| s.nal.clone()).collect();
        let pps: Vec<Vec<u8>> = seg.track.param_sets.pps.iter().map(|s| s.nal.clone()).collect();
        if next == Next::SwitchToTheInits {
            assert_eq!(seg.generation(), 0, "{next:?}: no new generation");
            assert_eq!((sps, pps), (vec![sky_sps()], vec![sky_pps()]), "{next:?}");
        } else {
            assert_eq!(seg.generation(), 1, "{next:?}: one new generation");
            let want = (vec![h264_sps(0, 0xC3)], vec![h264_pps(0, 0xC3)]);
            assert_eq!((sps, pps), want, "{next:?}: the next point's sets, not the dropped one's");
        }
    }
}

// ── An input switch's audio, through the whole output (edge#212 items 1, 2) ──

/// One AAC frame at 48 kHz: 1024 samples, 1 920 ticks at 90 kHz.
const AAC_90K: u64 = 1_920;
/// One picture at 25 fps, 90 kHz; the same on the arrival clock of
/// [`switch_with_audio`].
const PIC_90K: u64 = 3_600;
/// How far behind its arrival source A stamps its audio: 300 ms more than
/// its picture, as a broadcast mux's audio leads by less than its video.
const A_AUDIO_BEHIND: u64 = 27_000;
/// A's first audio frame the output publishes: the first presenting at or
/// past its first picture, where the output's first segment starts its
/// audio (`AudioFloor`). The frames before it — the first buffered ahead
/// of that picture, the rest arriving after it — went into the first
/// fragment ahead of its video.
const A_FIRST_HEARD: u32 = A_AUDIO_BEHIND.div_ceil(AAC_90K) as u32;

/// An AAC frame of `source`'s, numbered `n`, presenting at `pts`; its body
/// names it, so a published track can be read back frame by frame.
fn aac_frame(source: u8, n: u64, pts: u64) -> DemuxedFrame {
    let mut data = vec![source];
    data.extend_from_slice(&(n as u32).to_be_bytes());
    data.extend([0x21; 8]);
    DemuxedFrame::Aac { data, pts, config: crate::engine::aac_config::AacConfig::new(1, 3, 2) }
}

/// A 90 kHz time in the 48 kHz audio track's ticks.
fn ts_48k(pts: u64) -> u64 {
    pts * 48_000 / 90_000
}

/// The IDR source A sends, carrying the capture's parameter sets.
fn sky_idr() -> Vec<Vec<u8>> {
    vec![AUD.to_vec(), sky_sps(), sky_pps(), idr_slice()]
}

/// What one track of a published segment holds: its base decode time and
/// each sample's duration and body.
struct Run {
    base: u64,
    samples: Vec<(u32, Vec<u8>)>,
}

/// The runs of a published segment by track id: a muxed fragment's video
/// and audio (`fmp4::build_muxed_segment`, every sample's flags in its
/// `trun`), or a video-only one's (`fmp4::build_media_segment`, a
/// first-sample flag) — a segment that took no audio falls back to that.
/// Both offset their data from the `moof`.
fn runs(seg: &[u8]) -> std::collections::BTreeMap<u32, Run> {
    let moof_at: usize = boxes(seg).iter().take_while(|(t, _)| t != b"moof").map(|(_, b)| 8 + b.len()).sum();
    let mut out = std::collections::BTreeMap::new();
    for (t, traf) in boxes(child(seg, b"moof")) {
        if &t != b"traf" {
            continue;
        }
        let track_id = u32_at(child(traf, b"tfhd"), 4);
        let base = u64::from_be_bytes(child(traf, b"tfdt")[4..12].try_into().unwrap());
        let trun = child(traf, b"trun");
        let flags = u32_at(trun, 0) & 0x00FF_FFFF;
        assert_eq!(flags & 0x0301, 0x0301, "data offset, durations and sizes");
        let count = u32_at(trun, 4) as usize;
        let mut data = moof_at + u32_at(trun, 8) as usize;
        let mut at = if flags & 0x0004 != 0 { 16 } else { 12 };
        let mut samples = Vec::new();
        for _ in 0..count {
            let (duration, size) = (u32_at(trun, at), u32_at(trun, at + 4) as usize);
            at += 8 + if flags & 0x0400 != 0 { 4 } else { 0 } + if flags & 0x0800 != 0 { 4 } else { 0 };
            samples.push((duration, seg[data..data + size].to_vec()));
            data += size;
        }
        out.insert(track_id, Run { base, samples });
    }
    out
}

/// Every segment the origin holds, in order, as [`runs`].
fn published_runs(origin: &Origin) -> Vec<std::collections::BTreeMap<u32, Run>> {
    let segs: std::collections::BTreeMap<String, Bytes> = origin
        .puts
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.contains("/seg-") && path.ends_with(".m4s"))
        .cloned()
        .collect();
    segs.values().map(|seg| runs(seg)).collect()
}

/// A segment's audio frames: each one's decode time (48 kHz ticks), stated
/// duration, source and number ([`aac_frame`]). None for a segment that
/// took no audio.
fn audio_frames(seg: &std::collections::BTreeMap<u32, Run>) -> Vec<(u64, u32, u8, u32)> {
    let Some(run) = seg.get(&fmp4::AUDIO_TRACK_ID) else {
        return Vec::new();
    };
    let mut dts = run.base;
    run.samples
        .iter()
        .map(|(duration, body)| {
            let frame = (dts, *duration, body[0], u32::from_be_bytes(body[1..5].try_into().unwrap()));
            dts += u64::from(*duration);
            frame
        })
        .collect()
}

/// A segment's pictures: the source each came from ([`from`]).
fn video_sources(seg: &std::collections::BTreeMap<u32, Run>) -> Vec<u8> {
    seg[&fmp4::VIDEO_TRACK_ID]
        .samples
        .iter()
        .map(|(_, body)| {
            let mut last = 0;
            let mut off = 0;
            while off + 4 <= body.len() {
                let len = u32_at(body, off) as usize;
                last = body[off + 3 + len];
                off += 4 + len;
            }
            last
        })
        .collect()
}

/// Source A, then after a stream discontinuity source B, handed to the
/// output as its loop hands them on, in the order they arrive on one clock
/// (90 kHz from 0), on segments of `segment_secs`.
///
/// One picture every [`PIC_90K`] of it, presenting from [`BASE`] on: A's
/// first `a_pics` — an IDR carrying the capture's sets every 50, a P
/// picture otherwise — then B's `b_pics`, `b_video(k)` giving B's `k`th and
/// whether it is a key picture. A's audio arrives from 0, a frame every
/// [`AAC_90K`], stamped [`A_AUDIO_BEHIND`] behind its arrival, up to the
/// switch, which comes after A's last picture; B's, when `b_audio` is
/// `Some((after, behind))`, from `after` pictures after the switch, stamped
/// `behind` behind its arrival, up to B's last picture.
///
/// Returns where A's audio was at the switch, where B's begins, and how many
/// frames of B's audio were sent.
async fn switch_with_audio(
    out: &mut Direct,
    segment_secs: f64,
    a_pics: u64,
    b_pics: u64,
    b_audio: Option<(u64, u64)>,
    b_video: impl Fn(u64) -> (Vec<Vec<u8>>, bool),
) -> (u64, Option<u64>, u64) {
    out.config.segment_duration_secs = segment_secs;
    let mut a_n = 0;
    let mut at = 0;
    for i in 0..a_pics {
        while a_n * AAC_90K <= i * PIC_90K {
            at = BASE + a_n * AAC_90K - A_AUDIO_BEHIND;
            out.frame_in(aac_frame(A, a_n, at)).await;
            a_n += 1;
        }
        let key = i % 50 == 0;
        out.at(false, from(A, if key { sky_idr() } else { p() }), key, BASE + i * PIC_90K, None).await;
    }
    out.frame_in(DemuxedFrame::Discontinuity).await;
    let b_audio = b_audio.map(|(after, behind)| ((a_pics + after) * PIC_90K, behind));
    let mut b_n = 0;
    for k in 0..b_pics {
        let i = a_pics + k;
        if let Some((from_clock, behind)) = b_audio {
            while from_clock + b_n * AAC_90K <= i * PIC_90K {
                out.frame_in(aac_frame(B, b_n, BASE + from_clock + b_n * AAC_90K - behind)).await;
                b_n += 1;
            }
        }
        let (au, key) = b_video(k);
        out.at(false, from(B, au), key, BASE + i * PIC_90K, None).await;
    }
    (at, b_audio.map(|(from_clock, behind)| BASE + from_clock - behind), b_n)
}

/// edge#212 items 1 and 2 together, through the whole output. The new
/// source's first random-access point comes before its first audio, and
/// passthrough cuts the segment there (item 1); its picture leads its
/// audio by more than the old source's did, so that boundary lies past the
/// old source's whole unpublished audio tail. The fragment stops short of
/// the second behind where the audio was at the switch, so the new
/// source's audio, stamped 400 ms further behind its picture than the old
/// source's and landing a quarter second behind the old source's last frame
/// (item 2), goes in at its own times from its first frame and the old tail
/// from there is trimmed. Taken whole, the fragment published that tail,
/// and over a quarter second of the new source's head was dropped behind
/// it — joined at the published end.
///
/// And where the new source's first audio frames land behind audio already
/// published — the switch soon after a segment closed — and the cut comes
/// between them and the first that can follow: they are dropped, and the
/// fragment still leaves the old audio unpublished, so the new source joins
/// at the published end as before the switch, not at the end of the old
/// tail the cut would have published. Its frames dropped behind the
/// published end used to end the fragment's wait.
#[tokio::test]
async fn a_switch_cut_before_the_new_audio_publishes_it_at_its_own_times() {
    for behind_published in [false, true] {
        let mut out = Direct::new().await;
        let case = if behind_published { "behind the published end" } else { "behind the old tail" };
        // Switched 40 pictures into A's second segment, B's IDR first and
        // its audio two pictures on, stamped 700 ms behind its arrival; or
        // switched 20 pictures in, two of B's pictures before its IDR, and
        // its audio at once, its first 9 frames behind the published end.
        let (a_pics, b_audio, rap) =
            if behind_published { (70, (0, 114_180), 2) } else { (90, (2, 63_000), 0) };
        let (at, head, sent) = switch_with_audio(&mut out, 2.0, a_pics, rap + 101, Some(b_audio), |k| {
            if k >= rap && (k - rap) % 50 == 0 { (sky_idr(), true) } else { (p(), false) }
        })
        .await;
        let head = head.unwrap();

        let segs = published_runs(&out.origin);
        assert_eq!(segs.len(), 4, "{case}: A's GOP, A's cut at B's IDR, two of B's");
        assert!(video_sources(&segs[1]).iter().all(|&s| s == A), "{case}: nothing of B's before its IDR");
        assert!(video_sources(&segs[2]).iter().all(|&s| s == B));
        // What the switch segment published: short of the second behind
        // where the audio was at the switch.
        let hold = ts_48k(at - 90_000);
        let switch_audio = audio_frames(&segs[1]);
        if behind_published {
            assert_eq!(switch_audio, [], "{case}: that second began in what was published");
        } else {
            let end = switch_audio.last().map(|f| f.0 + u64::from(f.1)).unwrap();
            assert!(end <= hold && end + 1_024 > hold, "{case}: held from the frame the second begins in");
        }
        // B joins where it can follow what was published before the switch:
        // at its first frame, or the first past that published end.
        let published_end = audio_frames(&segs[0]).last().map(|f| f.0 + u64::from(f.1)).unwrap();
        let joined = (0..sent).find(|&k| ts_48k(head + k * AAC_90K) >= published_end).unwrap();
        assert_eq!(joined > 0, behind_published, "{case}");
        let join_at = head + joined * AAC_90K;

        let track: Vec<_> = segs.iter().flat_map(audio_frames).collect();
        let kept_a = (0..).take_while(|&n| BASE + n * AAC_90K - A_AUDIO_BEHIND < join_at).count() as u32;
        let want: Vec<(u8, u32)> = (A_FIRST_HEARD..kept_a)
            .map(|n| (A, n))
            .chain((joined as u32..sent as u32).map(|k| (B, k)))
            .collect();
        let got: Vec<(u8, u32)> = track.iter().map(|f| (f.2, f.3)).collect();
        assert_eq!(got, want, "{case}: A's audio up to B's, then B's from where it joins, each once");
        for f in track.iter().filter(|f| f.2 == B) {
            assert_eq!(f.0, ts_48k(head + u64::from(f.3) * AAC_90K), "{case}: B's frame {} at its own time", f.3);
        }
        for w in track.windows(2) {
            assert_eq!(w[0].0 + u64::from(w[0].1), w[1].0, "{case}: no gap and no overlap");
        }
        let junction = track[(kept_a - A_FIRST_HEARD) as usize - 1];
        assert!(junction.1 > 0 && junction.1 <= 1_024, "{case}: A's last frame stated up to B's: {junction:?}");
        // Settled, a fragment carries all the audio buffered for it: B's
        // segment ends on the last of B's frames to arrive before it closed.
        let closed = (a_pics + rap + 50) * PIC_90K;
        let before = (0..sent).take_while(|&k| (a_pics + b_audio.0) * PIC_90K + k * AAC_90K <= closed).count();
        assert_eq!(audio_frames(&segs[2]).last().map(|f| (f.2, f.3)), Some((B, before as u32 - 1)), "{case}");
    }
}

/// The fragment's wait for the new source's audio is bounded on the new
/// source's own video: a switch to a source sending none holds the old
/// source's last second of audio unpublished in every segment closed less
/// than a second into the new source's video — the one its first
/// random-access point closes, and one closed 0.52 s or 0.96 s in — and
/// publishes it, whole and once, in the first closed past that second,
/// 1.04 s or 1.48 s in. A wait until the new audio came held the old tail
/// for good, until shed; on an arrival clock it ended wherever the host had
/// got to.
///
/// Not across a generation break: where the new source's random-access
/// point 0.52 s on brings other parameter sets, the segment it closes is
/// the old generation's last, and the next opens a new init behind an
/// `#EXT-X-DISCONTINUITY`, where a player starts its timeline again. That
/// segment carries the old tail to its end; held into the next, it led that
/// segment's first picture by a second and more.
#[tokio::test]
async fn a_switch_to_a_source_without_audio_holds_the_old_tail_for_a_second_of_its_video() {
    use super::param_sets::tests::{h264_pps, h264_sps};
    // On half-second segments, B's random-access points after its first
    // each close one, `close[0]` and `close[1]` pictures into its video;
    // with `new_sets`, the first of them brings other parameter sets. In one
    // generation, the two cases pin the second from both sides: a segment
    // closed 0.96 s in is still held, and one closed 1.04 s in is not.
    for (case, close, new_sets) in [
        ("one generation, held 0.96 s", [24u64, 37], false),
        ("one generation, released 1.04 s", [13, 26], false),
        ("a new generation 0.52 s on", [13, 26], true),
    ] {
        let mut out = Direct::new().await;
        let (at, _, _) = switch_with_audio(&mut out, 0.5, 90, close[1] + 1, None, |k| {
            if k == close[0] && new_sets {
                (vec![AUD.to_vec(), h264_sps(0, 0xB2), h264_pps(0, 0xB2), idr_slice()], true)
            } else if k == 0 || close.contains(&k) {
                (sky_idr(), true)
            } else {
                (p(), false)
            }
        })
        .await;
        let segs = published_runs(&out.origin);
        assert_eq!(segs.len(), 4, "{case}: A's GOP, A's cut at B's IDR, B's two cuts");
        assert_eq!(video_sources(&segs[2]).len() as u64, close[0], "{case}");
        assert_eq!(video_sources(&segs[3]).len() as u64, close[1] - close[0], "{case}");
        assert_eq!(out.state.video_seg.as_ref().unwrap().generation(), if new_sets { 2 } else { 0 }, "{case}");
        let hold = ts_48k(at - 90_000);
        let end = |frames: &[(u64, u32, u8, u32)]| frames.last().map(|f| f.0 + u64::from(f.1));
        let switch_audio = audio_frames(&segs[1]);
        assert!(end(&switch_audio).is_some_and(|e| e <= hold && e + 1_024 > hold), "{case}: held at the switch's cut");
        let a_last = Some((A, ts_48k(at)));
        let last = |seg: &std::collections::BTreeMap<u32, Run>| audio_frames(seg).last().map(|f| (f.2, f.0));
        if new_sets {
            assert_eq!(last(&segs[2]), a_last, "{case}: released to A's last frame where the generation ends");
            assert_eq!(audio_frames(&segs[3]), [], "{case}: none of it in the new generation");
        } else {
            let secs = |k: u64| (k * PIC_90K) as f64 / 90_000.0;
            assert_eq!(audio_frames(&segs[2]), [], "{case}: still held {} s into B's video", secs(close[0]));
            assert_eq!(last(&segs[3]), a_last, "{case}: released {} s in, to A's last frame", secs(close[1]));
        }

        let track: Vec<_> = segs.iter().flat_map(audio_frames).collect();
        let got: Vec<u32> = track.iter().map(|f| f.3).collect();
        let sent = (at + A_AUDIO_BEHIND - BASE) / AAC_90K + 1;
        assert_eq!(
            got,
            (A_FIRST_HEARD..sent as u32).collect::<Vec<_>>(),
            "{case}: all of A's audio from its first picture, each frame once",
        );
        for w in track.windows(2) {
            assert_eq!(w[0].0 + u64::from(w[0].1), w[1].0, "{case}: no gap and no overlap");
        }
    }
}

/// A switch whose new source brings other parameter sets: its first
/// random-access point, which passthrough cuts the segment at, opens a new
/// init generation, and the next segment goes out behind an
/// `#EXT-X-DISCONTINUITY` and a new `#EXT-X-MAP`. Its picture comes before
/// its audio, stamped 700 ms behind its arrival. The old generation's last
/// segment carries the old source's audio to its end, and the new
/// generation holds none of it: the new source's frames behind what that
/// published are dropped, and it joins past the old source's last frame at
/// its own times. Held short of the second behind the switch, as a
/// segment in one generation is, the old tail went out in the new
/// generation's first segment — 0.74 s of it, 1.36 s ahead of that
/// segment's first picture — and the old generation's last segment's audio
/// ended that much before its video: a player starting its timeline again
/// at the discontinuity, on the new segment's earliest decode time, found a
/// hole either side.
#[tokio::test]
async fn a_switch_opening_a_generation_keeps_the_old_audio_in_the_old_one() {
    use super::param_sets::tests::{h264_pps, h264_sps};
    let mut out = Direct::new().await;
    let b_idr = || vec![AUD.to_vec(), h264_sps(0, 0xB2), h264_pps(0, 0xB2), idr_slice()];
    let (at, head, sent) = switch_with_audio(&mut out, 2.0, 90, 101, Some((2, 63_000)), |k| {
        if k % 50 == 0 { (b_idr(), true) } else { (p(), false) }
    })
    .await;
    let head = head.unwrap();
    let segs = published_runs(&out.origin);
    assert_eq!(segs.len(), 4, "A's GOP, A's cut at B's IDR, two of B's");
    assert!(video_sources(&segs[1]).iter().all(|&s| s == A));
    assert!(video_sources(&segs[2]).iter().all(|&s| s == B));
    let playlist = {
        let puts = out.origin.puts.lock().unwrap();
        let (_, body) = puts.iter().rev().find(|(path, _)| path.ends_with(".m3u8")).expect("a playlist");
        String::from_utf8_lossy(body).into_owned()
    };
    let between = &playlist[playlist.find("seg-00001.m4s").unwrap()..playlist.find("seg-00002.m4s").unwrap()];
    assert!(between.contains("#EXT-X-DISCONTINUITY") && between.contains("init-1.mp4"), "{playlist}");

    // The old generation's last segment: A's audio to its last frame.
    let switch_audio = audio_frames(&segs[1]);
    assert_eq!(switch_audio.last().map(|f| (f.2, f.0)), Some((A, ts_48k(at))), "A's audio whole in its generation");
    let new_generation: Vec<_> = segs[2..].iter().flat_map(audio_frames).collect();
    assert!(new_generation.iter().all(|f| f.2 == B), "none of A's audio in the new generation");

    // B from its first frame past A's last, at its own times, each once.
    let joined = (0..sent).find(|&k| head + k * AAC_90K > at).unwrap();
    assert!(joined > 0, "B's head behind A's last frame");
    let got: Vec<u32> = new_generation.iter().map(|f| f.3).collect();
    assert_eq!(got, (joined as u32..got.len() as u32 + joined as u32).collect::<Vec<_>>());
    for f in &new_generation {
        assert_eq!(f.0, ts_48k(head + u64::from(f.3) * AAC_90K), "B's frame {} at its own time", f.3);
    }
    let track: Vec<_> = segs.iter().flat_map(audio_frames).collect();
    let a_sent = (at + A_AUDIO_BEHIND - BASE) / AAC_90K + 1;
    assert_eq!(
        track.iter().filter(|f| f.2 == A).map(|f| f.3).collect::<Vec<_>>(),
        (A_FIRST_HEARD..a_sent as u32).collect::<Vec<_>>(),
        "all of A's audio from its first picture, each frame once",
    );
    assert!(track.windows(2).all(|w| w[1].0 > w[0].0), "decode times move forward");
}
