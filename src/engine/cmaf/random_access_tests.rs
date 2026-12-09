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
}

async fn serve(State(origin): State<Arc<Origin>>, method: Method, uri: Uri, body: Bytes) -> StatusCode {
    if method != Method::PUT {
        return StatusCode::NOT_FOUND;
    }
    if uri.path().ends_with("/init.mp4") {
        tokio::time::sleep(origin.init_stall).await;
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = Arc::new(Origin { init_stall, ..Origin::default() });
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
            origin,
            _server: server,
        }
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
            "edge212-direct",
            0,
        )
        .await;
    }

    fn segment_open(&self) -> bool {
        self.state.video_seg.as_ref().is_some_and(|s| s.open_segment_base_dts_90k().is_some())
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
    // old source's pictures, waits for a random-access point to close.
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
    assert!(!message.contains("nothing is published"), "{message}");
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
/// and nothing after it can close it — in standard mode nothing is
/// published past the init, as before edge#212 — and that is reported. The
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
    assert!(message.contains("the open segment cannot close"), "{message}");
    assert!(
        !out.origin.puts.lock().unwrap().iter().any(|(path, _)| path.ends_with(".m4s")),
        "no segment closed",
    );
    // Once a wait: twenty seconds more is not reported again.
    out.run(500, |_| gdr()).await;
    assert!(random_access_events(&mut out.rx).is_empty());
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
