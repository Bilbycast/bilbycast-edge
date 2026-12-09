// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The passthrough track and the parameter sets it carries, driven the way
//! `handle_video` drives them: each access unit through
//! [`passthrough_track_ready`] and then the segmenter, one at a time, in
//! decode order (bilbycast-edge#204).
//!
//! The slices here carry real slice headers as far as the PPS they name —
//! `first_mb_in_slice` / `slice_type` / `pic_parameter_set_id` for H.264,
//! `first_slice_segment_in_pic_flag` / `no_output_of_prior_pics_flag` /
//! `slice_pic_parameter_set_id` for HEVC — so a test can read back, from what
//! was published, which PPS each sample needs and whether the init it decodes
//! against holds it.

use super::codecs::BitReader;
use super::param_sets::tests::{Bits, h264_pps, h264_sps, h770, hevc_pps, hevc_sps, hevc_vps};
use super::param_sets::{ParamSet, ParamSets};
use super::*;

fn config() -> CmafOutputConfig {
    serde_json::from_value(serde_json::json!({
        "id": "o",
        "name": "o",
        "ingest_url": "https://origin.invalid/live",
        "segment_duration_secs": 1.0,
    }))
    .unwrap()
}

/// 25 fps.
const FRAME_90K: u64 = 3_600;

fn h264_slice(idr: bool, pps_id: u32) -> Vec<u8> {
    let (header, slice_type) = if idr { (0x65, 7) } else { (0x41, 5) };
    Bits::new(&[header]).ue(0).ue(slice_type).ue(pps_id).put(0x5A, 8).done()
}

pub(super) fn hevc_slice(nal_type: u8, pps_id: u32) -> Vec<u8> {
    let mut b = Bits::new(&[nal_type << 1, 0x01]);
    b.put(1, 1); // first_slice_segment_in_pic_flag
    if (16..=23).contains(&nal_type) {
        b.put(0, 1); // no_output_of_prior_pics_flag
    }
    b.ue(pps_id).put(0x5A, 8).done()
}

/// The PPS a slice names, read from its header; `None` for anything else.
fn slice_pps(codec: VideoCodec, nal: &[u8]) -> Option<u32> {
    match codec {
        VideoCodec::H264 => {
            if !matches!(nal[0] & 0x1F, 1 | 5) {
                return None;
            }
            let mut r = BitReader::new(&nal[1..]);
            r.ue()?;
            r.ue()?;
            r.ue()
        }
        VideoCodec::H265 => {
            let t = (nal[0] >> 1) & 0x3F;
            if t > 21 {
                return None;
            }
            let mut r = BitReader::new(&nal[2..]);
            r.bit()?;
            if (16..=23).contains(&t) {
                r.bit()?;
            }
            r.ue()
        }
    }
}

/// The PPS ids a track's init carries — read back from the `avcC` / `hvcC`
/// that `build_init_segment` writes, not from the track's own list.
fn init_pps_ids(track: &VideoTrack) -> Vec<u32> {
    let init = fmp4::build_init_segment(track, None);
    let (fourcc, codec) = match track.codec {
        VideoCodec::H264 => (b"avcC", VideoCodec::H264),
        VideoCodec::H265 => (b"hvcC", VideoCodec::H265),
    };
    let pos = init.windows(4).position(|w| w == fourcc).expect("config record");
    let size = u32::from_be_bytes(init[pos - 4..pos].try_into().unwrap()) as usize;
    let body = &init[pos + 4..pos - 4 + size];
    let read = |at: &mut usize| {
        let len = u16::from_be_bytes([body[*at], body[*at + 1]]) as usize;
        let nal = body[*at + 2..*at + 2 + len].to_vec();
        *at += 2 + len;
        nal
    };
    let mut pps = Vec::new();
    match codec {
        VideoCodec::H264 => {
            let mut at = 6;
            for _ in 0..(body[5] & 0x1F) {
                read(&mut at);
            }
            let n = body[at];
            at += 1;
            for _ in 0..n {
                pps.push(read(&mut at));
            }
        }
        VideoCodec::H265 => {
            let mut at = 23;
            for _ in 0..body[22] {
                let nal_type = body[at] & 0x3F;
                let n = u16::from_be_bytes([body[at + 1], body[at + 2]]);
                at += 3;
                for _ in 0..n {
                    let nal = read(&mut at);
                    if nal_type == 34 {
                        pps.push(nal);
                    }
                }
            }
        }
    }
    let skip = if codec == VideoCodec::H264 { 1 } else { 2 };
    pps.iter().map(|n| BitReader::new(&n[skip..]).ue().unwrap()).collect()
}

/// What a run of access units left behind.
#[derive(Default)]
struct Run {
    /// Every closed segment: its generation and the PPS each sample names.
    segments: Vec<(u32, Vec<u32>)>,
    /// The PPS ids of each generation's init, read back from the init the
    /// track writes as the generation begins.
    inits: Vec<(u32, Vec<u32>)>,
}

/// One output, fed access units `(nalus, is_keyframe)` at 25 fps.
struct Out {
    state: CmafState,
    config: CmafOutputConfig,
    codec: VideoCodec,
    frame: u64,
    run: Run,
}

impl Out {
    fn new(codec: VideoCodec) -> Self {
        Self { state: CmafState::new(), config: config(), codec, frame: 0, run: Run::default() }
    }

    fn feed(&mut self, nalus: Vec<Vec<u8>>, is_keyframe: bool) {
        let pts = 900_000 + self.frame * FRAME_90K;
        self.frame += 1;
        let Some(is_keyframe) =
            passthrough_track_ready(&mut self.state, self.codec, &nalus, is_keyframe, &self.config)
        else {
            return;
        };
        let seg = self.state.video_seg.as_mut().unwrap();
        let before = seg.generation();
        let out = seg.push(&nalus, Some(pts), 0, is_keyframe);
        if let (Some(done), Some((_, _, samples))) =
            (out.completed_video, out.completed_video_samples)
        {
            let names: Vec<u32> = samples
                .iter()
                .flat_map(|s| length_prefixed(&s.data))
                .filter_map(|n| slice_pps(self.codec, &n))
                .collect();
            self.run.segments.push((done.generation, names));
        }
        let seg = self.state.video_seg.as_ref().unwrap();
        if self.run.inits.is_empty() || seg.generation() != before {
            self.run.inits.push((seg.generation(), init_pps_ids(&seg.track)));
        }
    }

    fn generation(&self) -> u32 {
        self.state.video_seg.as_ref().map_or(0, VideoSegmenter::generation)
    }

    fn track(&self) -> &VideoTrack {
        &self.state.video_seg.as_ref().unwrap().track
    }

    /// Every slice of every closed segment that names a PPS its generation's
    /// init lacks: (segment index, generation, PPS id), in order.
    fn undecodable(&self) -> Vec<(usize, u32, u32)> {
        let mut bad = Vec::new();
        for (i, (generation, names)) in self.run.segments.iter().enumerate() {
            let init = &self.run.inits.iter().rev().find(|(g, _)| g == generation).unwrap().1;
            bad.extend(names.iter().filter(|id| !init.contains(id)).map(|&id| (i, *generation, id)));
        }
        bad
    }

    /// Every sample of every closed segment names a PPS its generation's
    /// init carries.
    fn assert_every_sample_decodable(&self) {
        assert!(!self.run.segments.is_empty(), "nothing closed");
        let bad = self.undecodable();
        assert!(bad.is_empty(), "slices naming a PPS their init lacks (segment, generation, PPS): {bad:?}");
    }
}

fn length_prefixed(data: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 4 <= data.len() {
        let len = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        out.push(data[at + 4..at + 4 + len].to_vec());
        at += 4 + len;
    }
    out
}

/// The reported capture, as it is: every IRAP carries VPS0, SPS0, PPS0, PPS1,
/// PPS2 in that order (real bytes from 770_H_8000_2.ts), and its slices name
/// PPS0 and PPS1, never PPS2. The init used to carry PPS2 alone — the last
/// one in — and every frame failed with "PPS id out of range".
#[test]
fn a_multi_pps_hevc_source_builds_one_init_carrying_every_pps() {
    let (vps, sps, pps) = h770();
    let mut out = Out::new(VideoCodec::H265);
    for gop in 0..5 {
        for i in 0..25u32 {
            if i == 0 {
                let mut au = vec![vps.clone(), sps.clone()];
                au.extend(pps.iter().cloned());
                au.push(hevc_slice(19, 0));
                out.feed(au, true);
            } else {
                out.feed(vec![hevc_slice(1, (i + gop) % 2)], false);
            }
        }
    }
    let mut last = vec![vps.clone(), sps.clone()];
    last.extend(pps.iter().cloned());
    last.push(hevc_slice(19, 0));
    out.feed(last, true);
    assert_eq!(init_pps_ids(out.track()), vec![0, 1, 2]);
    let carried: Vec<&Vec<u8>> = out.track().param_sets.pps.iter().map(|p| &p.nal).collect();
    assert_eq!(carried, pps.iter().collect::<Vec<_>>());
    assert_eq!(out.generation(), 0, "a source that never changes never rotates");
    assert_eq!(out.run.segments.len(), 5);
    let named: std::collections::BTreeSet<u32> =
        out.run.segments.iter().flat_map(|(_, n)| n.iter().copied()).collect();
    assert_eq!(named, [0, 1].into(), "fixture: the slices name PPS0 and PPS1");
    out.assert_every_sample_decodable();
    assert_eq!(out.track().height, 544, "dimensions from the SPS");
}

/// The same access units through the real path in front of it: muxed to TS
/// and demuxed, as the output receives them, several frames to a `demux`
/// call. On the code before this fix the init carried one PPS — PPS2, the
/// last at each IRAP and the one no slice names (a check written against
/// 95f1e75 failed exactly so).
#[test]
fn the_770h_access_units_through_the_demuxer() {
    use crate::engine::rtmp::ts_mux::TsMuxer;
    let (vps, sps, pps) = h770();
    let mut mux = TsMuxer::new();
    mux.set_video_stream_type(0x24);
    let mut demuxer = TsDemuxer::new(None);
    let mut out = Out::new(VideoCodec::H265);
    let mut batch = Vec::new();
    for frame in 0..60u64 {
        let key = frame % 25 == 0;
        let nals = if key {
            let mut au = vec![vps.clone(), sps.clone()];
            au.extend(pps.iter().cloned());
            au.push(hevc_slice(19, 0));
            au
        } else {
            vec![hevc_slice(1, (frame % 2) as u32)]
        };
        let mut annex_b = Vec::new();
        for n in &nals {
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(n);
        }
        let pts = 900_000 + frame * FRAME_90K;
        batch.extend(mux.mux_video(&annex_b, pts, pts, key).iter().flat_map(|p| p.iter().copied()));
        // Three frames to a datagram, so a batch holds more than one IRAP's
        // worth of look-ahead when it straddles one.
        if frame % 3 == 2 {
            for f in demuxer.demux(&std::mem::take(&mut batch)) {
                if let DemuxedFrame::H265 { nalus, is_keyframe, .. } = f {
                    out.feed(nalus, is_keyframe);
                }
            }
        }
    }
    assert_eq!(init_pps_ids(out.track()), vec![0, 1, 2]);
    assert_eq!(out.generation(), 0);
    out.assert_every_sample_decodable();
}

/// The same for H.264: an SPS and three PPS at every IDR, slices naming two.
#[test]
fn a_multi_pps_h264_source_builds_one_init_carrying_every_pps() {
    let mut out = Out::new(VideoCodec::H264);
    for gop in 0..4u32 {
        for i in 0..25u32 {
            if i == 0 {
                let au = vec![
                    h264_sps(0, 1),
                    h264_pps(0, 1),
                    h264_pps(1, 1),
                    h264_pps(2, 1),
                    h264_slice(true, 1),
                ];
                out.feed(au, true);
            } else {
                out.feed(vec![h264_slice(false, (i + gop) % 2)], false);
            }
        }
    }
    let last = vec![h264_sps(0, 1), h264_pps(0, 1), h264_pps(1, 1), h264_pps(2, 1), h264_slice(true, 0)];
    out.feed(last, true);
    assert_eq!(init_pps_ids(out.track()), vec![0, 1, 2]);
    assert_eq!(out.generation(), 0);
    out.assert_every_sample_decodable();
}

/// A random-access point that leaves out a PPS the track carries is not a
/// change: the track keeps it, and nothing rotates.
#[test]
fn a_rap_dropping_an_unused_pps_does_not_rotate() {
    let (vps, sps, pps) = h770();
    let mut out = Out::new(VideoCodec::H265);
    for gop in 0..4 {
        let mut au = vec![vps.clone(), sps.clone(), pps[0].clone(), pps[1].clone()];
        if gop == 0 {
            au.push(pps[2].clone());
        }
        au.push(hevc_slice(19, 0));
        out.feed(au, true);
        for i in 1..25u32 {
            out.feed(vec![hevc_slice(1, i % 2)], false);
        }
    }
    out.feed(vec![hevc_slice(19, 0)], true);
    assert_eq!(out.generation(), 0);
    assert_eq!(init_pps_ids(out.track()), vec![0, 1, 2]);
    out.assert_every_sample_decodable();
}

/// A source switch on one PID with no PMT change in between: the new
/// source's first IDR carries its own sets, and its SPS — other bytes under
/// id 0 — starts a new coded sequence, so they replace the old ones of each
/// kind: one rotation, and the new init holds the new source's sets only,
/// not the old source's extra PPS.
#[test]
fn a_source_switch_rotates_once_and_drops_the_old_extra_pps() {
    let mut out = Out::new(VideoCodec::H264);
    let a = [h264_sps(0, 0xA1), h264_pps(0, 0xA1), h264_pps(1, 0xA1)];
    let b = [h264_sps(0, 0xB2), h264_pps(0, 0xB2)];
    for _ in 0..3 {
        out.feed(vec![a[0].clone(), a[1].clone(), a[2].clone(), h264_slice(true, 0)], true);
        for i in 1..25 {
            out.feed(vec![h264_slice(false, i % 2)], false);
        }
    }
    assert_eq!(out.generation(), 0);
    for _ in 0..3 {
        out.feed(vec![b[0].clone(), b[1].clone(), h264_slice(true, 0)], true);
        for _ in 1..25 {
            out.feed(vec![h264_slice(false, 0)], false);
        }
    }
    out.feed(vec![b[0].clone(), b[1].clone(), h264_slice(true, 0)], true);
    assert_eq!(out.generation(), 1, "exactly one rotation");
    let sets = &out.track().param_sets;
    assert_eq!(sets.sps.iter().map(|s| &s.nal).collect::<Vec<_>>(), vec![&b[0]]);
    assert_eq!(sets.pps.iter().map(|s| &s.nal).collect::<Vec<_>>(), vec![&b[1]]);
    out.assert_every_sample_decodable();
}

/// A stream discontinuity — the PMT version bump every operator switch
/// makes — through the output's own frame handler.
async fn discontinuity(out: &mut Out) {
    let mut demuxer = TsDemuxer::new(None);
    let stats = OutputStatsAccumulator::new("o".into(), "o".into(), "cmaf".into());
    let (events, _rx) = crate::manager::events::event_channel();
    let config = out.config.clone();
    handle_frame(
        DemuxedFrame::Discontinuity,
        &mut out.state,
        &mut demuxer,
        &config,
        "",
        "",
        "",
        "",
        "",
        false,
        false,
        &stats,
        &events,
        "flow",
        0,
    )
    .await;
}

/// The same switch where the new source sends its sets ahead of its IDR,
/// in an access unit of their own, and the IDR carries none, through the
/// demuxer's discontinuity (the PMT version bump every operator switch
/// makes), which starts the table again: nothing changes until the new
/// source's sets arrive, and then one rotation to them alone. (With no
/// discontinuity the new source's SPS bytes start a new coded sequence that
/// drops the old PPS1 the same way: `a_new_sequence_ahead_of_its_idr_drops_the_old_extras`.)
#[tokio::test]
async fn a_discontinuity_starts_the_table_again() {
    let mut out = Out::new(VideoCodec::H264);
    let a = [h264_sps(0, 0xA1), h264_pps(0, 0xA1), h264_pps(1, 0xA1)];
    let b = [h264_sps(0, 0xB2), h264_pps(0, 0xB2)];
    for _ in 0..2 {
        out.feed(vec![a[0].clone(), a[1].clone(), a[2].clone(), h264_slice(true, 0)], true);
        for i in 1..25 {
            out.feed(vec![h264_slice(false, i % 2)], false);
        }
    }

    // The switch, through the output's own frame handler.
    discontinuity(&mut out).await;
    assert!(out.state.source_params.sets(VideoCodec::H264).is_none(), "the table starts again");

    // Until the new source's sets arrive nothing changes, keyframe or not.
    out.feed(vec![h264_slice(true, 0)], true);
    out.feed(vec![h264_slice(false, 0)], false);
    assert_eq!(out.generation(), 0);
    assert!(!out.state.video_seg.as_ref().unwrap().rotation_pending());

    // The sets ahead of the IDR, then the IDR carrying none: one rotation.
    out.feed(vec![b[0].clone(), b[1].clone()], false);
    assert!(!out.state.video_seg.as_ref().unwrap().rotation_pending(), "not mid-GOP");
    out.feed(vec![h264_slice(true, 0)], true);
    for _ in 1..25 {
        out.feed(vec![h264_slice(false, 0)], false);
    }
    out.feed(vec![h264_slice(true, 0)], true);
    assert_eq!(out.generation(), 1, "exactly one rotation");
    let sets = &out.track().param_sets;
    assert_eq!(sets.sps.iter().map(|s| &s.nal).collect::<Vec<_>>(), vec![&b[0]]);
    let pps: Vec<&Vec<u8>> = sets.pps.iter().map(|s| &s.nal).collect();
    assert_eq!(pps, vec![&b[1]], "no PPS1 of the old source");
}

/// The old source's last picture never reaches the fresh table. The demuxer
/// makes a switch a clean cut (edge#212): the picture comes out *before* the
/// discontinuity, whole, or not at all, so the sets it re-sent mid-GOP are
/// the old table's, and the init after the switch holds the new source's
/// sets alone — whether they come with its IDR or ahead of it. The picture
/// used to come out after the discontinuity, completed by the new source's
/// first PES, and a new source sending its sets only outside a random-access
/// point merged them in beside the old picture's: the old source's PPS1
/// reached the next init.
///
/// Under the sequence epoch (`param_sets`) the new source's SPS, other bytes
/// under the same id, would cut the old extras at its first random-access
/// point anyway, wherever they came from: see
/// `sets_a_picture_brings_ahead_of_a_new_sequence_go_at_its_random_access_point`.
#[tokio::test]
async fn the_old_sources_last_picture_comes_before_the_discontinuity() {
    let a = [h264_sps(0, 0xA1), h264_pps(0, 0xA1), h264_pps(1, 0xA1)];
    let b = [h264_sps(0, 0xB2), h264_pps(0, 0xB2)];
    for sets_at_the_idr in [true, false] {
        let mut out = Out::new(VideoCodec::H264);
        for _ in 0..2 {
            out.feed(vec![a[0].clone(), a[1].clone(), a[2].clone(), h264_slice(true, 0)], true);
            for i in 1..25 {
                out.feed(vec![h264_slice(false, i % 2)], false);
            }
        }
        // The old source's last picture: it re-sent its sets mid-GOP.
        out.feed(vec![a[0].clone(), a[1].clone(), a[2].clone(), h264_slice(false, 1)], false);
        discontinuity(&mut out).await;
        assert!(out.state.source_params.sets(VideoCodec::H264).is_none(), "the table starts again");
        if sets_at_the_idr {
            out.feed(vec![b[0].clone(), b[1].clone(), h264_slice(true, 0)], true);
        } else {
            out.feed(vec![b[0].clone(), b[1].clone()], false);
            out.feed(vec![h264_slice(true, 0)], true);
        }
        for _ in 1..25 {
            out.feed(vec![h264_slice(false, 0)], false);
        }
        out.feed(vec![h264_slice(true, 0)], true);
        assert_eq!(out.generation(), 1, "exactly one rotation");
        let sets = &out.track().param_sets;
        assert_eq!(sets.sps.iter().map(|s| &s.nal).collect::<Vec<_>>(), vec![&b[0]]);
        let pps: Vec<&Vec<u8>> = sets.pps.iter().map(|s| &s.nal).collect();
        assert_eq!(pps, vec![&b[1]], "no PPS1 of the old source (sets at the IDR: {sets_at_the_idr})");
        out.assert_every_sample_decodable();
    }
}

/// Sets a picture brings into the fresh table ahead of a new coded sequence
/// go at that sequence's first random-access point. At a switch the old
/// source's last picture no longer reaches the fresh table — the demuxer puts
/// it before the discontinuity, whole, or drops it
/// (`the_old_sources_last_picture_comes_before_the_discontinuity`) — but
/// whatever puts a picture's sets there (a source re-sending its sets mid-GOP
/// after a PMT change of its own, then an encoder change), they are new ids
/// in the fresh table and replace nothing, so they open no sequence; the new
/// SPS, other bytes under the same id, starts one, and its first
/// random-access point leaves each kind at what it sent — so the extra PPS is
/// gone from the next init whether the new sets ride that point or come
/// ahead of it (docs/cmaf.md, Every parameter set, by id). It used to reach
/// the init when they came ahead of it: a random-access point defined only
/// the kinds it carried.
#[tokio::test]
async fn sets_a_picture_brings_ahead_of_a_new_sequence_go_at_its_random_access_point() {
    let a = [h264_sps(0, 0xA1), h264_pps(0, 0xA1), h264_pps(1, 0xA1)];
    let b = [h264_sps(0, 0xB2), h264_pps(0, 0xB2)];
    for sets_at_the_idr in [true, false] {
        let mut out = Out::new(VideoCodec::H264);
        for _ in 0..2 {
            out.feed(vec![a[0].clone(), a[1].clone(), a[2].clone(), h264_slice(true, 0)], true);
            for i in 1..25 {
                out.feed(vec![h264_slice(false, i % 2)], false);
            }
        }
        discontinuity(&mut out).await;
        // A picture re-sending the old sets mid-GOP, after the reset.
        out.feed(vec![a[0].clone(), a[1].clone(), a[2].clone(), h264_slice(false, 1)], false);
        let table = out.state.source_params.sets(VideoCodec::H264).unwrap();
        assert_eq!(table.pps.len(), 2, "the picture's sets are in the fresh table");
        if sets_at_the_idr {
            out.feed(vec![b[0].clone(), b[1].clone(), h264_slice(true, 0)], true);
        } else {
            out.feed(vec![b[0].clone(), b[1].clone()], false);
            out.feed(vec![h264_slice(true, 0)], true);
        }
        for _ in 1..25 {
            out.feed(vec![h264_slice(false, 0)], false);
        }
        out.feed(vec![h264_slice(true, 0)], true);
        assert_eq!(out.generation(), 1, "exactly one rotation");
        let sets = &out.track().param_sets;
        assert_eq!(sets.sps.iter().map(|s| &s.nal).collect::<Vec<_>>(), vec![&b[0]]);
        let pps: Vec<&Vec<u8>> = sets.pps.iter().map(|s| &s.nal).collect();
        assert_eq!(pps, vec![&b[1]], "no PPS1 of the old sets (sets at the IDR: {sets_at_the_idr})");
        out.assert_every_sample_decodable();
    }
}

/// The same switch where what reached the fresh table from the old source was
/// a PES of its parameter sets alone — the old source sends them ahead of
/// each IDR — and the new source numbers its SPS otherwise: SPS1, with a PPS0
/// naming it, on its IDR. (The demuxer's clean cut now puts such a PES before
/// the discontinuity, or drops it, so at a switch it no longer gets here; the
/// rule this pins holds wherever sets alone come ahead of a new sequence's
/// random-access point.) The old sets are new ids in the fresh table and
/// replace nothing, so they open no sequence; the new SPS on a random-access
/// point starts one, and that point leaves each kind at the new source's
/// sets: the old SPS0 — the lowest id, which would drive the `avcC` profile,
/// level and dimensions — and PPS1 go. While the old sets opened a sequence
/// that a new SPS joined until a picture had gone by in it, they stayed. A
/// single source sending its own lead-in of sets ahead of an IDR that brings
/// another SPS id has this shape too, and pays for it
/// (`a_lead_in_with_another_sps_id_than_its_idr_loses_its_first_gop`).
#[tokio::test]
async fn the_old_sources_last_parameter_sets_after_a_discontinuity() {
    let a = [h264_sps(0, 0xA1), h264_pps(0, 0xA1), h264_pps(1, 0xA1)];
    let b = [h264_sps(1, 0xB2), h264_pps(0, 0xB2)];
    let mut out = Out::new(VideoCodec::H264);
    for _ in 0..2 {
        out.feed(a.to_vec(), false);
        out.feed(vec![h264_slice(true, 0)], true);
        for i in 1..25 {
            out.feed(vec![h264_slice(false, i % 2)], false);
        }
    }
    discontinuity(&mut out).await;
    out.feed(a.to_vec(), false);
    out.feed(vec![b[0].clone(), b[1].clone(), h264_slice(true, 0)], true);
    for _ in 1..25 {
        out.feed(vec![h264_slice(false, 0)], false);
    }
    out.feed(vec![h264_slice(true, 0)], true);
    assert_eq!(out.generation(), 1, "exactly one rotation");
    let sets = &out.track().param_sets;
    assert_eq!(sets.sps, vec![ParamSet { id: 1, nal: b[0].clone() }], "no SPS0 of the old source");
    assert_eq!(sets.pps, vec![ParamSet { id: 0, nal: b[1].clone() }], "no PPS1 of the old source");
    out.assert_every_sample_decodable();
}

/// Ten GOPs of BTS204's shape (PID 0x111) for `codec`: each random-access
/// point carries the source's SPS and PPS0 (and for HEVC its VPS), and PPS1
/// arrives only in access units between them. In GOPs 1, 3, 4, 6 and 8 every
/// third picture from the sixth on names PPS1, the first of them carrying it
/// in-band in GOPs 1, 3 and 6 and none of them in GOPs 4 and 8 — the decoder
/// keeps what it was sent. Then one more random-access point, closing GOP 9.
/// Returns the output and how many pictures in GOP 1 name PPS1.
fn pps1_between_raps(codec: VideoCodec) -> (Out, usize) {
    let (vps, sps, pps) = h770();
    let (rap, pps1): (Vec<Vec<u8>>, Vec<u8>) = match codec {
        VideoCodec::H264 => (vec![h264_sps(0, 1), h264_pps(0, 1), h264_slice(true, 0)], h264_pps(1, 1)),
        VideoCodec::H265 => (vec![vps, sps, pps[0].clone(), hevc_slice(19, 0)], hevc_pps(1, 1)),
    };
    let slice = |pps_id: u32| match codec {
        VideoCodec::H264 => h264_slice(false, pps_id),
        VideoCodec::H265 => hevc_slice(1, pps_id),
    };
    let mut out = Out::new(codec);
    let mut gop1_pps1 = 0;
    for gop in 0..10u32 {
        if gop == 2 {
            assert_eq!(out.generation(), 0, "{codec:?}: nothing rotates mid-GOP");
        }
        out.feed(rap.clone(), true);
        if gop == 2 {
            assert_eq!(out.generation(), 1, "{codec:?}: rotated at the point after PPS1 first came");
            assert_eq!(out.run.segments.last().unwrap().0, 0, "{codec:?}: the segment it closed");
        }
        for i in 1..25u32 {
            let uses_pps1 = matches!(gop, 1 | 3 | 4 | 6 | 8) && i >= 6 && i % 3 == 0;
            let mut au = Vec::new();
            if uses_pps1 && i == 6 && matches!(gop, 1 | 3 | 6) {
                au.push(pps1.clone());
            }
            au.push(slice(u32::from(uses_pps1)));
            if gop == 1 && uses_pps1 {
                gop1_pps1 += 1;
            }
            out.feed(au, false);
        }
    }
    out.feed(rap, true);
    (out, gop1_pps1)
}

/// BTS204's PID 0x111: IDRs carrying SPS0 and PPS0, PPS1 only between them.
/// The table used to drop PPS1 at every IDR, before the rotation check saw
/// it, so the init kept SPS0 + PPS0 for the life of the output and every
/// picture naming PPS1 decoded against an init without it (825
/// `non-existing PPS 1` errors in 521 s, edge#212). Now PPS1 goes into a new
/// generation at the IDR after it first arrives and stays: only the pictures
/// naming it in that first GOP decode against an init without it.
#[test]
fn a_pps_sent_only_between_idrs_reaches_the_next_init() {
    let (out, gop1_pps1) = pps1_between_raps(VideoCodec::H264);
    assert_eq!(out.run.inits, vec![(0, vec![0]), (1, vec![0, 1])], "one rotation, over ten GOPs");
    assert_eq!(init_pps_ids(out.track()), vec![0, 1]);
    assert_eq!(out.track().param_sets.pps[1].nal, h264_pps(1, 1));
    assert_eq!(out.run.segments.len(), 10);
    assert!(gop1_pps1 > 1, "fixture: several PPS1 pictures in GOP 1");
    assert_eq!(out.undecodable(), vec![(1, 0, 1); gop1_pps1], "only GOP 1's PPS1 pictures");
}

/// The same for HEVC: the 770_H capture's VPS and SPS, PPS0 at every IRAP,
/// and a PPS1 sent only between them.
#[test]
fn an_hevc_pps_sent_only_between_iraps_reaches_the_next_init() {
    let (out, gop1_pps1) = pps1_between_raps(VideoCodec::H265);
    assert_eq!(out.run.inits, vec![(0, vec![0]), (1, vec![0, 1])], "one rotation, over ten GOPs");
    assert_eq!(out.track().param_sets.pps[1].nal, hevc_pps(1, 1));
    assert_eq!(out.track().height, 544, "the 770_H SPS");
    assert_eq!(out.run.segments.len(), 10);
    assert_eq!(out.undecodable(), vec![(1, 0, 1); gop1_pps1], "only GOP 1's PPS1 pictures");
}

/// Two sporadic ids, each sent only between IDRs, taking turns: PPS1 in GOP
/// 1, PPS2 in GOP 3, PPS1 again in GOP 5 and PPS2 in GOP 7. Each goes into
/// the init once and stays — two rotations in all. A rule that forgot an id
/// after a GOP without it would rotate it out and back in at every turn.
#[test]
fn sporadic_pps_ids_do_not_alternate_generations() {
    let mut out = Out::new(VideoCodec::H264);
    let rap = vec![h264_sps(0, 1), h264_pps(0, 1), h264_slice(true, 0)];
    for gop in 0..9u32 {
        out.feed(rap.clone(), true);
        let sporadic = match gop {
            1 | 5 => Some(1),
            3 | 7 => Some(2),
            _ => None,
        };
        for i in 1..25u32 {
            let mut au = Vec::new();
            let name = match sporadic {
                Some(id) if i >= 6 && i % 4 == 2 => {
                    if i == 6 {
                        au.push(h264_pps(id, 1));
                    }
                    id
                }
                _ => 0,
            };
            au.push(h264_slice(false, name));
            out.feed(au, false);
        }
    }
    out.feed(rap, true);
    assert_eq!(out.run.inits, vec![(0, vec![0]), (1, vec![0, 1]), (2, vec![0, 1, 2])]);
    let first_uses: std::collections::BTreeSet<usize> = out.undecodable().iter().map(|b| b.0).collect();
    assert_eq!(first_uses, [1, 3].into(), "only each id's first GOP");
}

/// A rotation for another reason — an IDR bringing PPS0 with new bytes —
/// after a sporadic PPS1 has gone into the init: the new init keeps PPS1, and
/// a later picture naming it without re-sending it decodes. The track is
/// rebuilt from the table at every rotation, so an id the table had dropped
/// would have gone from the init here.
#[test]
fn an_unrelated_rotation_keeps_a_sporadic_pps() {
    let mut out = Out::new(VideoCodec::H264);
    let rap = |pps0_tag: u8| vec![h264_sps(0, 1), h264_pps(0, pps0_tag), h264_slice(true, 0)];
    for gop in 0..5u32 {
        out.feed(rap(if gop < 3 { 1 } else { 2 }), true);
        for i in 1..25u32 {
            let mut au = Vec::new();
            if gop == 1 && i == 6 {
                au.push(h264_pps(1, 1));
            }
            let uses_pps1 = matches!(gop, 1 | 3) && i >= 6 && i % 6 == 0;
            au.push(h264_slice(false, u32::from(uses_pps1)));
            out.feed(au, false);
        }
    }
    out.feed(rap(2), true);
    assert_eq!(out.run.inits, vec![(0, vec![0]), (1, vec![0, 1]), (2, vec![0, 1])]);
    let pps: Vec<&Vec<u8>> = out.track().param_sets.pps.iter().map(|p| &p.nal).collect();
    assert_eq!(pps, vec![&h264_pps(0, 2), &h264_pps(1, 1)]);
    assert!(out.undecodable().iter().all(|b| b.0 == 1), "GOP 3's PPS1 pictures decode");
}

/// A source whose IDRs carry no parameter sets, sending {SPS0, PPS0} riding
/// a picture in even GOPs and {SPS1, PPS1} in odd ones, its pictures naming
/// PPS0 and PPS1 in turn: one rotation, at the IDR after SPS1 first came,
/// and the init holds both SPS and both PPS from there on. Each new SPS id
/// used to start a sequence and the next IDR cut the table down to it, so
/// the init swung between the two — a new generation, a
/// `#EXT-X-DISCONTINUITY` and a GOP of undecodable pictures nearly every
/// GOP, for as long as the source ran (edge#212).
#[test]
fn two_sps_ids_sent_between_idrs_in_turn_rotate_once() {
    let mut out = Out::new(VideoCodec::H264);
    for gop in 0..12u32 {
        out.feed(vec![h264_slice(true, 0)], true);
        for i in 1..25u32 {
            let mut au = Vec::new();
            let mut name = i % 2;
            if i == 10 {
                name = gop % 2;
                au.extend([h264_sps(name, 1), h264_pps(name, 1)]);
            }
            au.push(h264_slice(false, name));
            out.feed(au, false);
        }
    }
    out.feed(vec![h264_slice(true, 0)], true);
    assert_eq!(out.run.inits, vec![(0, vec![0]), (1, vec![0, 1])], "one rotation, over twelve GOPs");
    let ids = |list: &[ParamSet]| list.iter().map(|p| p.id).collect::<Vec<u32>>();
    assert_eq!(ids(&out.track().param_sets.sps), vec![0, 1]);
    let bad = out.undecodable();
    assert!(!bad.is_empty() && bad.iter().all(|b| b.0 == 0), "only the first GOP's PPS1 pictures: {bad:?}");
}

/// A source that sent its sets once, on its first IDR, and adds SPS1 and
/// PPS1 riding a picture later, every IDR bare: one rotation, and the init
/// keeps SPS0 and PPS0 beside the new pair. The new SPS id used to start a
/// sequence that the next IDR cut down to it, so the init lost SPS0 and PPS0
/// for good and every picture naming PPS0 from then on failed (edge#212).
#[test]
fn an_sps_id_added_mid_stream_keeps_the_first() {
    let mut out = Out::new(VideoCodec::H264);
    for gop in 0..6u32 {
        let mut idr = Vec::new();
        if gop == 0 {
            idr.extend([h264_sps(0, 1), h264_pps(0, 1)]);
        }
        idr.push(h264_slice(true, 0));
        out.feed(idr, true);
        for i in 1..25u32 {
            let mut au = Vec::new();
            let name = u32::from(gop >= 2 && i % 3 == 0);
            if gop == 2 && i == 3 {
                au.extend([h264_sps(1, 1), h264_pps(1, 1)]);
            }
            au.push(h264_slice(false, name));
            out.feed(au, false);
        }
    }
    out.feed(vec![h264_slice(true, 0)], true);
    assert_eq!(out.run.inits, vec![(0, vec![0]), (1, vec![0, 1])]);
    let ids = |list: &[ParamSet]| list.iter().map(|p| p.id).collect::<Vec<u32>>();
    assert_eq!(ids(&out.track().param_sets.sps), vec![0, 1]);
    let bad = out.undecodable();
    assert!(!bad.is_empty() && bad.iter().all(|b| b.0 == 2), "only GOP 2's PPS1 pictures: {bad:?}");
}

/// What the rule gives up (`param_sets`, module docs). A source sending
/// {SPS0, PPS0} in a PES of their own ahead of each IDR, the IDR carrying
/// {SPS1, PPS1}, its pictures naming PPS0 and PPS1 in turn. At the output's
/// start the lead-in's sets are new ids replacing nothing, so they open no
/// sequence, and the IDR, bringing an SPS the table does not hold, defines
/// each kind it carries: SPS0 and PPS0 go. The first GOP's PPS0 pictures
/// decode against an init without PPS0, and the next lead-in brings them
/// back in one more generation. A switch from another source costs the same
/// again; a discontinuity under which this source carries on costs nothing,
/// since its init already holds both. The table cannot tell the lead-in from
/// an encoder changing underneath with no discontinuity, its new SPS id on
/// its IDR, whose old sets the IDR has to drop — or from old sets ahead of a
/// new source's IDR (`the_old_sources_last_parameter_sets_after_a_discontinuity`,
/// a shape the demuxer's clean cut no longer brings at a switch).
#[tokio::test]
async fn a_lead_in_with_another_sps_id_than_its_idr_loses_its_first_gop() {
    let gop = |out: &mut Out| {
        out.feed(vec![h264_sps(0, 1), h264_pps(0, 1)], false);
        out.feed(vec![h264_sps(1, 1), h264_pps(1, 1), h264_slice(true, 1)], true);
        for i in 1..25u32 {
            out.feed(vec![h264_slice(false, i % 2)], false);
        }
    };
    let mut out = Out::new(VideoCodec::H264);
    for _ in 0..3 {
        gop(&mut out);
    }
    assert_eq!(out.run.inits, vec![(0, vec![0]), (1, vec![1]), (2, vec![0, 1])]);
    assert_eq!(out.undecodable(), vec![(0, 1, 0); 12], "the first GOP's PPS0 pictures");

    // The same source under a discontinuity: the init holds both already.
    discontinuity(&mut out).await;
    for _ in 0..2 {
        gop(&mut out);
    }
    assert_eq!(out.generation(), 2, "no rotation");
    assert_eq!(out.undecodable().len(), 12, "nothing more undecodable");

    // A switch from another source: the first GOP after it again.
    let mut out = Out::new(VideoCodec::H264);
    for _ in 0..2 {
        out.feed(vec![h264_sps(0, 0xB2), h264_pps(0, 0xB2), h264_slice(true, 0)], true);
        for _ in 1..25 {
            out.feed(vec![h264_slice(false, 0)], false);
        }
    }
    discontinuity(&mut out).await;
    for _ in 0..3 {
        gop(&mut out);
    }
    out.feed(vec![h264_slice(true, 1)], true);
    assert_eq!(out.run.inits, vec![(0, vec![0]), (1, vec![1]), (2, vec![0, 1])]);
    assert_eq!(out.undecodable(), vec![(2, 1, 0); 12], "the first GOP's PPS0 pictures after the switch");
}

/// An encoder changing underneath with no discontinuity, its sets in an
/// access unit ahead of its first IDR and the IDR carrying none: the new SPS
/// bytes start a new coded sequence, cut at that IDR, so the old encoder's
/// PPS1 does not reach the new init beside the new SPS. It used to: the IDR
/// carried no PPS, so nothing cut the kind and PPS1 stayed in by id.
#[test]
fn a_new_sequence_ahead_of_its_idr_drops_the_old_extras() {
    let mut out = Out::new(VideoCodec::H264);
    let a = [h264_sps(0, 0xA1), h264_pps(0, 0xA1), h264_pps(1, 0xA1)];
    let b = [h264_sps(0, 0xB2), h264_pps(0, 0xB2)];
    for _ in 0..2 {
        out.feed(vec![a[0].clone(), a[1].clone(), a[2].clone(), h264_slice(true, 0)], true);
        for i in 1..25 {
            out.feed(vec![h264_slice(false, i % 2)], false);
        }
    }
    out.feed(vec![b[0].clone(), b[1].clone()], false);
    for _ in 0..2 {
        out.feed(vec![h264_slice(true, 0)], true);
        for _ in 1..25 {
            out.feed(vec![h264_slice(false, 0)], false);
        }
    }
    out.feed(vec![h264_slice(true, 0)], true);
    assert_eq!(out.generation(), 1, "exactly one rotation");
    let sets = &out.track().param_sets;
    assert_eq!(sets.sps.iter().map(|s| &s.nal).collect::<Vec<_>>(), vec![&b[0]]);
    assert_eq!(sets.pps.iter().map(|s| &s.nal).collect::<Vec<_>>(), vec![&b[1]], "no PPS1 of A's");
    out.assert_every_sample_decodable();
}

/// A PPS re-sent with new content between IDRs takes effect at the next
/// IDR that carries it, as it always has: nothing is cut mid-GOP.
#[test]
fn a_changed_pps_rotates_at_the_next_idr_not_mid_gop() {
    let mut out = Out::new(VideoCodec::H264);
    out.feed(vec![h264_sps(0, 1), h264_pps(0, 1), h264_slice(true, 0)], true);
    for _ in 1..10 {
        out.feed(vec![h264_slice(false, 0)], false);
    }
    out.feed(vec![h264_pps(0, 2), h264_slice(false, 0)], false);
    for _ in 11..25 {
        out.feed(vec![h264_slice(false, 0)], false);
    }
    assert_eq!(out.generation(), 0);
    assert!(!out.state.video_seg.as_ref().unwrap().rotation_pending(), "nothing mid-GOP");
    out.feed(vec![h264_sps(0, 1), h264_pps(0, 2), h264_slice(true, 0)], true);
    assert_eq!(out.generation(), 1, "rotated at the IDR");
    assert_eq!(out.run.segments.last().unwrap().0, 0, "the segment it closed is the old generation");
    assert_eq!(out.track().param_sets.pps[0].nal, h264_pps(0, 2));
}

/// A source whose PPS0 churns (sky-sports-arena: 104 distinct PPS0 contents
/// in its first 80 MiB, 23 of them on its 44 IDRs, re-sent between IDRs too). A random-access
/// point's own PPS0 is the latest in decode order and wins, so the track
/// follows the IDRs' own PPS0 — a rotation exactly where an IDR's differs
/// from the track's — and never one for a re-send between them.
#[test]
fn same_id_churn_rotates_only_on_the_raps_own_change() {
    let mut out = Out::new(VideoCodec::H264);
    let rap_tags = [1u8, 1, 2, 2, 3, 1];
    let mut want_generation = 0;
    let mut track_tag = rap_tags[0];
    for (gop, &tag) in rap_tags.iter().enumerate() {
        if tag != track_tag {
            want_generation += 1;
            track_tag = tag;
        }
        out.feed(vec![h264_sps(0, 1), h264_pps(0, tag), h264_slice(true, 0)], true);
        assert_eq!(out.generation(), want_generation, "gop {gop}");
        assert_eq!(out.track().param_sets.pps[0].nal, h264_pps(0, tag), "gop {gop}");
        for i in 1..25u8 {
            // Re-sends of other contents between the IDRs.
            let au = if i % 6 == 0 {
                vec![h264_pps(0, 0x40 + i), h264_slice(false, 0)]
            } else {
                vec![h264_slice(false, 0)]
            };
            out.feed(au, false);
        }
        assert_eq!(out.generation(), want_generation, "gop {gop}: not between IDRs");
    }
    assert_eq!(want_generation, 3);
}

/// The track is built from the parameter sets sent up to the picture being
/// handled — never from a later picture's. The demuxer's cache was read after
/// the whole datagram had been demuxed, so the first IDR's track could take
/// a PPS from a picture behind it in the same batch. Here the IDR (PPS0
/// first content) and the P picture after it (PPS0 re-sent with other
/// content) reach the output in one datagram, through the real muxer and
/// demuxer: on the code before this fix the track took the P picture's PPS0.
#[test]
fn parameter_sets_are_read_per_frame_not_per_batch() {
    use crate::engine::rtmp::ts_mux::TsMuxer;
    let aus = [
        (vec![h264_sps(0, 1), h264_pps(0, 1), h264_slice(true, 0)], true),
        (vec![h264_pps(0, 2), h264_slice(false, 0)], false),
        (vec![h264_slice(false, 0)], false),
        (vec![h264_slice(false, 0)], false),
    ];
    let mut mux = TsMuxer::new();
    let mut batch = Vec::new();
    for (frame, (nals, key)) in aus.iter().enumerate() {
        let mut annex_b = Vec::new();
        for n in nals {
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(n);
        }
        let pts = 900_000 + frame as u64 * FRAME_90K;
        batch.extend(mux.mux_video(&annex_b, pts, pts, *key).iter().flat_map(|p| p.iter().copied()));
    }
    let mut demuxer = TsDemuxer::new(None);
    let frames: Vec<_> = demuxer
        .demux(&batch)
        .into_iter()
        .filter_map(|f| match f {
            DemuxedFrame::H264 { nalus, is_keyframe, .. } => Some((nalus, is_keyframe)),
            _ => None,
        })
        .collect();
    assert!(frames.len() >= 2, "fixture: the IDR and the P picture in one batch");
    // What the code before this fix read: once the batch is demuxed the
    // cache holds the P picture's PPS0, not the IDR's.
    assert_eq!(
        demuxer.cached_pps(),
        Some(&h264_pps(0, 2)[..]),
        "fixture: the batch look-ahead the old code read"
    );
    let mut out = Out::new(VideoCodec::H264);
    for (i, (nalus, is_keyframe)) in frames.into_iter().enumerate() {
        out.feed(nalus, is_keyframe);
        if i == 0 {
            assert_eq!(out.track().param_sets.pps[0].nal, h264_pps(0, 1), "the IDR's own PPS0");
        }
    }
    assert_eq!(out.track().param_sets.pps[0].nal, h264_pps(0, 1), "not the P picture's");
    assert!(!out.state.video_seg.as_ref().unwrap().rotation_pending(), "nothing mid-GOP");
}

/// With more than one SPS, the one the track's dimensions, configuration
/// header and manifest codec string are read from is the lowest id — not
/// whichever arrived last.
#[test]
fn the_primary_sps_is_the_lowest_id() {
    let mut out = Out::new(VideoCodec::H264);
    let high = Bits::new(&[0x67, 0x4D, 0x40, 0x1F]).ue(1).put(0x11, 8).done();
    let low = Bits::new(&[0x67, 0x64, 0x00, 0x28]).ue(0).put(0x22, 8).done();
    out.feed(vec![high.clone(), low.clone(), h264_pps(0, 1), h264_slice(true, 0)], true);
    assert_eq!(out.track().sps(), &low[..]);
    let init = fmp4::build_init_segment(out.track(), None);
    let pos = init.windows(4).position(|w| w == b"avcC").unwrap();
    assert_eq!(&init[pos + 4..pos + 8], &[1, 0x64, 0x00, 0x28], "avcC header from SPS0");
    assert_eq!(init[pos + 9], 0xE2, "both SPS carried");
}

/// The first track waits for a whole set: an SPS and PPS for H.264, and a
/// VPS too for HEVC.
#[test]
fn the_track_waits_for_a_complete_set() {
    let mut out = Out::new(VideoCodec::H265);
    out.feed(vec![hevc_sps(0, 1), hevc_pps(0, 1), hevc_slice(19, 0)], true);
    assert!(out.state.video_seg.is_none(), "no VPS yet");
    out.feed(vec![hevc_vps(0, 1), hevc_sps(0, 1), hevc_pps(0, 1), hevc_slice(19, 0)], true);
    assert!(out.state.video_seg.is_some());
    assert_eq!(out.track().param_sets, ParamSets {
        vps: vec![param_sets::ParamSet { id: 0, nal: hevc_vps(0, 1) }],
        sps: vec![param_sets::ParamSet { id: 0, nal: hevc_sps(0, 1) }],
        pps: vec![param_sets::ParamSet { id: 0, nal: hevc_pps(0, 1) }],
    });
}

/// The failure, decoded. x264 codes a stream whose slices name PPS0; each
/// IDR then gets a second PPS, the same one re-coded under id 1 — what a
/// cache holding the last PPS seen ends every IDR on. The init this output
/// writes carries both, and every picture decodes against it; an init holding
/// only the last PPS (what the track used to be built from) decodes none.
#[cfg(feature = "video-encoder-x264")]
mod decode {
    use super::*;
    use video_codec::{VideoEncoderCodec, VideoEncoderConfig, VideoPreset, VideoProfile};

    /// `nal` — an H.264 NAL, its header one byte — with the Exp-Golomb field
    /// after the first `skip` re-coded as `value`: its RBSP read, every bit
    /// after the field up to and including the stop bit written after the new
    /// value, re-aligned, and emulation prevention put back. For a PPS
    /// (`skip` 0: `pic_parameter_set_id`) and for a CAVLC slice (`skip` 2:
    /// `pic_parameter_set_id` after `first_mb_in_slice` and `slice_type`),
    /// whose bits after the field hold no byte alignment of their own.
    fn recode_ue(nal: &[u8], skip: usize, value: u32) -> Vec<u8> {
        let mut rbsp = Vec::new();
        let mut zeros = 0;
        for &b in &nal[1..] {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            rbsp.push(b);
        }
        let bits: Vec<bool> =
            rbsp.iter().flat_map(|b| (0..8).rev().map(move |i| (b >> i) & 1 == 1)).collect();
        let ue_len = |at: usize| 2 * bits[at..].iter().position(|&b| b).unwrap() + 1;
        let mut at = 0;
        for _ in 0..skip {
            at += ue_len(at);
        }
        let field_end = at + ue_len(at);
        let stop = bits.iter().rposition(|&b| b).unwrap();
        let code = u64::from(value) + 1;
        let len = 64 - code.leading_zeros();
        let mut out_bits = bits[..at].to_vec();
        out_bits.extend(std::iter::repeat_n(false, len as usize - 1));
        out_bits.extend((0..len).rev().map(|i| (code >> i) & 1 == 1));
        out_bits.extend_from_slice(&bits[field_end..=stop]);
        while !out_bits.len().is_multiple_of(8) {
            out_bits.push(false);
        }
        let mut out = vec![nal[0]];
        let mut zeros = 0;
        for chunk in out_bits.chunks(8) {
            let b = chunk.iter().fold(0u8, |acc, &bit| (acc << 1) | u8::from(bit));
            if zeros >= 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            out.push(b);
        }
        out
    }

    fn encode(frames: usize, profile: VideoProfile) -> Vec<Vec<Vec<u8>>> {
        let (w, h) = (320usize, 240usize);
        let mut enc = video_engine::VideoEncoder::open(&VideoEncoderConfig {
            codec: VideoEncoderCodec::X264,
            width: w as u32,
            height: h as u32,
            fps_num: 25,
            fps_den: 1,
            gop_size: 10,
            max_b_frames: 0,
            tune: String::new(),
            preset: VideoPreset::Veryfast,
            profile,
            global_header: false,
            ..VideoEncoderConfig::default()
        })
        .unwrap();
        let mut aus = Vec::new();
        for i in 0..frames {
            let y: Vec<u8> =
                (0..w * h).map(|k| (((k % w + 3 * i) * 7 + (k / w) * 13) % 200) as u8 + 20).collect();
            let c = vec![128u8; w / 2 * h / 2];
            aus.extend(enc.encode_frame(&y, w, &c, w / 2, &c, w / 2, Some(i as i64)).unwrap());
        }
        aus.extend(enc.flush().unwrap());
        aus.iter().map(|f| crate::engine::ts_demux::split_annex_b_nalus(&f.data)).collect()
    }

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for n in nals {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(n);
        }
        out
    }

    /// Decode every sample, the init's parameter sets in front of the first.
    fn decoded(param_sets: &[&[u8]], samples: &[Vec<Vec<u8>>]) -> usize {
        let mut dec = video_engine::VideoDecoder::open(video_codec::VideoCodec::H264).unwrap();
        let mut frames = 0;
        let mut take = |dec: &mut video_engine::VideoDecoder| {
            while dec.receive_frame().is_ok() {
                frames += 1;
            }
        };
        for (i, sample) in samples.iter().enumerate() {
            let mut nals: Vec<&[u8]> = if i == 0 { param_sets.to_vec() } else { Vec::new() };
            nals.extend(sample.iter().map(Vec::as_slice));
            let _ = dec.send_packet(&annex_b(&nals));
            take(&mut dec);
        }
        let _ = dec.send_flush();
        take(&mut dec);
        frames
    }

    #[test]
    fn an_init_missing_a_referenced_pps_is_the_failure_this_fixes() {
        let mut aus = encode(30, VideoProfile::Auto);
        assert_eq!(aus.len(), 30);
        let mut injected = None;
        for au in &mut aus {
            if let Some(at) = au.iter().position(|n| n[0] & 0x1F == 8) {
                assert_eq!(BitReader::new(&au[at][1..]).ue(), Some(0), "fixture: x264 numbers its PPS 0");
                let pps1 = recode_ue(&au[at], 0, 1);
                assert_eq!(BitReader::new(&pps1[1..]).ue(), Some(1));
                au.insert(at + 1, pps1.clone());
                injected = Some((au[at].clone(), pps1));
            }
        }
        let (pps0, pps1) = injected.expect("fixture: x264 sends its PPS in-band");

        let mut out = Out::new(VideoCodec::H264);
        for au in &aus {
            let idr = au.iter().any(|n| n[0] & 0x1F == 5);
            out.feed(au.clone(), idr);
        }
        let sets = out.track().param_sets.clone();
        let carried: Vec<Vec<u8>> = sets.pps.iter().map(|p| p.nal.clone()).collect();
        assert_eq!(carried, vec![pps0.clone(), pps1.clone()]);
        assert_eq!(out.generation(), 0);

        // What the segments carry: the source's NALs without parameter sets.
        let samples: Vec<Vec<Vec<u8>>> = aus.iter().map(|au| nalu::filter_frame_nalus_h264(au)).collect();
        let sps = &sets.sps[0].nal;
        assert_eq!(
            decoded(&[sps, &pps0, &pps1], &samples),
            30,
            "every picture decodes against the full init"
        );
        assert_eq!(decoded(&[sps, &pps1], &samples), 0, "an init with only the last PPS decodes nothing");
    }

    /// BTS204's shape, decoded. x264 codes a Baseline (CAVLC) stream, an IDR
    /// every ten pictures each carrying SPS0 and PPS0. PPS1 — PPS0 re-coded
    /// under id 1 — is sent once, in P picture 13, and from there every P
    /// picture's slice names it (re-coded too, which CAVLC allows bit for
    /// bit), in that GOP and every GOP after, none re-sending it. The output
    /// rotates once, at IDR 20, to an init carrying both, and against it
    /// every picture from there decodes; against the generation-0 init — the
    /// init this output used to keep for life — none naming PPS1 does.
    #[test]
    fn a_pps_sent_only_between_idrs_decodes_from_the_next_init() {
        let mut aus = encode(40, VideoProfile::Baseline);
        assert_eq!(aus.len(), 40);
        let is_idr = |au: &[Vec<u8>]| au.iter().any(|n| n[0] & 0x1F == 5);
        let idrs: Vec<usize> = (0..40).filter(|&i| is_idr(&aus[i])).collect();
        assert_eq!(idrs, vec![0, 10, 20, 30], "fixture: x264's GOP");
        let pps0 = aus[0].iter().find(|n| n[0] & 0x1F == 8).expect("fixture: an in-band PPS").clone();
        assert_eq!(BitReader::new(&pps0[1..]).ue(), Some(0), "fixture: x264 numbers its PPS 0");
        let pps1 = recode_ue(&pps0, 0, 1);
        for (i, au) in aus.iter_mut().enumerate() {
            if i < 13 || idrs.contains(&i) {
                continue;
            }
            for nal in au.iter_mut().filter(|n| n[0] & 0x1F == 1) {
                *nal = recode_ue(nal, 2, 1);
                assert_eq!(slice_pps(VideoCodec::H264, nal), Some(1));
            }
            if i == 13 {
                au.insert(0, pps1.clone());
            }
        }

        let mut out = Out::new(VideoCodec::H264);
        let mut gen0 = None;
        for (i, au) in aus.iter().enumerate() {
            out.feed(au.clone(), idrs.contains(&i));
            if i == 19 {
                gen0 = Some(out.track().param_sets.clone());
            }
        }
        let gen0 = gen0.unwrap();
        let gen1 = out.track().param_sets.clone();
        assert_eq!(out.run.inits, vec![(0, vec![0]), (1, vec![0, 1])], "one rotation, at IDR 20");
        assert_eq!(out.undecodable(), vec![(0, 0, 1); 7], "pictures 13-19, against generation 0");

        let init = |sets: &ParamSets| -> Vec<Vec<u8>> {
            sets.sps.iter().chain(&sets.pps).map(|s| s.nal.clone()).collect()
        };
        let (init0, init1) = (init(&gen0), init(&gen1));
        fn refs(v: &[Vec<u8>]) -> Vec<&[u8]> {
            v.iter().map(Vec::as_slice).collect()
        }
        let samples: Vec<Vec<Vec<u8>>> = aus.iter().map(|au| nalu::filter_frame_nalus_h264(au)).collect();
        assert_eq!(decoded(&refs(&init1), &samples[20..]), 20, "every picture from IDR 20 on");
        assert_eq!(decoded(&refs(&init0), &samples[10..20]), 3, "GOP 1 up to PPS1, and no further");
        assert_eq!(decoded(&refs(&init0), &samples[20..]), 2, "the init kept for life: the IDRs alone");
    }
}
