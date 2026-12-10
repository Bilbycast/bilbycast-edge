// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The CMAF output's AAC track as a player reads it — the `esds`
//! AudioSpecificConfig and the raw access units in the samples — for a
//! PCE-signalled source (edge#210 item 3), for a re-encode (the encoder's
//! ADTS header used to stay in every sample, and an HE-AAC track to announce
//! the output rate under AAC-LC), and across an input switch whose new
//! audio lands behind the old (edge#212 item 2).

use super::*;
use crate::engine::ts_test_fixtures::{aac_program_ts, pce_signalled_adts, sine_aac_lc_frames};
// Used by the fdk-aac tests below alone (`he_aac_adts` is built with the fdk
// encoder).
#[cfg(feature = "fdk-aac")]
use crate::engine::{aac_config::AacConfig, ts_test_fixtures::he_aac_adts};
use crate::manager::events::Event;

fn config(audio_encode: Option<serde_json::Value>) -> CmafOutputConfig {
    let mut cfg = serde_json::json!({
        "id": "o",
        "name": "o",
        "ingest_url": "https://origin.invalid/live",
        "segment_duration_secs": 1.0,
    });
    if let Some(ae) = audio_encode {
        cfg["audio_encode"] = ae;
    }
    serde_json::from_value(cfg).unwrap()
}

/// An output's state with the re-encoder the output would build for
/// `config`.
fn new_state(config: &CmafOutputConfig) -> CmafState {
    let mut state = CmafState::new();
    if let Some(ae) = &config.audio_encode {
        let reenc = AudioReencoder::new(ae, config.transcode.as_ref(), &CancellationToken::new(), "o", "f")
            .expect("the re-encoder");
        state.audio_reencoder = Some(reenc);
    }
    state
}

/// `ts` demuxed and every AAC frame handed to [`handle_audio_frame`] as the
/// output loop hands it, and every stream discontinuity to the audio as
/// `handle_frame` hands it; whether the track existed after each frame
/// appended to `built`.
fn feed(
    state: &mut CmafState,
    demux: &mut TsDemuxer,
    ts: &[u8],
    config: &CmafOutputConfig,
    events: &EventSender,
    built: &mut Vec<bool>,
) {
    for pkt in ts.chunks(188) {
        for f in demux.demux(pkt) {
            match f {
                DemuxedFrame::Aac { data, pts, config: source } => {
                    handle_audio_frame(state, demux, config, &data, pts, source, events, "f");
                    built.push(state.audio_seg.is_some());
                }
                DemuxedFrame::Discontinuity => arm_audio_switch(state, &config.id),
                _ => {}
            }
        }
    }
}

/// [`feed`] from a fresh state: the state, whether the track existed after
/// each frame, and the events raised.
fn run(ts: &[u8], config: &CmafOutputConfig) -> (CmafState, Vec<bool>, Vec<Event>) {
    let mut state = new_state(config);
    let (events, mut rx) = crate::manager::events::event_channel();
    let mut demux = TsDemuxer::new(None);
    let mut built = Vec::new();
    feed(&mut state, &mut demux, ts, config, &events, &mut built);
    let raised = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    (state, built, raised)
}

/// The track's AudioSpecificConfig and its buffered samples' bodies.
#[cfg(feature = "fdk-aac")]
fn track_and_samples(state: &mut CmafState) -> (Vec<u8>, u16, Vec<Vec<u8>>) {
    let seg = state.audio_seg.as_mut().expect("an audio track");
    let asc = seg.track.aac_asc().expect("an AAC track").to_vec();
    let channels = seg.track.channels;
    let (_, _, samples) = seg.take_pending_samples(u64::MAX).expect("samples");
    (asc, channels, samples.into_iter().map(|s| s.data).collect())
}

/// Every sample decodes in fdk set up from `asc` alone, to `channels` at
/// 48 kHz, `samples` a channel from the first that reaches that format —
/// among the first 8, as an HE-AAC decoder may start on its core — and none
/// opens on an ADTS sync. The number of samples.
#[cfg(feature = "fdk-aac")]
fn assert_decodes(asc: &[u8], bodies: &[Vec<u8>], channels: usize, samples: usize) -> usize {
    let mut dec = aac_audio::AacDecoder::open_raw(asc).expect("a decoder from the esds alone");
    let mut steady = None;
    for (i, b) in bodies.iter().enumerate() {
        assert!(
            !(b.len() >= 2 && b[0] == 0xFF && b[1] & 0xF0 == 0xF0),
            "sample {i}: an ADTS header inside the sample: {:02x?}",
            &b[..b.len().min(7)]
        );
        let pcm = dec.decode_frame(b).unwrap_or_else(|e| panic!("sample {i} does not decode: {e}"));
        let rate = dec.stream_info().map_or(0, |si| si.sample_rate);
        if steady.is_none() && (rate, pcm.planar.len()) == (48_000, channels) {
            steady = Some(i);
        }
        if steady.is_some() {
            assert_eq!((rate, pcm.planar.len(), pcm.frame_size), (48_000, channels, samples), "sample {i}");
        }
    }
    let first = steady.expect("no sample decodes to the format");
    assert!(first < 8, "the format only from sample {first}");
    bodies.len()
}

fn errors_raised(raised: &[Event]) -> Vec<String> {
    raised.iter().map(|e| e.message.clone()).collect()
}

/// edge#210 item 3, CMAF passthrough: a PCE-signalled source (channel
/// configuration 0, the PCE in frame 5 and every 12th after it) builds no
/// track until its first PCE, then one whose `esds` carries it, and every
/// frame from there goes into the samples as it came, PCE or not — all
/// decodable from the `esds` alone. It used to build the two-byte
/// configuration from the first frame: an init no decoder opens.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_pce_signalled_source_waits_for_its_pce_and_carries_it_in_the_init() {
    let sine = sine_aac_lc_frames();
    let looped: Vec<&[u8]> = sine.iter().cycle().take(40).copied().collect();
    let adts = pce_signalled_adts(&looped, 5, 12);
    let (mut state, built, raised) = run(&aac_program_ts(&adts), &config(None));
    assert_eq!(built.iter().position(|&b| b), Some(5), "the track from the first PCE");
    assert!(raised.is_empty(), "{:?}", errors_raised(&raised));
    let (asc, channels, bodies) = track_and_samples(&mut state);
    let mut raw = Vec::new();
    let mut off = 0;
    while off + 7 <= adts.len() {
        let len = (usize::from(adts[off + 3] & 0x03) << 11) | (usize::from(adts[off + 4]) << 3) | (usize::from(adts[off + 5]) >> 5);
        raw.push(adts[off + 7..off + len].to_vec());
        off += len;
    }
    let want = AacConfig::from_adts(1, 3, 0, &raw[5]).expect("frame 5's PCE");
    assert_eq!(asc, want.audio_specific_config(), "the PCE in the esds");
    assert_eq!(channels, 2);
    assert_eq!(bodies, raw[5..], "every frame from the first PCE, as it came");
    assert_decodes(&asc, &bodies, 2, 1_024);
}

/// A PCE-signalled source that never carries its PCE builds no track and
/// says so once, after five seconds of its audio: Warning
/// `aac_channel_layout_missing`, output-scoped.
#[test]
fn a_pce_signalled_source_without_its_pce_is_held_back_and_reported() {
    let sine = sine_aac_lc_frames();
    let looped: Vec<&[u8]> = sine.iter().cycle().take(300).copied().collect();
    let adts = pce_signalled_adts(&looped, usize::MAX, 1);
    let (state, built, raised) = run(&aac_program_ts(&adts), &config(None));
    assert!(state.audio_seg.is_none() && !built.iter().any(|&b| b), "no track");
    let codes: Vec<&serde_json::Value> = raised.iter().filter_map(|e| e.details.as_ref()).map(|d| &d["error_code"]).collect();
    assert_eq!(codes, ["aac_channel_layout_missing"], "said once: {:?}", errors_raised(&raised));
    assert_eq!(raised[0].output_id.as_deref(), Some("o"));
}

/// The same source re-encoded (`audio_encode`): its decoder is built from
/// the configuration with the PCE once one has arrived, and the frames
/// before it are held back quietly. It used to fail to open a decoder for
/// channel configuration 0 and raise an `audio_encode` Warning on every
/// frame, carrying no audio.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_pce_signalled_source_is_re_encoded() {
    let sine = sine_aac_lc_frames();
    let looped: Vec<&[u8]> = sine.iter().cycle().take(60).copied().collect();
    let adts = pce_signalled_adts(&looped, 5, 12);
    let (mut state, _, raised) = run(&aac_program_ts(&adts), &config(Some(serde_json::json!({ "codec": "aac_lc" }))));
    assert!(raised.is_empty(), "{:?}", errors_raised(&raised));
    let (asc, channels, bodies) = track_and_samples(&mut state);
    assert_eq!((asc, channels), (vec![0x11, 0x90], 2), "AAC-LC 48 kHz stereo");
    let n = assert_decodes(&[0x11, 0x90], &bodies, 2, 1_024);
    assert!(n >= 45, "{n} samples");
}

/// A re-encode's track is what the encoder's first frame says it emits, and
/// each sample is the bare access unit: AAC-LC at 48 kHz stereo; HE-AAC v1
/// at its 24 kHz core, SBR implicit; v2 at its mono core, PS implicit — as a
/// passed-through HE-AAC source's track says. Each sample used to keep the
/// encoder's ADTS header, and every target announce 48 kHz AAC-LC at the
/// output's channel count — for HE-AAC, a core twice its real rate.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_re_encode_carries_raw_access_units_under_the_encoders_own_configuration() {
    let sine = sine_aac_lc_frames();
    let looped: Vec<&[u8]> = sine.iter().cycle().take(100).copied().collect();
    let adts: Vec<u8> = looped.concat();
    for (codec, asc, samples, at_least) in
        [("aac_lc", [0x11, 0x90], 1_024, 90), ("he_aac_v1", [0x13, 0x10], 2_048, 45), ("he_aac_v2", [0x13, 0x08], 2_048, 45)]
    {
        let (mut state, _, raised) = run(&aac_program_ts(&adts), &config(Some(serde_json::json!({ "codec": codec }))));
        assert!(raised.is_empty(), "{codec}: {:?}", errors_raised(&raised));
        let (got, channels, bodies) = track_and_samples(&mut state);
        assert_eq!(got, asc, "{codec}: the esds");
        assert_eq!(channels, u16::from(asc[1] >> 3 & 0x0F), "{codec}: the core's channels");
        let n = assert_decodes(&got, &bodies, 2, samples);
        assert!(n >= at_least, "{codec}: {n} samples");
    }
}

/// An HE-AAC v1 re-encode of an HE-AAC v2 source: the same, through the
/// decoder's SBR / PS output.
#[cfg(feature = "fdk-aac")]
#[test]
fn an_he_aac_source_re_encoded_carries_raw_access_units() {
    let (mut state, _, raised) =
        run(&aac_program_ts(&he_aac_adts(true)), &config(Some(serde_json::json!({ "codec": "he_aac_v1" }))));
    assert!(raised.is_empty(), "{:?}", errors_raised(&raised));
    let (asc, _, bodies) = track_and_samples(&mut state);
    assert_eq!(asc, [0x13, 0x10], "HE-AAC v1: AAC-LC at the 24 kHz core, stereo");
    assert_decodes(&asc, &bodies, 2, 2_048);
}

/// [`crate::engine::ts_test_fixtures::rate_switch_frames`] as a TS: a
/// source switching from 48 kHz to 44.1 kHz AAC-LC under a running output.
#[cfg(feature = "fdk-aac")]
fn rate_switch_ts() -> Vec<u8> {
    let (frames, _) = crate::engine::ts_test_fixtures::rate_switch_frames(40);
    let refs: Vec<(u64, &[u8])> = frames.iter().map(|(pts, f)| (*pts, f.as_slice())).collect();
    crate::engine::ts_test_fixtures::aac_program_ts_timed(&refs)
}

/// A re-encode follows a change of the source's AAC configuration: its
/// decoder is rebuilt for the new one — the 300 Hz tone after the switch
/// comes out at 300 Hz, not the 326 Hz a 44.1 kHz frame decoded as 48 kHz
/// gives — and the encoder, and so the track, stay as they were, with no
/// error raised. The decoder set up for the first configuration used to be
/// kept for the life of the output.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_re_encode_follows_a_change_of_the_sources_configuration() {
    use crate::engine::ts_test_fixtures::tone_power;
    let (mut state, _, raised) = run(&rate_switch_ts(), &config(Some(serde_json::json!({ "codec": "aac_lc" }))));
    assert!(raised.is_empty(), "{:?}", errors_raised(&raised));
    let (asc, _, bodies) = track_and_samples(&mut state);
    assert_eq!(asc, [0x11, 0x90], "the encoder's configuration throughout");
    let n = assert_decodes(&asc, &bodies, 2, 1_024);
    assert!(n >= 80, "{n} frames re-encoded");
    let mut dec = aac_audio::AacDecoder::open_raw(&asc).expect("decoder");
    let left: Vec<f32> = bodies.iter().flat_map(|b| dec.decode_frame(b).expect("decodes").planar.swap_remove(0)).collect();
    let tail = &left[left.len() - 24 * 1_024..];
    let (at_300, at_326) = (tone_power(tail, 300.0, 48_000), tone_power(tail, 300.0 * 48_000.0 / 44_100.0, 48_000));
    assert!(at_300 > 10.0 * at_326, "300 Hz {at_300:.0}, 326 Hz {at_326:.0}: decoded at the wrong rate");
}

/// Passed through, the same change cannot be followed — the init describes
/// the first configuration for the life of the output, and audio of the new
/// one buffered before the next IDR would go out under it — so it is said,
/// once: Warning `aac_config_changed`, naming both configurations. It used
/// to change silently.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_passed_through_change_of_configuration_is_reported_once() {
    let (mut state, _, raised) = run(&rate_switch_ts(), &config(None));
    let codes: Vec<&serde_json::Value> = raised.iter().filter_map(|e| e.details.as_ref()).map(|d| &d["error_code"]).collect();
    assert_eq!(codes, ["aac_config_changed"], "said once: {:?}", errors_raised(&raised));
    let d = raised[0].details.as_ref().unwrap();
    assert_eq!((d["from"].as_str(), d["to"].as_str()), (Some("AOT 2, 48000 Hz, 2 ch"), Some("AOT 2, 44100 Hz, 2 ch")));
    assert_eq!(raised[0].output_id.as_deref(), Some("o"));
    let (asc, _, _) = track_and_samples(&mut state);
    assert_eq!(asc, [0x11, 0x90], "the track the init describes");
}

// ── An input switch whose new audio lands behind the old (edge#212 item 2) ──

/// One AAC-LC frame at 48 kHz, 90 kHz; the same, in the track's ticks.
const FRAME_90K: u64 = 1_920;
const FRAME_TS: u64 = 1_024;

/// A whole ADTS frame's raw access unit, as the demuxer hands it on.
fn raw_au(adts: &[u8]) -> &[u8] {
    &adts[if adts[1] & 0x01 == 1 { 7 } else { 9 }..]
}

/// What is buffered for the track, as one fragment would carry it: each
/// sample's decode time (track ticks), duration and body.
fn buffered(state: &mut CmafState) -> Vec<(u64, u64, Vec<u8>)> {
    let seg = state.audio_seg.as_mut().expect("an audio track");
    rows(seg.take_pending_samples(u64::MAX).expect("samples"))
}

/// A fragment's audio as [`buffered`] gives it.
fn rows((_, base, samples): (u64, u64, Vec<Sample>)) -> Vec<(u64, u64, Vec<u8>)> {
    let mut at = base;
    samples
        .into_iter()
        .map(|x| {
            let row = (at, u64::from(x.duration), x.data);
            at += row.1;
            row
        })
        .collect()
}

/// A 90 kHz time in the 48 kHz track's ticks.
fn ts_of(pts: u64) -> u64 {
    pts * 48_000 / 90_000
}

/// Source A: the sine fixture (1 kHz on the left) at 48 kHz, `n` frames
/// from PTS 90 000.
fn source_a(n: u64) -> Vec<(u64, &'static [u8])> {
    let sine = sine_aac_lc_frames();
    (0..n).map(|k| (90_000 + k * FRAME_90K, sine[k as usize % sine.len()])).collect()
}

/// edge#212 item 2, passthrough: at an input switch whose new audio lands
/// 400 ms behind the old (the two sources' audio leading their pictures by
/// different amounts), the new source's audio goes in from its first frame
/// at its own time, and the old source's unpublished audio from there on is
/// replaced. Nothing is shifted: the junction is the last kept old frame
/// stated short — an overlap, never a gap. Every new frame up to the old
/// source's last one used to be dropped as a step back (19 frames here) —
/// the new source's first 400 ms missing while the old one's tail played on.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_switch_whose_audio_lands_behind_carries_the_new_head_from_its_first_frame() {
    use crate::engine::ts_test_fixtures::{aac_lc_adts, aac_program_ts_switch, split_adts};
    let a = source_a(94);
    let a_last = a[93].0;
    let b_adts = aac_lc_adts(48_000, 2, 60);
    let head = a_last - 36_000;
    let b: Vec<(u64, &[u8])> =
        split_adts(&b_adts).into_iter().enumerate().map(|(k, f)| (head + k as u64 * FRAME_90K, f)).collect();
    let (mut state, _, raised) = run(&aac_program_ts_switch(&a, &b), &config(None));
    assert!(raised.is_empty(), "{:?}", errors_raised(&raised));
    let counts = state.audio_switch_counts;
    let track = buffered(&mut state);

    // Source A's frames before the new head (k = 0..=74), then every one of
    // B's, the first at the head's own decode time.
    let kept_a = a.iter().take_while(|(pts, _)| *pts < head).count();
    assert_eq!(kept_a, 75);
    assert_eq!(track.len(), kept_a + b.len(), "the new source whole, from its first frame");
    for (i, (dts, _, body)) in track.iter().enumerate() {
        let (pts, adts) = if i < kept_a { a[i] } else { b[i - kept_a] };
        assert_eq!(body.as_slice(), raw_au(adts), "sample {i}");
        assert_eq!(*dts, ts_of(pts), "sample {i} at its own time");
    }
    assert!(track.windows(2).all(|w| w[1].0 > w[0].0), "decode times move forward");
    for (i, (_, dur, _)) in track.iter().enumerate() {
        if i == kept_a - 1 {
            assert!(*dur > 0 && *dur < FRAME_TS, "the junction: the last old frame stated short, {dur}");
        } else {
            assert_eq!(*dur, FRAME_TS, "sample {i}");
        }
    }
    let (first, _, _) = track[0];
    let end: u64 = first + track.iter().map(|t| t.1).sum::<u64>();
    assert_eq!(end, ts_of(b[59].0) + FRAME_TS, "no gap");
    assert_eq!(
        counts,
        AudioSwitchCounts { switches: 1, trimmed_90k: 19 * FRAME_90K, dropped_90k: 0, overlap_dropped_90k: 0 },
        "the old source's 19 unpublished frames past the head replaced"
    );
    assert!(state.audio_switch.is_none(), "settled once the new audio landed");
}

/// Audio already handed out for a fragment is not withdrawn: the new
/// source's frames behind the end of it are dropped (and counted), and the
/// first at or past it goes in, trimming the old source's unpublished audio
/// from there. The junction steps forward by less than a frame, so Chrome's
/// MSE sees no discontinuity (the next decode time no more than twice the
/// previous frame's stated duration on).
#[cfg(feature = "fdk-aac")]
#[test]
fn a_switch_behind_what_was_published_joins_at_the_published_end() {
    use crate::engine::ts_test_fixtures::{aac_lc_adts, aac_program_ts_switch, split_adts};
    let cfg = config(None);
    let a = source_a(94);
    let a_last = a[93].0;
    let b_adts = aac_lc_adts(48_000, 2, 60);
    let head = a_last - 36_000;
    let b: Vec<(u64, &[u8])> =
        split_adts(&b_adts).into_iter().enumerate().map(|(k, f)| (head + k as u64 * FRAME_90K, f)).collect();
    let ts = aac_program_ts_switch(&a, &b);
    // Split at the second PAT: A's part, then the switch and B's.
    let second_pat = ts.chunks(188).enumerate().filter(|(_, p)| p[1] & 0x1F == 0 && p[2] == 0).nth(1).unwrap().0;
    let mut state = new_state(&cfg);
    let (events, _rx) = crate::manager::events::event_channel();
    let mut demux = TsDemuxer::new(None);
    feed(&mut state, &mut demux, &ts[..second_pat * 188], &cfg, &events, &mut Vec::new());
    // A video segment closes 200 ms before A's last frame: frames 0..=83 go
    // out, and frame 84 is where they end.
    let boundary = ts_of(a_last - 18_000);
    let (_, _, published) = state.audio_seg.as_mut().unwrap().take_pending_samples(boundary).expect("a fragment");
    assert_eq!(published.len(), 84);
    let published_end = ts_of(a[84].0);
    feed(&mut state, &mut demux, &ts[second_pat * 188..], &cfg, &events, &mut Vec::new());

    let counts = state.audio_switch_counts;
    let track = buffered(&mut state);
    // B's frames 0..=9 sit behind the published end and are dropped; frame
    // 10 lands, old frame 84 kept before it (stated short), 85..=93 replaced.
    let joined = b.iter().position(|(pts, _)| ts_of(*pts) >= published_end).unwrap();
    assert_eq!(joined, 10);
    assert_eq!(track[0].0, published_end, "the next fragment carries on where the last ended");
    assert_eq!(track[0].2.as_slice(), raw_au(a[84].1));
    assert!(track[0].1 > 0 && track[0].1 < FRAME_TS, "the junction: {}", track[0].1);
    assert!(track[1].0 - track[0].0 <= 2 * track[0].1, "no MSE discontinuity at the junction");
    assert_eq!(track.len(), 1 + b.len() - joined);
    for (i, (dts, dur, body)) in track.iter().enumerate().skip(1) {
        let (pts, adts) = b[joined + i - 1];
        assert_eq!((*dts, body.as_slice()), (ts_of(pts), raw_au(adts)), "sample {i}");
        assert_eq!(*dur, FRAME_TS, "sample {i}");
    }
    assert_eq!(
        counts,
        AudioSwitchCounts {
            switches: 1,
            trimmed_90k: 9 * FRAME_90K,
            dropped_90k: 10 * FRAME_90K,
            overlap_dropped_90k: 0
        }
    );
}

/// edge#212 item 2, review round 3: a segment closed between the switch and
/// the new source's first audio frame — at the new source's first
/// random-access point, whose picture leads its audio by more than the old
/// source's did, so the boundary lies past the old audio's whole tail —
/// stops short of the second behind where the audio was at the switch,
/// which the new audio can land anywhere in. It published the whole tail,
/// and the new source's first 400 ms were dropped behind it. Not once the
/// new source's video has run a second without its audio
/// (`SWITCH_AUDIO_WAIT_90K`), nor once the new audio has come (here,
/// ahead), nor where the segment ends its init generation (a change of
/// parameter sets cut it, so the next fragment opens behind an
/// `#EXT-X-DISCONTINUITY`, where held audio would lead its picture); audio
/// laid since the switch that is not the new source's — `silent_fallback`'s
/// silence, buffered as `buffer_audio_frames` alone — holds it no less.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_segment_closed_before_the_new_audio_leaves_the_old_tail_to_trim() {
    use crate::engine::ts_test_fixtures::{aac_lc_adts, aac_program_ts_switch, split_adts};
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Case {
        Held,
        SilenceLaid,
        WaitedOut,
        GenerationEnds,
        AudioAhead,
    }
    for case in [Case::Held, Case::SilenceLaid, Case::WaitedOut, Case::GenerationEnds, Case::AudioAhead] {
        let cfg = config(None);
        let a = source_a(94);
        let a_last = a[93].0;
        let b_adts = aac_lc_adts(48_000, 2, 60);
        let head = if case == Case::AudioAhead { a_last + FRAME_90K } else { a_last - 36_000 };
        let b: Vec<(u64, &[u8])> =
            split_adts(&b_adts).into_iter().enumerate().map(|(k, f)| (head + k as u64 * FRAME_90K, f)).collect();
        let ts = aac_program_ts_switch(&a, &b);
        // Up to the switch's PAT and PMT: A's audio, and the discontinuity.
        let psi_end =
            ts.chunks(188).enumerate().filter(|(_, p)| p[1] & 0x1F == 0 && p[2] == 0).nth(1).unwrap().0 + 2;
        let mut state = new_state(&cfg);
        let (events, _rx) = crate::manager::events::event_channel();
        let mut demux = TsDemuxer::new(None);
        feed(&mut state, &mut demux, &ts[..psi_end * 188], &cfg, &events, &mut Vec::new());
        assert_eq!(state.audio_switch.expect("armed").at_90k, a_last);
        if case == Case::WaitedOut {
            // The new source's video, a second of it and no audio.
            note_switch_video(&mut state, 5_000);
            note_switch_video(&mut state, 5_000 + SWITCH_AUDIO_WAIT_90K);
        }
        if case == Case::SilenceLaid {
            buffer_audio_frames(&mut state, &cfg, vec![(raw_au(a[0].1).to_vec(), a_last + FRAME_90K)]);
        }
        let mut b_part = &ts[psi_end * 188..];
        if case == Case::AudioAhead {
            // The new audio's first frame, before the segment closes.
            let first = b_part.chunks(188).skip(1).position(|p| p[1] & 0x40 != 0).unwrap() + 1;
            feed(&mut state, &mut demux, &b_part[..first * 188], &cfg, &events, &mut Vec::new());
            b_part = &b_part[first * 188..];
        }
        // A segment closes, its boundary past everything buffered.
        let generation_ends = case == Case::GenerationEnds;
        let published = rows(take_fragment_audio(&mut state, u64::MAX / 2, generation_ends).expect("a fragment"));
        let published_end = published.last().map(|t| t.0 + t.1).unwrap();
        feed(&mut state, &mut demux, b_part, &cfg, &events, &mut Vec::new());
        let counts = state.audio_switch_counts;
        let track: Vec<_> = published.into_iter().chain(buffered(&mut state)).collect();
        assert!(track.windows(2).all(|w| w[1].0 > w[0].0), "{case:?}: decode times move forward");
        match case {
            Case::Held | Case::SilenceLaid => {
                assert!(published_end <= ts_of(a_last - 90_000), "the second behind the switch left unpublished");
                assert!(published_end > ts_of(a_last - 90_000) - FRAME_TS, "and no more");
                let kept_a = a.iter().take_while(|(pts, _)| *pts < head).count();
                assert_eq!(track.len(), kept_a + b.len(), "the new source whole, from its first frame");
                assert_eq!(track[kept_a].0, ts_of(head));
                assert_eq!(track[kept_a].2.as_slice(), raw_au(b[0].1));
                // The silence laid past the old tail is trimmed with it.
                let trimmed = if case == Case::Held { 19 } else { 20 };
                assert_eq!(
                    counts,
                    AudioSwitchCounts { switches: 1, trimmed_90k: trimmed * FRAME_90K, ..Default::default() }
                );
            }
            Case::WaitedOut | Case::GenerationEnds => {
                assert_eq!(published_end, ts_of(a_last) + FRAME_TS, "{case:?}: the whole tail");
                let joined = b.iter().position(|(pts, _)| *pts > a_last).unwrap();
                assert_eq!(counts.dropped_90k, joined as u64 * FRAME_90K, "{case:?}: joined at the published end");
            }
            Case::AudioAhead => {
                assert_eq!(published_end, ts_of(head) + FRAME_TS, "nothing held once the new audio came");
                assert_eq!(counts, AudioSwitchCounts::default());
                assert_eq!(track.len(), a.len() + b.len());
            }
        }
    }
}

/// Only a switch arms the trim. A frame 300 ms behind what is buffered with
/// no discontinuity before it — a stray stamp — is dropped as it always was
/// and nothing buffered is touched; so is one after a switch whose audio has
/// run on a second and more past where it was when the switch came.
#[test]
fn a_step_back_without_a_switch_is_still_dropped() {
    use crate::engine::ts_test_fixtures::{aac_program_ts_switch, aac_program_ts_timed};
    let mut a = source_a(60);
    let stray = a[40].0 - 27_000;
    a.insert(41, (stray, a[3].1));
    let (mut state, _, _) = run(&aac_program_ts_timed(&a), &config(None));
    assert_eq!(
        state.audio_switch_counts,
        AudioSwitchCounts { overlap_dropped_90k: FRAME_90K, ..Default::default() }
    );
    let track = buffered(&mut state);
    let want: Vec<u64> = a.iter().map(|(pts, _)| *pts).filter(|&pts| pts != stray).map(ts_of).collect();
    assert_eq!(track.iter().map(|t| t.0).collect::<Vec<_>>(), want, "the stray dropped, nothing else");

    // A switch, then 1.2 s of audio carrying straight on: the switch is
    // settled, and a stray 300 ms back is dropped the same.
    let a = source_a(30);
    let next = a[29].0 + FRAME_90K;
    let mut b: Vec<(u64, &[u8])> = (0..63).map(|k| (next + k * FRAME_90K, a[k as usize % 30].1)).collect();
    let stray = b[62].0 - 27_000;
    b.push((stray, a[3].1));
    b.push((b[62].0 + FRAME_90K, a[4].1));
    let (mut state, _, _) = run(&aac_program_ts_switch(&a, &b), &config(None));
    assert!(state.audio_switch.is_none(), "settled after a second of forward audio");
    assert_eq!(
        state.audio_switch_counts,
        AudioSwitchCounts { overlap_dropped_90k: FRAME_90K, ..Default::default() }
    );
    let track = buffered(&mut state);
    assert_eq!(track.len(), 30 + 64);
    assert!(track.iter().all(|t| t.0 != ts_of(stray)));
}

/// Decode `track` (raw access units under `asc`) and lay each sample's left
/// channel down at its decode time, a later sample over an earlier: the
/// picture a player renders of it. The first sample's decode time and the
/// PCM.
#[cfg(feature = "fdk-aac")]
fn render_left(asc: &[u8], track: &[(u64, u64, Vec<u8>)]) -> (u64, Vec<f32>) {
    let mut dec = aac_audio::AacDecoder::open_raw(asc).expect("decoder");
    let base = track[0].0;
    let mut pcm = Vec::new();
    for (dts, _, body) in track {
        let left = dec.decode_frame(body).expect("decodes").planar.swap_remove(0);
        let at = (dts - base) as usize;
        if pcm.len() < at + left.len() {
            pcm.resize(at + left.len(), 0.0);
        }
        pcm[at..at + left.len()].copy_from_slice(&left);
    }
    (base, pcm)
}

/// edge#212 item 2, through `audio_encode`: the new audio landing 300 ms
/// behind is re-anchored on, not held back. The encoder runs the old
/// timeline out, the new audio follows at its own time — its first content
/// frame at the head's own decode time, the overlap partner a frame before
/// it — and the run-out past the partner is trimmed, so what plays from the
/// head on is the new source. The encoder held it back until it caught up
/// with its input (300 ms of the new source lost, the old one's 1 kHz
/// playing on) and then placed it at its input position, up to the 22 ms
/// slack off its own time.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_reencoded_switch_lands_the_new_audio_at_its_own_pts() {
    use crate::engine::ts_test_fixtures::{aac_lc_adts, aac_program_ts_switch, split_adts, tone_power};
    let a = source_a(60);
    let b_adts = aac_lc_adts(48_000, 2, 40);
    let head = a[59].0 + FRAME_90K - 27_000;
    let b: Vec<(u64, &[u8])> =
        split_adts(&b_adts).into_iter().enumerate().map(|(k, f)| (head + k as u64 * FRAME_90K, f)).collect();
    let (mut state, _, raised) =
        run(&aac_program_ts_switch(&a, &b), &config(Some(serde_json::json!({ "codec": "aac_lc" }))));
    assert!(raised.is_empty(), "{:?}", errors_raised(&raised));
    assert_eq!(state.audio_reencoder.as_ref().unwrap().skipped_90k, 0, "nothing held back");
    let counts = state.audio_switch_counts;
    assert_eq!((counts.switches, counts.dropped_90k, counts.overlap_dropped_90k), (1, 0, 0));
    assert!(counts.trimmed_90k > 27_000, "the old source's tail and the run-out replaced: {counts:?}");
    let asc = state.audio_seg.as_ref().unwrap().track.aac_asc().unwrap().to_vec();
    let track = buffered(&mut state);
    let bodies: Vec<Vec<u8>> = track.iter().map(|t| t.2.clone()).collect();
    assert_decodes(&asc, &bodies, 2, 1_024);

    assert!(track.windows(2).all(|w| w[1].0 > w[0].0), "decode times move forward");
    assert!(track.iter().all(|t| t.1 > 0 && t.1 <= FRAME_TS), "no gap anywhere");
    let content = track.iter().position(|t| t.0 == ts_of(head)).expect("a frame at the head's own time");
    assert_eq!(track[content - 1].0, ts_of(head - FRAME_90K), "its partner a frame before it");
    assert!(track[content - 2].1 < FRAME_TS, "the old audio stated short into the partner");
    assert!(track[content..].windows(2).all(|w| w[1].0 == w[0].0 + FRAME_TS), "the new audio contiguous");

    // What plays from the head on is the new source's 300 Hz, not A's 1 kHz.
    let (base, left) = render_left(&asc, &track);
    // Two frames in: the source's own encoder primed its first two.
    let from = (ts_of(head) - base + 2 * FRAME_TS) as usize;
    let window = &left[from..from + 4_800];
    let (at_300, at_1k) = (tone_power(window, 300.0, 48_000), tone_power(window, 1_000.0, 48_000));
    assert!(at_300 > 100.0 * at_1k, "300 Hz {at_300:.0}, 1 kHz {at_1k:.0}: the old source still playing");
}

/// The same switch where the new source is at another rate: the encoder is
/// rebuilt for it, and the rebuild's junction ([`encode::Splice`]) gives way
/// to the switch — the retired encoder's run-out goes out whole, the new
/// encoder's partner at its own stamp, and the segmenter trims the run-out
/// from the partner on. The junction's rule dropped every new frame at or
/// before the run-out's end, the partner among them.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_rate_change_at_a_switch_keeps_the_new_partner() {
    use crate::engine::ts_test_fixtures::{aac_program_ts_switch, rate_switch_frames, tone_power};
    let (frames, first) = rate_switch_frames(40);
    let a: Vec<(u64, &[u8])> = frames[..first].iter().map(|(pts, f)| (*pts, f.as_slice())).collect();
    let b: Vec<(u64, &[u8])> = frames[first..].iter().map(|(pts, f)| (pts - 27_000, f.as_slice())).collect();
    let head = b[0].0;
    let (mut state, _, raised) =
        run(&aac_program_ts_switch(&a, &b), &config(Some(serde_json::json!({ "codec": "aac_lc" }))));
    assert!(raised.is_empty(), "{:?}", errors_raised(&raised));
    assert_eq!(state.audio_reencoder.as_ref().unwrap().skipped_90k, 0, "nothing held back");
    assert_eq!(state.audio_switch_counts.switches, 1);
    let asc = state.audio_seg.as_ref().unwrap().track.aac_asc().unwrap().to_vec();
    let track = buffered(&mut state);
    let bodies: Vec<Vec<u8>> = track.iter().map(|t| t.2.clone()).collect();
    assert_decodes(&asc, &bodies, 2, 1_024);
    assert!(track.windows(2).all(|w| w[1].0 > w[0].0), "decode times move forward");
    assert!(track.iter().all(|t| t.1 > 0 && t.1 <= FRAME_TS + 1), "no gap anywhere");

    // The new encoder's first content frame lands within its resampler's
    // delay of the head, its partner a frame before it, and the new audio
    // runs on from there; the old audio before the partner is stated short
    // into it, and none of the run-out is left past it.
    let content = track
        .iter()
        .position(|t| t.0 <= ts_of(head) && ts_of(head) - t.0 < 128)
        .expect("the new audio's first content frame at the head");
    assert!(track[content].0.abs_diff(track[content - 1].0 + FRAME_TS) <= 1, "its partner a frame before it");
    assert!(track[content - 2].1 < FRAME_TS, "the old audio stated short into the partner");
    assert!(
        track[content..].windows(2).all(|w| w[1].0.abs_diff(w[0].0 + FRAME_TS) <= 1),
        "the new audio contiguous"
    );

    // The new source's 300 Hz plays from the head, decoded at the right rate.
    let (base, left) = render_left(&asc, &track);
    // Two frames in: the source's own encoder primed its first two.
    let from = (ts_of(head) - base + 2 * FRAME_TS) as usize;
    let window = &left[from..from + 4_800];
    let (at_300, at_1k) = (tone_power(window, 300.0, 48_000), tone_power(window, 1_000.0, 48_000));
    assert!(at_300 > 100.0 * at_1k, "300 Hz {at_300:.0}, 1 kHz {at_1k:.0}: the old source still playing");
}

// ── The re-encoder's re-anchor at a switch, as the segmenter can take it ──

/// One frame of steady PCM through the output's re-encoder at `pts`, as
/// `handle_other_audio_frame` hands a decoded source on, and what comes
/// back to the track; the stamps handed back.
#[cfg(feature = "fdk-aac")]
fn reencode(state: &mut CmafState, cfg: &CmafOutputConfig, pts: u64) -> Vec<u64> {
    reencode_batch(state, cfg, &[pts])
}

/// A re-encoding output that has taken `a` and been told of a switch: the
/// state and where its audio was when the switch came.
#[cfg(feature = "fdk-aac")]
fn reencoded_switch(cfg: &CmafOutputConfig, a: &[(u64, &[u8])]) -> (CmafState, u64) {
    use crate::engine::ts_test_fixtures::aac_program_ts_timed;
    let mut state = new_state(cfg);
    let (events, _rx) = crate::manager::events::event_channel();
    let mut demux = TsDemuxer::new(None);
    feed(&mut state, &mut demux, &aac_program_ts_timed(a), cfg, &events, &mut Vec::new());
    arm_audio_switch(&mut state, &cfg.id);
    let at = state.audio_switch.expect("armed: audio is buffered").at_90k;
    (state, at)
}

/// The track's decode times step on, each sample's duration within a frame
/// and no gap: `track` as a player reads it, from its first sample.
fn assert_contiguous(track: &[(u64, u64, Vec<u8>)]) {
    for (i, w) in track.windows(2).enumerate() {
        assert_eq!(w[0].0 + w[0].1, w[1].0, "sample {i} runs to the next");
    }
    assert!(track.iter().all(|t| t.1 > 0 && t.1 <= FRAME_TS), "every duration within a frame");
}

/// The new audio's first content frame at `content` (90 kHz) and its
/// overlap partner a frame before it, both in `track`, one after the other.
fn assert_partnered(track: &[(u64, u64, Vec<u8>)], content: u64) {
    let i = track.iter().position(|t| t.0 == ts_of(content)).expect("the new audio's first frame");
    assert_eq!(track[i - 1].0, ts_of(content - FRAME_90K), "its partner a frame before it");
}

/// edge#212 item 2, review round 1: a switch whose silent-fallback silence
/// runs a second on past where the audio was settles the segmenter's arm,
/// and the re-encoder's with it — the two are one arm. Armed alone, the
/// re-encoder re-anchored on the late new audio behind the silence, and the
/// segmenter, settled, dropped the overlap partner and the first new frames
/// as an overlap — the new audio joining on a frame without its partner,
/// ~21 ms garbled. Now the late audio is held back until it catches up with
/// the silence, exactly as with no switch.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_switch_settled_by_silence_holds_late_audio_back_as_before() {
    use crate::engine::ts_test_fixtures::aac_program_ts_timed;
    let mut runs = Vec::new();
    for switched in [false, true] {
        let cfg = config(Some(serde_json::json!({ "codec": "aac_lc", "silent_fallback": true })));
        let mut state = new_state(&cfg);
        let (events, _rx) = crate::manager::events::event_channel();
        let mut demux = TsDemuxer::new(None);
        feed(&mut state, &mut demux, &aac_program_ts_timed(&source_a(47)), &cfg, &events, &mut Vec::new());
        if switched {
            arm_audio_switch(&mut state, &cfg.id);
            assert!(state.audio_switch.is_some());
        }
        let at = state.last_audio_buffered_90k.unwrap();
        // The watchdog is wall-clock: nothing until its grace has elapsed.
        std::thread::sleep(std::time::Duration::from_millis(600));
        let reenc = state.audio_reencoder.as_mut().unwrap();
        let laid = reenc.encode_silence_if_needed(Some(at + 2 * 90_000)).unwrap();
        assert!(!laid.is_empty(), "silence laid");
        buffer_audio_frames(&mut state, &cfg, laid);
        assert!(state.audio_switch.is_none(), "settled on a second of silence");
        // The new audio 300 ms behind the end of the silence.
        let head = state.last_audio_buffered_90k.unwrap() - 27_000;
        assert!(head > at + 90_000);
        for k in 0..30 {
            reencode(&mut state, &cfg, head + k * FRAME_90K);
        }
        let skipped = state.audio_reencoder.as_ref().unwrap().skipped_90k;
        let counts = state.audio_switch_counts;
        let track: Vec<(u64, u64)> = buffered(&mut state).into_iter().map(|t| (t.0, t.1)).collect();
        runs.push((skipped, counts, track));
    }
    assert!(runs[0].0 > 0, "held back until it caught up with the silence");
    assert_eq!(runs[0].1, AudioSwitchCounts::default(), "nothing dropped");
    assert_eq!(runs[1], runs[0], "placed as with no switch");
}

/// A re-anchor's run-out can be what carries the audio a second past where
/// it was at the switch — here audio run on to just short of it, as
/// silence laid while the new source's audio is late does. The arm is held
/// until the re-anchor's overlap partner, a call later, has landed: settled
/// on the run-out, the partner behind it was dropped as an overlap.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_reanchor_whose_run_out_crosses_the_second_still_lands_its_partner() {
    let cfg = config(Some(serde_json::json!({ "codec": "aac_lc" })));
    let a = source_a(60);
    let (mut state, at) = reencoded_switch(&cfg, &a);
    let mut next = a[59].0 + FRAME_90K;
    while state.last_audio_buffered_90k.unwrap() + 2 * FRAME_90K < at + 90_000 {
        reencode(&mut state, &cfg, next);
        next += FRAME_90K;
    }
    assert!(state.audio_switch.is_some(), "not yet a second on");

    // The new audio 300 ms behind where the audio was at the switch.
    let head = at - 27_000;
    let run_out = reencode(&mut state, &cfg, head);
    assert!(run_out.iter().any(|&pts| pts >= at + 90_000), "the run-out crosses the second: {run_out:?}");
    assert!(state.audio_switch.is_some(), "held for the partner");
    assert_eq!(reencode(&mut state, &cfg, head + FRAME_90K), [head - FRAME_90K], "the partner");
    assert!(state.audio_switch.is_none(), "settled: the new audio landed");
    for k in 2..20 {
        reencode(&mut state, &cfg, head + k * FRAME_90K);
    }
    let counts = state.audio_switch_counts;
    assert_eq!((counts.switches, counts.dropped_90k, counts.overlap_dropped_90k), (1, 0, 0), "{counts:?}");
    let asc = state.audio_seg.as_ref().unwrap().track.aac_asc().unwrap().to_vec();
    let track = buffered(&mut state);
    assert_contiguous(&track);
    assert_partnered(&track, head);
    let bodies: Vec<Vec<u8>> = track.iter().map(|t| t.2.clone()).collect();
    assert_decodes(&asc, &bodies, 2, 1_024);
}

/// A fragment taken between a re-anchor at a switch and its overlap
/// partner — one source frame later or two, in another call, with a segment
/// close possible in between — stops short of the frame the partner lands
/// in. It published the run-out and the old audio the partner was to trim:
/// the trim was refused, the partner dropped, the new audio joining on a
/// frame without it, where holding the new audio back as before the switch
/// rule loses no more and decodes whole.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_fragment_taken_before_the_partner_leaves_its_audio_unpublished() {
    let cfg = config(Some(serde_json::json!({ "codec": "aac_lc" })));
    let a = source_a(60);
    let (mut state, _) = reencoded_switch(&cfg, &a);
    let head = a[59].0 + FRAME_90K - 27_000;
    assert!(!reencode(&mut state, &cfg, head).is_empty(), "the run-out");
    assert!(state.audio_reencoder.as_ref().unwrap().partner_pending_from().is_some());

    // A segment closes, its boundary past everything buffered.
    let published = rows(take_fragment_audio(&mut state, u64::MAX / 2, false).expect("a fragment"));
    let published_end = published.last().map(|t| t.0 + t.1).unwrap();
    assert!(published_end <= ts_of(head - FRAME_90K), "the audio from the partner on left unpublished");

    assert_eq!(reencode(&mut state, &cfg, head + FRAME_90K), [head - FRAME_90K], "the partner");
    assert!(state.audio_switch.is_none(), "landed");
    assert_eq!(state.audio_reencoder.as_ref().unwrap().partner_pending_from(), None);
    for k in 2..20 {
        reencode(&mut state, &cfg, head + k * FRAME_90K);
    }
    let counts = state.audio_switch_counts;
    assert_eq!((counts.switches, counts.dropped_90k, counts.overlap_dropped_90k), (1, 0, 0), "{counts:?}");
    let asc = state.audio_seg.as_ref().unwrap().track.aac_asc().unwrap().to_vec();
    let track: Vec<_> = published.into_iter().chain(buffered(&mut state)).collect();
    assert_contiguous(&track);
    assert_partnered(&track, head);
    let bodies: Vec<Vec<u8>> = track.iter().map(|t| t.2.clone()).collect();
    assert_decodes(&asc, &bodies, 2, 1_024);
}

/// Not where that segment ends its init generation: the fragment after it
/// opens a new init behind an `#EXT-X-DISCONTINUITY`, where a player starts
/// its timeline again on the fragment's earliest decode time, and the audio
/// held into it led its first picture. The fragment takes everything
/// buffered up to its boundary, the run-out with it; the partner, behind
/// what that published, is dropped, and the new audio joins past it.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_fragment_ending_a_generation_takes_its_audio_to_the_boundary_before_the_partner() {
    let cfg = config(Some(serde_json::json!({ "codec": "aac_lc" })));
    let a = source_a(60);
    let (mut state, _) = reencoded_switch(&cfg, &a);
    let head = a[59].0 + FRAME_90K - 27_000;
    let run_out = reencode(&mut state, &cfg, head);
    let run_out_last = *run_out.last().expect("the run-out");
    assert!(state.audio_reencoder.as_ref().unwrap().partner_pending_from().is_some());

    let published = rows(take_fragment_audio(&mut state, u64::MAX / 2, true).expect("a fragment"));
    assert_eq!(published.last().map(|t| t.0), Some(ts_of(run_out_last)), "the run-out published to its end");
    assert!(state.audio_seg.as_mut().unwrap().take_pending_samples(u64::MAX).is_none(), "nothing held");

    for k in 1..20 {
        reencode(&mut state, &cfg, head + k * FRAME_90K);
    }
    let counts = state.audio_switch_counts;
    assert!(counts.dropped_90k > 0, "the partner and the new audio behind the published end dropped: {counts:?}");
    let pending = buffered(&mut state);
    assert!(pending[0].0 > ts_of(run_out_last), "the new audio joins past what was published");
    let track: Vec<_> = published.into_iter().chain(pending).collect();
    assert!(track.windows(2).all(|w| w[1].0 > w[0].0), "decode times move forward");
}

/// edge#212 item 2, review round 2: a second switch before the first
/// re-anchor's overlap partner is out. The second re-anchor runs that
/// partner and the second source's frame out of the encoder, and they trim
/// the old run-out in; neither ends the wait for the second partner nor
/// settles the switch, so a fragment taken before it still stops short of
/// where it lands, and it trims the second source out and the third source
/// plays from its first frame, whole. The first partner ended both: the
/// second partner, unwaited-for and with the switch settled, was dropped
/// as an overlap, and the third source joined once past the second's
/// frame, on a frame without its partner.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_second_switch_within_a_partners_wait_lands_its_own_partner() {
    let cfg = config(Some(serde_json::json!({ "codec": "aac_lc" })));
    let a = source_a(60);
    let (mut state, _) = reencoded_switch(&cfg, &a);
    let head2 = a[59].0 + FRAME_90K - 27_000;
    assert!(!reencode(&mut state, &cfg, head2).is_empty(), "the run-out");
    arm_audio_switch(&mut state, &cfg.id);
    let head3 = head2 - 9_000;
    assert_eq!(reencode(&mut state, &cfg, head3), [head2 - FRAME_90K, head2], "the first partner, run out");
    assert!(state.audio_switch.is_some(), "still armed for the second partner");
    assert!(state.audio_reencoder.as_ref().unwrap().partner_pending_from().is_some());

    // A segment closes before the second partner comes.
    let published = rows(take_fragment_audio(&mut state, u64::MAX / 2, false).expect("a fragment"));
    let published_end = published.last().map(|t| t.0 + t.1).unwrap();
    assert!(published_end <= ts_of(head3 - FRAME_90K), "the audio from the partner on left unpublished");

    assert_eq!(reencode(&mut state, &cfg, head3 + FRAME_90K), [head3 - FRAME_90K], "the second partner");
    assert!(state.audio_switch.is_none(), "landed");
    for k in 2..20 {
        reencode(&mut state, &cfg, head3 + k * FRAME_90K);
    }
    let counts = state.audio_switch_counts;
    assert_eq!((counts.dropped_90k, counts.overlap_dropped_90k), (0, 0), "{counts:?}");
    let asc = state.audio_seg.as_ref().unwrap().track.aac_asc().unwrap().to_vec();
    let track: Vec<_> = published.into_iter().chain(buffered(&mut state)).collect();
    assert_contiguous(&track);
    assert_partnered(&track, head3);
    assert_eq!(track.last().map(|t| t.0), Some(ts_of(head3 + 17 * FRAME_90K)), "the third source to its end");
    let bodies: Vec<Vec<u8>> = track.iter().map(|t| t.2.clone()).collect();
    assert_decodes(&asc, &bodies, 2, 1_024);
}

/// Frames of steady PCM through the output's re-encoder at each of `pts`,
/// everything handed back buffered as one batch — as
/// `handle_other_audio_frame` buffers the frames of one MP2 / AC-3 / E-AC-3
/// PES, which carries several; the stamps handed back.
#[cfg(feature = "fdk-aac")]
fn reencode_batch(state: &mut CmafState, cfg: &CmafOutputConfig, pts: &[u64]) -> Vec<u64> {
    let pcm = vec![vec![0.1f32; 1024]; 2];
    let reenc = state.audio_reencoder.as_mut().expect("a re-encoder");
    let mut out = Vec::new();
    for &at in pts {
        out.extend(reenc.encode_planar(&pcm, at, 48_000, 2).expect("encodes"));
    }
    let stamps = out.iter().map(|f| f.1).collect();
    buffer_source_audio(state, cfg, out);
    stamps
}

/// edge#212 item 2, review round 3: the same second switch where the third
/// source's frames come several to a PES, so its re-anchor and its own
/// overlap partner are handed back in one batch behind the first partner's
/// run-out. The first partner's landing settled the switch inside the
/// batch: the second partner, a step back behind the second source's frame
/// with the switch gone, was dropped as an overlap, and the third source
/// joined once past that frame, on a frame without its partner. The switch
/// is settled once the batch is in, and the second partner trims there.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_second_switch_whose_partner_comes_in_the_same_batch_lands_it() {
    let cfg = config(Some(serde_json::json!({ "codec": "aac_lc" })));
    let a = source_a(60);
    let (mut state, _) = reencoded_switch(&cfg, &a);
    let head2 = a[59].0 + FRAME_90K - 27_000;
    assert!(!reencode(&mut state, &cfg, head2).is_empty(), "the run-out");
    arm_audio_switch(&mut state, &cfg.id);
    let head3 = head2 - 9_000;
    let pes: Vec<u64> = (0..6).map(|k| head3 + k * FRAME_90K).collect();
    let out = reencode_batch(&mut state, &cfg, &pes);
    let (first, second) = (head2 - FRAME_90K, head3 - FRAME_90K);
    let at = out.iter().position(|&pts| pts == first).expect("the first partner, run out");
    assert_eq!(out[at + 1], head2);
    assert!(out[at + 2..].contains(&second), "the second partner in the same batch: {out:?}");
    assert!(state.audio_switch.is_none(), "landed");
    for k in 6..20 {
        reencode(&mut state, &cfg, head3 + k * FRAME_90K);
    }
    let counts = state.audio_switch_counts;
    assert_eq!((counts.dropped_90k, counts.overlap_dropped_90k), (0, 0), "{counts:?}");
    let asc = state.audio_seg.as_ref().unwrap().track.aac_asc().unwrap().to_vec();
    let track = buffered(&mut state);
    assert_contiguous(&track);
    assert_partnered(&track, head3);
    assert_eq!(track.last().map(|t| t.0), Some(ts_of(head3 + 17 * FRAME_90K)), "the third source to its end");
    let bodies: Vec<Vec<u8>> = track.iter().map(|t| t.2.clone()).collect();
    assert_decodes(&asc, &bodies, 2, 1_024);
}

/// A segment closed just before the switch, or between it and the new
/// audio's first frame once the new source's video has run a second without
/// it, has published part of the old audio: the re-encoder re-anchors where
/// the new audio's overlap partner lands at or past the published end —
/// told of it when it arms, or by the fragment after — holding the frames
/// behind that back as it always did. It re-anchored on the first, and the
/// segmenter refused its partner and every new frame up to the published
/// end, the first it took decoding without its partner. The frames held
/// back are said as lost when the switch settles; counted on what reached
/// the segmenter, the log said nothing was dropped.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_reencoded_switch_behind_what_was_published_joins_at_the_published_end() {
    use crate::engine::ts_test_fixtures::aac_program_ts_timed;
    for closed_before_the_switch in [true, false] {
        let cfg = config(Some(serde_json::json!({ "codec": "aac_lc" })));
        let a = source_a(60);
        let mut state = new_state(&cfg);
        let (events, _rx) = crate::manager::events::event_channel();
        let mut demux = TsDemuxer::new(None);
        feed(&mut state, &mut demux, &aac_program_ts_timed(&a), &cfg, &events, &mut Vec::new());
        let at = state.last_audio_buffered_90k.unwrap();
        // A video segment closes 200 ms before the old audio's end.
        let fragment =
            |state: &mut CmafState| rows(take_fragment_audio(state, ts_of(at - 18_000), false).expect("a fragment"));
        let published = if closed_before_the_switch {
            let published = fragment(&mut state);
            arm_audio_switch(&mut state, &cfg.id);
            published
        } else {
            arm_audio_switch(&mut state, &cfg.id);
            // Within a second of the new source's video the fragment would
            // leave the second behind the switch unpublished (the next test).
            note_switch_video(&mut state, 5_000);
            note_switch_video(&mut state, 5_000 + SWITCH_AUDIO_WAIT_90K);
            fragment(&mut state)
        };
        let published_end = published.last().map(|t| t.0 + t.1).unwrap();
        let end_90k = (published_end * 90_000).div_ceil(48_000);

        let head = a[59].0 + FRAME_90K - 27_000;
        for k in 0..30 {
            reencode(&mut state, &cfg, head + k * FRAME_90K);
        }
        // The first frame whose partner, a frame before it (and the stamps'
        // rounding), lands at or past the published end.
        let lead = state.audio_reencoder.as_ref().unwrap().partner_lead_90k();
        assert!((FRAME_90K..FRAME_90K + 3).contains(&lead), "{lead}");
        let joined = (end_90k + lead - head).div_ceil(FRAME_90K);
        assert!(joined > 0, "the head behind the published end");
        let skipped = state.audio_reencoder.as_ref().unwrap().skipped_90k;
        assert_eq!(skipped, joined * FRAME_90K, "held back (closed before: {closed_before_the_switch})");
        let counts = state.audio_switch_counts;
        assert_eq!((counts.switches, counts.dropped_90k, counts.overlap_dropped_90k), (1, 0, 0), "{counts:?}");
        assert!(state.audio_switch.is_none(), "settled");
        let said = state.audio_switch_last.expect("said");
        assert_eq!(said.dropped_90k, joined * FRAME_90K, "all it lost (closed before: {closed_before_the_switch})");
        let asc = state.audio_seg.as_ref().unwrap().track.aac_asc().unwrap().to_vec();
        let pending = buffered(&mut state);
        assert_eq!(pending[0].0, published_end, "the next fragment carries on where the last ended");
        let content = head + joined * FRAME_90K;
        assert!(ts_of(content - FRAME_90K) >= published_end, "the partner past the published end");
        let track: Vec<_> = published.into_iter().chain(pending).collect();
        assert_contiguous(&track);
        assert_partnered(&track, content);
        let bodies: Vec<Vec<u8>> = track.iter().map(|t| t.2.clone()).collect();
        assert_decodes(&asc, &bodies, 2, 1_024);
    }
}

/// The same switch through the whole output, from the demuxer: a segment
/// closed 200 ms before the old source's last audio frame, and the new
/// source's audio coming 400 ms behind it — the shape of the 619 ms lost at
/// switch 13 of edge#212's H.264 soak. The log the switch settles with says
/// how far behind its head came and every frame of it lost — held back by
/// the re-encoder, as the segmenter never sees them. It said the audio
/// landed as far behind as the first frame let through, and that nothing
/// was dropped.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_reencoded_switch_behind_what_was_published_says_what_it_lost() {
    use crate::engine::ts_test_fixtures::{aac_lc_adts, aac_program_ts_switch, split_adts};
    let cfg = config(Some(serde_json::json!({ "codec": "aac_lc" })));
    let a = source_a(94);
    let a_last = a[93].0;
    let b_adts = aac_lc_adts(48_000, 2, 60);
    let head = a_last - 36_000;
    let b: Vec<(u64, &[u8])> =
        split_adts(&b_adts).into_iter().enumerate().map(|(k, f)| (head + k as u64 * FRAME_90K, f)).collect();
    let ts = aac_program_ts_switch(&a, &b);
    let second_pat = ts.chunks(188).enumerate().filter(|(_, p)| p[1] & 0x1F == 0 && p[2] == 0).nth(1).unwrap().0;
    let mut state = new_state(&cfg);
    let (events, _rx) = crate::manager::events::event_channel();
    let mut demux = TsDemuxer::new(None);
    feed(&mut state, &mut demux, &ts[..second_pat * 188], &cfg, &events, &mut Vec::new());
    let at = state.last_audio_buffered_90k.unwrap();
    // The source audio fed to the encoder runs past what it has handed back
    // by what its codec still holds.
    let fed = state.audio_reencoder.as_ref().unwrap().input_position().unwrap();
    assert!(fed >= at + FRAME_90K, "fed {fed}, handed back {at}");
    let published = rows(take_fragment_audio(&mut state, ts_of(at - 18_000), false).expect("a fragment"));
    let published_end = published.last().map(|t| t.0 + t.1).unwrap();
    assert!(ts_of(head) < published_end, "the head behind the published end");
    feed(&mut state, &mut demux, &ts[second_pat * 188..], &cfg, &events, &mut Vec::new());

    assert!(state.audio_switch.is_none(), "settled");
    let reenc = state.audio_reencoder.as_ref().unwrap();
    let held = reenc.switch_held_90k;
    assert!(held >= 4 * FRAME_90K, "the head held back: {held}");
    assert_eq!(reenc.skipped_90k, held, "every frame held back held for the switch");
    let counts = state.audio_switch_counts;
    let said = state.audio_switch_last.expect("said");
    assert_eq!(said.behind_90k, fed - head, "the head's step, as it came, behind the audio fed");
    assert_eq!(said.dropped_90k, held + counts.dropped_90k, "all it lost");
    let track: Vec<_> = published.into_iter().chain(buffered(&mut state)).collect();
    assert_contiguous(&track);
}

/// A re-encoded switch after a segment took all the audio buffered: the new
/// source's head, behind it, is held back up to the input, and the frames
/// after it go on there — none lands behind what was buffered, so nothing
/// was said, though the head was lost. It is said as the switch settles,
/// and counted: the count it is said with left it out.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_reencoded_switch_after_everything_was_published_says_what_it_lost() {
    let cfg = config(Some(serde_json::json!({ "codec": "aac_lc" })));
    let a = source_a(60);
    let mut state = new_state(&cfg);
    let (events, _rx) = crate::manager::events::event_channel();
    let mut demux = TsDemuxer::new(None);
    let ts = crate::engine::ts_test_fixtures::aac_program_ts_timed(&a);
    feed(&mut state, &mut demux, &ts, &cfg, &events, &mut Vec::new());
    let at = state.last_audio_buffered_90k.unwrap();
    rows(take_fragment_audio(&mut state, ts_of(at + 90_000), false).expect("a fragment"));
    arm_audio_switch(&mut state, &cfg.id);
    let head = a[59].0 + FRAME_90K - 27_000;
    for k in 0..80 {
        reencode(&mut state, &cfg, head + k * FRAME_90K);
    }
    assert!(state.audio_switch.is_none(), "settled");
    let held = state.audio_reencoder.as_ref().unwrap().switch_held_90k;
    assert!(held > 0, "the head held back");
    assert_eq!(state.audio_switch_counts.switches, 1, "nothing landed behind; the switch counted");
    assert_eq!(state.audio_switch_last.map(|s| s.dropped_90k), Some(held), "said");
}

/// A re-encoded switch whose new audio comes forward of the input, past a
/// gap, and is re-anchored on: the switch lost nothing. A stray frame behind
/// the input before the switch settles is held back as at any time, and is
/// no loss of the switch's — nothing is said and nothing counted. Every
/// frame the re-encoder held back while the switch was open was said as
/// the new source's audio lost behind what was published.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_stray_frame_held_back_after_a_reencoded_switch_settled_is_not_the_switchs_loss() {
    let cfg = config(Some(serde_json::json!({ "codec": "aac_lc" })));
    let a = source_a(60);
    let (mut state, _) = reencoded_switch(&cfg, &a);
    let head = a[59].0 + 11 * FRAME_90K;
    let fed = state.audio_reencoder.as_ref().unwrap().input_position().unwrap();
    assert!(head > fed + FRAME_90K, "a gap past the input: {fed}");
    reencode(&mut state, &cfg, head);
    assert!(state.audio_switch.is_some(), "the switch open: no second of forward audio yet");
    // Behind the input the head re-anchored at, by five frames.
    reencode(&mut state, &cfg, head - 4 * FRAME_90K);
    let reenc = state.audio_reencoder.as_ref().unwrap();
    assert_eq!(reenc.skipped_90k, FRAME_90K, "the stray frame held back");
    for k in 1..60 {
        reencode(&mut state, &cfg, head + k * FRAME_90K);
    }
    assert!(state.audio_switch.is_none(), "settled");
    assert_eq!(state.audio_reencoder.as_ref().unwrap().switch_held_90k, 0, "nothing held for the switch");
    assert_eq!(state.audio_switch_counts.switches, 0, "nothing to count");
    assert_eq!(state.audio_switch_last, None, "nothing said");
}

/// edge#212 item 2, review round 3, through `audio_encode`: a segment that
/// closes between the switch and the new audio's first frame — at the new
/// source's first random-access point — stops short of the second behind
/// where the audio was at the switch, so the re-encoder still re-anchors on
/// the new audio at its own time and the segmenter trims at its partner.
/// It published the old audio to the boundary, and the new audio's first
/// frames were held back behind it.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_reencoded_switch_with_a_segment_closed_before_its_audio_lands_at_its_own_pts() {
    let cfg = config(Some(serde_json::json!({ "codec": "aac_lc" })));
    let a = source_a(60);
    let (mut state, at) = reencoded_switch(&cfg, &a);
    // A video segment closes 200 ms before the old audio's end.
    let published = rows(take_fragment_audio(&mut state, ts_of(at - 18_000), false).expect("a fragment"));
    let published_end = published.last().map(|t| t.0 + t.1).unwrap();
    assert!(published_end <= ts_of(at - 90_000), "the second behind the switch left unpublished");

    let head = a[59].0 + FRAME_90K - 27_000;
    for k in 0..30 {
        reencode(&mut state, &cfg, head + k * FRAME_90K);
    }
    assert_eq!(state.audio_reencoder.as_ref().unwrap().skipped_90k, 0, "nothing held back");
    let counts = state.audio_switch_counts;
    assert_eq!((counts.switches, counts.dropped_90k, counts.overlap_dropped_90k), (1, 0, 0), "{counts:?}");
    let asc = state.audio_seg.as_ref().unwrap().track.aac_asc().unwrap().to_vec();
    let track: Vec<_> = published.into_iter().chain(buffered(&mut state)).collect();
    assert_contiguous(&track);
    assert_partnered(&track, head);
    let bodies: Vec<Vec<u8>> = track.iter().map(|t| t.2.clone()).collect();
    assert_decodes(&asc, &bodies, 2, 1_024);
}

/// A switch whose old audio was all published when it came: the new
/// source's frames behind the last published are dropped, and the first
/// past it joins — up to a frame before the published end, an overlap of
/// under a frame, as any frame after a fragment can — and settles the
/// switch there, where it stayed armed for a second more and a stray stamp
/// in it would have trimmed.
#[cfg(feature = "fdk-aac")]
#[test]
fn a_switch_with_nothing_pending_settles_where_the_new_audio_joins() {
    use crate::engine::ts_test_fixtures::{aac_lc_adts, aac_program_ts_switch, split_adts};
    let cfg = config(None);
    let a = source_a(94);
    let a_last = a[93].0;
    let b_adts = aac_lc_adts(48_000, 2, 50);
    let head = a_last - 27_000;
    let b: Vec<(u64, &[u8])> =
        split_adts(&b_adts).into_iter().enumerate().map(|(k, f)| (head + k as u64 * FRAME_90K, f)).collect();
    let ts = aac_program_ts_switch(&a, &b);
    let second_pat = ts.chunks(188).enumerate().filter(|(_, p)| p[1] & 0x1F == 0 && p[2] == 0).nth(1).unwrap().0;
    let mut state = new_state(&cfg);
    let (events, _rx) = crate::manager::events::event_channel();
    let mut demux = TsDemuxer::new(None);
    feed(&mut state, &mut demux, &ts[..second_pat * 188], &cfg, &events, &mut Vec::new());
    let published = rows(take_fragment_audio(&mut state, u64::MAX / 2, false).expect("a fragment"));
    let published_end = published.last().map(|t| t.0 + t.1).unwrap();
    assert_eq!(published_end, ts_of(a_last) + FRAME_TS);
    feed(&mut state, &mut demux, &ts[second_pat * 188..], &cfg, &events, &mut Vec::new());

    let joined = b.iter().position(|(pts, _)| *pts > a_last).unwrap();
    assert_eq!(joined, 15);
    assert_eq!(
        state.audio_switch_counts,
        AudioSwitchCounts { switches: 1, trimmed_90k: 0, dropped_90k: 15 * FRAME_90K, overlap_dropped_90k: 0 }
    );
    assert!(state.audio_switch.is_none(), "settled where the new audio joined");
    let track = buffered(&mut state);
    assert_eq!(track.len(), b.len() - joined);
    assert_eq!(track[0].0, ts_of(b[joined].0));
    assert!(track[0].0 < published_end, "joined less than a frame before the published end");
    assert!(published_end - track[0].0 < FRAME_TS);
}
