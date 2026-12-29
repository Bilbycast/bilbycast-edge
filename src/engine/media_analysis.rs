// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Media content analysis module.
//!
//! Subscribes to a flow's broadcast channel as an independent consumer and
//! detects media content information: video/audio codecs, resolution, frame
//! rate, sample rate, and per-PID bitrates. Like the TR-101290 analyzer,
//! this module **cannot** block the hot path — if it falls behind, it
//! receives `Lagged(n)` and silently skips packets.
//!
//! Detection is done by parsing MPEG-TS PSI tables (PAT/PMT) and
//! elementary stream headers (H.264 SPS, H.265 SPS, AAC ADTS). All
//! parsing is pure Rust with zero external C dependencies.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::models::*;
use crate::stats::collector::{
    AudioStreamState, MediaAnalysisAccumulator, MediaAnalysisState, ProgramState, VideoStreamState,
};

use super::h264_sps::{picture_size, skip_scaling_list};
use super::hevc_sps;
use super::packet::RtpPacket;
use super::ts_parse::*;

/// How often to recalculate per-PID bitrates.
const BITRATE_CALC_INTERVAL: Duration = Duration::from_secs(1);

// ── Public API ───────────────────────────────────────────────────────────

/// Spawn the media analyzer as an independent broadcast subscriber.
pub fn spawn_media_analyzer(
    resolved_flow: &ResolvedFlow,
    broadcast_tx: &broadcast::Sender<RtpPacket>,
    stats: Arc<MediaAnalysisAccumulator>,
    cancel: CancellationToken,
    frame_rate_tx: Option<tokio::sync::watch::Sender<Option<f64>>>,
    active_input_rx: tokio::sync::watch::Receiver<String>,
    inputs: Vec<InputDefinition>,
) -> JoinHandle<()> {
    let rx = broadcast_tx.subscribe();

    // Pre-populate transport-level info from config
    if let Some(def) = resolved_flow.active_input() {
        let mut state = stats.state.lock().unwrap();
        populate_transport_info(&def.config, &mut state);
    }

    tokio::spawn(media_analyzer_loop(
        rx,
        stats,
        cancel,
        frame_rate_tx,
        active_input_rx,
        inputs,
    ))
}

/// Extract transport-level information from an input configuration.
fn populate_transport_info(input: &InputConfig, state: &mut MediaAnalysisState) {
    match input {
        #[cfg(feature = "multiviewer")]
        InputConfig::Mosaic(_) => {
            state.protocol = "mosaic".to_string();
            state.payload_format = "mpegts".to_string();
        }
        InputConfig::Rtp(rtp) => {
            state.protocol = "rtp".to_string();
            state.payload_format = "rtp_ts".to_string();
            if let Some(fec) = &rtp.fec_decode {
                state.fec_enabled = true;
                state.fec_type = Some(format!(
                    "SMPTE 2022-1 (L={}, D={})",
                    fec.columns, fec.rows
                ));
            }
        }
        InputConfig::Udp(_) => {
            state.protocol = "udp".to_string();
            state.payload_format = "raw_ts".to_string();
        }
        InputConfig::Srt(srt) => {
            state.protocol = "srt".to_string();
            // SRT can carry either RTP-wrapped or raw TS; we'll detect from data
            state.payload_format = "unknown".to_string();
            if srt.redundancy.is_some() {
                state.redundancy_enabled = true;
                state.redundancy_type = Some("SMPTE 2022-7".to_string());
            }
        }
        InputConfig::Rist(rist) => {
            state.protocol = "rist".to_string();
            state.payload_format = "raw_ts".to_string();
            if rist.redundancy.is_some() {
                state.redundancy_enabled = true;
                state.redundancy_type = Some("SMPTE 2022-7".to_string());
            }
        }
        InputConfig::Rtmp(_) => {
            state.protocol = "rtmp".to_string();
            state.payload_format = "raw_ts".to_string();
        }
        InputConfig::Rtsp(_) => {
            state.protocol = "rtsp".to_string();
            state.payload_format = "raw_ts".to_string();
        }
        InputConfig::Webrtc(_) => {
            state.protocol = "webrtc".to_string();
            state.payload_format = "rtp_h264".to_string();
        }
        InputConfig::Whep(_) => {
            state.protocol = "whep".to_string();
            state.payload_format = "rtp_h264".to_string();
        }
        InputConfig::St2110_30(_) => {
            state.protocol = "st2110_30".to_string();
            state.payload_format = "pcm_l24".to_string();
        }
        InputConfig::St2110_31(_) => {
            state.protocol = "st2110_31".to_string();
            state.payload_format = "aes3".to_string();
        }
        InputConfig::St2110_40(_) => {
            state.protocol = "st2110_40".to_string();
            state.payload_format = "anc".to_string();
        }
        InputConfig::RtpAudio(c) => {
            state.protocol = "rtp_audio".to_string();
            state.payload_format = if c.bit_depth == 16 {
                "pcm_l16".to_string()
            } else {
                "pcm_l24".to_string()
            };
        }
        InputConfig::St2110_20(_) => {
            state.protocol = "st2110_20".to_string();
            state.payload_format = "rfc4175_ycbcr422".to_string();
        }
        InputConfig::St2110_23(_) => {
            state.protocol = "st2110_23".to_string();
            state.payload_format = "rfc4175_ycbcr422_multi".to_string();
        }
        InputConfig::Bonded(_) => {
            // Underlying transport is opaque to the analyzer — a bonded
            // flow aggregates N heterogeneous paths. Surface `bonded`
            // so the UI renders the topology correctly.
            state.protocol = "bonded".to_string();
            state.payload_format = "raw_ts".to_string();
        }
        InputConfig::TestPattern(_) => {
            state.protocol = "test_pattern".to_string();
            state.payload_format = "h264_aac_ts".to_string();
        }
        InputConfig::MediaPlayer(_) => {
            state.protocol = "media_player".to_string();
            state.payload_format = "raw_ts".to_string();
        }
        InputConfig::Replay(_) => {
            state.protocol = "replay".to_string();
            state.payload_format = "raw_ts".to_string();
        }
        InputConfig::MxlVideo(_) => {
            state.protocol = "mxl_video".to_string();
            // After ingress decode + re-encode, the broadcast channel
            // carries H.264 or HEVC MPEG-TS.
            state.payload_format = "h264_hevc_ts".to_string();
        }
        InputConfig::MxlAudio(c) => {
            state.protocol = "mxl_audio".to_string();
            state.payload_format = if c.audio_encode.is_some() {
                "audio_ts".to_string()
            } else {
                "pcm_f32".to_string()
            };
        }
        InputConfig::MxlAnc(_) => {
            state.protocol = "mxl_anc".to_string();
            state.payload_format = "anc".to_string();
        }
        InputConfig::Sdi(_) => {
            state.protocol = "sdi".to_string();
            state.payload_format = "h264_hevc_ts".to_string();
        }
    }
}

// ── Analyzer Loop ────────────────────────────────────────────────────────

async fn media_analyzer_loop(
    mut rx: broadcast::Receiver<RtpPacket>,
    stats: Arc<MediaAnalysisAccumulator>,
    cancel: CancellationToken,
    frame_rate_tx: Option<tokio::sync::watch::Sender<Option<f64>>>,
    mut active_input_rx: tokio::sync::watch::Receiver<String>,
    inputs: Vec<InputDefinition>,
) {
    tracing::info!("Media analyzer started");

    let mut bitrate_interval = tokio::time::interval(BITRATE_CALC_INTERVAL);
    bitrate_interval.tick().await; // consume first immediate tick

    // Mark the initial value as seen so the changed() arm doesn't fire
    // spuriously on startup.
    active_input_rx.mark_changed();
    let _ = active_input_rx.borrow_and_update();

    // Local parsing state (not shared — only accessed by this task)
    let mut payload_format_detected = false;
    // Track last broadcast frame rate to avoid redundant watch sends.
    let mut last_broadcast_fps: Option<f64> = None;

    loop {
        // biased: ensure cancel and input-switch reset are processed before
        // any queued packets, preventing stale injected PSI from poisoning
        // state after a reset.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                tracing::info!("Media analyzer stopping (cancelled)");
                break;
            }

            // React to active input changes: reset all state and
            // re-populate transport info from the new input's config.
            Ok(()) = active_input_rx.changed() => {
                let new_id = active_input_rx.borrow_and_update().clone();

                // Snapshot the current frame rate before resetting state so
                // the UI doesn't flash "detecting..." during the switch.
                // The natural detection path will update the watch when the
                // new input's SPS/VUI is parsed.
                let preserved_fps = {
                    let state = stats.state.lock().unwrap();
                    state.programs.iter()
                        .flat_map(|p| &p.video_streams)
                        .find_map(|v| v.frame_rate)
                };

                stats.reset_state();
                payload_format_detected = false;
                last_broadcast_fps = preserved_fps;

                if let Some(def) = inputs.iter().find(|i| i.id == new_id) {
                    let mut state = stats.state.lock().unwrap();
                    populate_transport_info(&def.config, &mut state);
                }

                // Only send None if frame rate was already unknown before
                // the switch. Otherwise preserve the old value — the
                // detection loop will update it when the new rate differs.
                if preserved_fps.is_none()
                    && let Some(ref tx) = frame_rate_tx {
                        let _ = tx.send(None);
                    }

                tracing::info!("Media analyzer reset for new active input '{new_id}'");
            }

            _ = bitrate_interval.tick() => {
                calculate_bitrates(&stats);
            }

            result = rx.recv() => {
                match result {
                    Ok(packet) => {
                        process_packet(
                            &packet,
                            &stats,
                            &mut payload_format_detected,
                        );

                        // Broadcast frame rate to output tasks that need it
                        // (e.g., TargetFrames delay mode). Only send when the
                        // value changes to avoid unnecessary wake-ups.
                        if let Some(ref tx) = frame_rate_tx {
                            let fps = {
                                let state = stats.state.lock().unwrap();
                                state.programs.iter()
                                    .flat_map(|p| &p.video_streams)
                                    .find_map(|v| v.frame_rate)
                            };
                            if fps != last_broadcast_fps {
                                last_broadcast_fps = fps;
                                let _ = tx.send(fps);
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::debug!("Media analyzer lagged, skipped {n} packets");
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        tracing::info!("Media analyzer: broadcast channel closed");
                        break;
                    }
                }
            }
        }
    }
}

/// Calculate per-PID bitrates from accumulated byte counters.
///
/// Bitrates are EWMA-smoothed across the 1-second sampling cadence so the
/// snapshot doesn't swing 11 → 19 Mbps tick-to-tick on a real broadcast
/// stream that's fundamentally constant-rate but bursty at the packet
/// level (IDR-frame surges, GoP boundaries, SRT jitter-buffer release
/// patterns). The raw single-tick value is the noisy 1 s window; the
/// EWMA gives a stable readout that converges to the encoder's true
/// target rate within ~10 s while still reacting quickly to genuine
/// step-changes (e.g. operator bumps the encoder bitrate).
fn calculate_bitrates(stats: &MediaAnalysisAccumulator) {
    let mut state = stats.state.lock().unwrap();
    let now = Instant::now();
    let elapsed = now.duration_since(state.last_bitrate_calc);
    let elapsed_secs = elapsed.as_secs_f64();

    if elapsed_secs < 0.1 {
        return; // Too soon
    }

    // Compute bitrates from byte counters, then reset.
    let pid_bytes: Vec<(u16, u64)> = state.pid_bytes.drain().collect();
    // Smoothing factor: ≈ 1/8 weight on the freshest sample. At 1 Hz
    // sampling that's a τ ≈ 8 s — short enough to track real changes,
    // long enough to flatten the bursty 1 s window.
    const ALPHA: f64 = 0.125;
    // PIDs whose count is missing this tick are also EWMA-stepped toward
    // zero (they may have genuinely stopped). Build the union so a PID
    // that briefly lags into the next tick doesn't get its EWMA frozen.
    let mut updated: std::collections::HashSet<u16> = std::collections::HashSet::new();
    for (pid, bytes) in pid_bytes {
        let raw = (bytes as f64 * 8.0 / elapsed_secs) as u64;
        let smoothed = match state.pid_bitrates.get(&pid).copied() {
            Some(prev) if prev > 0 => {
                (prev as f64 * (1.0 - ALPHA) + raw as f64 * ALPHA) as u64
            }
            _ => raw,
        };
        state.pid_bitrates.insert(pid, smoothed);
        updated.insert(pid);
    }
    // Decay PIDs we tracked previously but didn't see this tick.
    let known_pids: Vec<u16> = state.pid_bitrates.keys().copied().collect();
    for pid in known_pids {
        if !updated.contains(&pid)
            && let Some(prev) = state.pid_bitrates.get(&pid).copied() {
                let decayed = (prev as f64 * (1.0 - ALPHA)) as u64;
                state.pid_bitrates.insert(pid, decayed);
            }
    }
    // Total reflects the full smoothed PID set, not only what the lock
    // observed in the latest tick — the legacy "sum this-tick's drained
    // bytes" approach swung wildly when the broadcast subscriber lagged
    // a single PID into the next tick (snapshot would briefly read
    // ~30 kbps for a 14 Mbps stream).
    state.total_bitrate_bps = state.pid_bitrates.values().copied().sum();
    state.last_bitrate_calc = now;
}

// ── Packet Processing ────────────────────────────────────────────────────

fn process_packet(
    packet: &RtpPacket,
    stats: &MediaAnalysisAccumulator,
    payload_format_detected: &mut bool,
) {
    let payload = strip_rtp_header(packet);
    if payload.is_empty() {
        return;
    }

    // Detect payload format on the first packet that can tell. The flow's
    // idle keepalive is raw-TS NULL packets whatever its input's framing,
    // and it is on the broadcast whenever the active input is silent — until
    // an input that is waiting for its sender delivers, and after a switch to
    // one — so taken first it would read "raw_ts" for an RTP flow.
    if !*payload_format_detected && !(packet.is_raw_ts && is_null_ts_only(payload)) {
        let mut state = stats.state.lock().unwrap();
        state.payload_format = if packet.is_raw_ts {
            "raw_ts".to_string()
        } else {
            "rtp_ts".to_string()
        };
        *payload_format_detected = true;
    }

    let mut state = stats.state.lock().unwrap();

    // Iterate over 188-byte TS packets
    let mut offset = 0;
    while offset + TS_PACKET_SIZE <= payload.len() {
        let ts_pkt = &payload[offset..offset + TS_PACKET_SIZE];
        process_ts_packet(ts_pkt, &mut state);
        offset += TS_PACKET_SIZE;
    }
}

fn process_ts_packet(pkt: &[u8], state: &mut MediaAnalysisState) {
    if pkt[0] != TS_SYNC_BYTE {
        return;
    }

    let pid = ts_pid(pkt);

    // Count bytes per PID for bitrate estimation
    *state.pid_bytes.entry(pid).or_insert(0) += TS_PACKET_SIZE as u64;

    // PAT handling — reconcile programs list with the PAT contents. A PAT
    // announcing the next one (`current_next_indicator` 0) is not the PAT in
    // force: read as it, one leaving out a program dropped what was learned
    // of its streams at every repetition. (Nor is a PMT so announced the
    // program's: `pmt_section_offset_for` finds the PMT in force.)
    if pid == PAT_PID
        && ts_pusi(pkt)
        && let Some(found) = crate::engine::ts_parse::pat_programs_in_force(pkt)
    {
        // Drop programs no longer in the PAT
        state
            .programs
            .retain(|p| found.iter().any(|(pn, _)| *pn == p.program_number));
        // Update PMT PIDs and append new programs (preserve detection state across PAT bumps)
        for (program_number, pmt_pid) in &found {
            if let Some(existing) = state
                .programs
                .iter_mut()
                .find(|p| p.program_number == *program_number)
            {
                if existing.pmt_pid != *pmt_pid {
                    existing.pmt_pid = *pmt_pid;
                    // PMT PID changed — force a re-parse next PMT seen
                    existing.last_pmt_version = None;
                }
            } else {
                state.programs.push(ProgramState {
                    program_number: *program_number,
                    pmt_pid: *pmt_pid,
                    last_pmt_version: None,
                    video_streams: Vec::new(),
                    audio_streams: Vec::new(),
                });
            }
        }
        // Sort by program_number for stable UI ordering
        state.programs.sort_by_key(|p| p.program_number);
    }

    // PMT handling — update every program whose PMT rides this PID (a PMT
    // PID may be shared by several programs; each is matched on its
    // program_number).
    if ts_pusi(pkt) {
        let shared = state.programs.iter().filter(|p| p.pmt_pid == pid).count() > 1;
        for program in state.programs.iter_mut().filter(|p| p.pmt_pid == pid) {
            parse_pmt_streams(pkt, program, shared);
        }
    }

    // PES header detection for codec detail extraction
    if ts_pusi(pkt) && ts_has_payload(pkt) && pid != PAT_PID {
        let is_pmt_pid = state.programs.iter().any(|p| p.pmt_pid == pid);
        if is_pmt_pid {
            return;
        }

        // Check if this PID is a known video stream that needs SPS or frame rate detection
        let needs_video_parse = state
            .programs
            .iter()
            .flat_map(|p| p.video_streams.iter())
            .any(|v| v.pid == pid && (!v.sps_detected || !v.rate_from_bitstream));
        let needs_audio_parse = state
            .programs
            .iter()
            .flat_map(|p| p.audio_streams.iter())
            .any(|a| a.pid == pid && !a.header_detected);

        if needs_video_parse {
            try_parse_video_pes(pkt, pid, state);
        }
        if needs_audio_parse {
            try_parse_audio_pes(pkt, pid, state);
        }
    }
}

// ── PMT Stream Extraction ────────────────────────────────────────────────

/// Parse a PMT section to extract all elementary stream entries for one program.
///
/// The section is located with the shared walker: the pointer target of a
/// PMT-PID packet is not necessarily the PMT (ATSC / DigiCipher muxes put a
/// 0xC0 section first), and a shared PMT PID carries other programs' PMTs.
fn parse_pmt_streams(pkt: &[u8], program: &mut ProgramState, pid_shared: bool) {
    let Some(offset) =
        crate::engine::ts_parse::pmt_section_offset_for(pkt, program.program_number, pid_shared)
    else {
        return;
    };
    if offset + 12 > TS_PACKET_SIZE {
        return;
    }

    let section_length =
        (((pkt[offset + 1] & 0x0F) as usize) << 8) | (pkt[offset + 2] as usize);

    // Check PMT version — skip re-parsing if unchanged
    let version = (pkt[offset + 5] >> 1) & 0x1F;
    if program.last_pmt_version == Some(version) {
        return;
    }
    program.last_pmt_version = Some(version);

    let program_info_length =
        (((pkt[offset + 10] & 0x0F) as usize) << 8) | (pkt[offset + 11] as usize);

    let data_start = offset + 12 + program_info_length;
    let data_end = (offset + 3 + section_length)
        .min(TS_PACKET_SIZE)
        .saturating_sub(4);

    // Clear existing streams and re-populate
    program.video_streams.clear();
    program.audio_streams.clear();

    let mut pos = data_start;
    while pos + 5 <= data_end {
        let stream_type = pkt[pos];
        let es_pid = ((pkt[pos + 1] as u16 & 0x1F) << 8) | pkt[pos + 2] as u16;
        let es_info_length =
            (((pkt[pos + 3] & 0x0F) as usize) << 8) | (pkt[pos + 4] as usize);

        // Parse ES descriptors for language, etc.
        let desc_start = pos + 5;
        let desc_end = (desc_start + es_info_length).min(data_end);
        let language = parse_language_descriptor(&pkt[desc_start..desc_end]);

        match stream_type {
            // Video stream types
            0x1B => {
                program.video_streams.push(VideoStreamState {
                    pid: es_pid,
                    codec: "H.264/AVC".to_string(),
                    stream_type,
                    width: None,
                    height: None,
                    frame_rate: None,
                    profile: None,
                    level: None,
                    sps_detected: false,
                    rate_from_bitstream: false,
                    ts_rate: Default::default(),
                });
            }
            0x24 => {
                program.video_streams.push(VideoStreamState {
                    pid: es_pid,
                    codec: "H.265/HEVC".to_string(),
                    stream_type,
                    width: None,
                    height: None,
                    frame_rate: None,
                    profile: None,
                    level: None,
                    sps_detected: false,
                    rate_from_bitstream: false,
                    ts_rate: Default::default(),
                });
            }
            0x61 => {
                program.video_streams.push(VideoStreamState {
                    pid: es_pid,
                    codec: "JPEG XS".to_string(),
                    stream_type,
                    width: None,
                    height: None,
                    frame_rate: None,
                    profile: None,
                    level: None,
                    sps_detected: true, // No SPS to detect for JPEG XS
                    rate_from_bitstream: false,
                    ts_rate: Default::default(),
                });
            }
            0x01 | 0x02 => {
                program.video_streams.push(VideoStreamState {
                    pid: es_pid,
                    codec: if stream_type == 0x01 {
                        "MPEG-1 Video".to_string()
                    } else {
                        "MPEG-2 Video".to_string()
                    },
                    stream_type,
                    width: None,
                    height: None,
                    frame_rate: None,
                    profile: None,
                    level: None,
                    sps_detected: false,
                    rate_from_bitstream: false,
                    ts_rate: Default::default(),
                });
            }
            // Audio stream types
            0x03 | 0x04 => {
                program.audio_streams.push(AudioStreamState {
                    pid: es_pid,
                    codec: "MPEG Audio".to_string(),
                    stream_type,
                    sample_rate_hz: None,
                    channels: None,
                    language,
                    header_detected: false,
                    latm_cached: None,
                });
            }
            0x0F => {
                program.audio_streams.push(AudioStreamState {
                    pid: es_pid,
                    codec: "AAC".to_string(),
                    stream_type,
                    sample_rate_hz: None,
                    channels: None,
                    language,
                    header_detected: false,
                    latm_cached: None,
                });
            }
            0x11 => {
                program.audio_streams.push(AudioStreamState {
                    pid: es_pid,
                    codec: "AAC-LATM".to_string(),
                    stream_type,
                    sample_rate_hz: None,
                    channels: None,
                    language,
                    header_detected: false,
                    latm_cached: None,
                });
            }
            0x81 => {
                program.audio_streams.push(AudioStreamState {
                    pid: es_pid,
                    codec: "AC-3".to_string(),
                    stream_type,
                    sample_rate_hz: Some(48000), // AC-3 is almost always 48kHz
                    channels: None,
                    language,
                    header_detected: true,
                    latm_cached: None,
                });
            }
            0x87 => {
                program.audio_streams.push(AudioStreamState {
                    pid: es_pid,
                    codec: "E-AC-3".to_string(),
                    stream_type,
                    sample_rate_hz: Some(48000),
                    channels: None,
                    language,
                    header_detected: true,
                    latm_cached: None,
                });
            }
            // Some non-DVB ATSC 3.0 muxers stamp AC-4 directly at
            // stream_type 0xAC instead of `0x06 + AC-4 descriptor`.
            // Surface that flavour here too (passthrough — no decoder).
            0xAC => {
                program.audio_streams.push(AudioStreamState {
                    pid: es_pid,
                    codec: "AC-4".to_string(),
                    stream_type,
                    sample_rate_hz: Some(48000),
                    channels: None,
                    language,
                    header_detected: true,
                    latm_cached: None,
                });
            }
            0x06 => {
                // Private data — check descriptors for AC-3/E-AC-3
                let codec = detect_private_stream_codec(&pkt[desc_start..desc_end]);
                if let Some(codec_name) = codec {
                    program.audio_streams.push(AudioStreamState {
                        pid: es_pid,
                        codec: codec_name,
                        stream_type,
                        sample_rate_hz: Some(48000),
                        channels: None,
                        language,
                        header_detected: true,
                        latm_cached: None,
                    });
                }
            }
            _ => {} // Unknown stream type — skip
        }

        pos += 5 + es_info_length;
    }

    tracing::info!(
        "Media analysis: program {} (PMT 0x{:04X}): {} video stream(s), {} audio stream(s)",
        program.program_number,
        program.pmt_pid,
        program.video_streams.len(),
        program.audio_streams.len(),
    );
    for v in &program.video_streams {
        tracing::info!(
            "  Video PID 0x{:04X}: {} (stream_type=0x{:02X})",
            v.pid,
            v.codec,
            v.stream_type,
        );
    }
    for a in &program.audio_streams {
        tracing::info!(
            "  Audio PID 0x{:04X}: {} (stream_type=0x{:02X}){}",
            a.pid,
            a.codec,
            a.stream_type,
            a.language
                .as_ref()
                .map(|l| format!(" [{}]", l))
                .unwrap_or_default(),
        );
    }
}

/// Parse ISO 639 language descriptor (tag 0x0A) from ES descriptor bytes.
fn parse_language_descriptor(descriptors: &[u8]) -> Option<String> {
    let mut pos = 0;
    while pos + 2 <= descriptors.len() {
        let tag = descriptors[pos];
        let len = descriptors[pos + 1] as usize;
        if pos + 2 + len > descriptors.len() {
            break;
        }
        if tag == 0x0A && len >= 3 {
            // ISO 639 language code: 3 ASCII characters
            let lang = &descriptors[pos + 2..pos + 5];
            if lang.iter().all(|&b| b.is_ascii_alphabetic()) {
                return Some(
                    std::str::from_utf8(lang)
                        .unwrap_or("und")
                        .to_lowercase(),
                );
            }
        }
        pos += 2 + len;
    }
    None
}

/// Detect codec for private stream (stream_type 0x06) by checking descriptors.
fn detect_private_stream_codec(descriptors: &[u8]) -> Option<String> {
    let mut pos = 0;
    while pos + 2 <= descriptors.len() {
        let tag = descriptors[pos];
        let len = descriptors[pos + 1] as usize;
        if pos + 2 + len > descriptors.len() {
            break;
        }
        match tag {
            0x6A => return Some("AC-3".to_string()),       // AC-3 descriptor
            0x7A => return Some("E-AC-3".to_string()),     // Enhanced AC-3 descriptor
            0x7B => return Some("DTS".to_string()),        // DTS descriptor
            0x7C => return Some("AAC".to_string()),        // AAC descriptor
            0xAC => return Some("AC-4".to_string()),       // Dolby AC-4 descriptor
            0x05
                // Registration descriptor — check format_identifier
                if len >= 4 => {
                    let id = &descriptors[pos + 2..pos + 6];
                    match id {
                        b"AC-3" => return Some("AC-3".to_string()),
                        b"EAC3" => return Some("E-AC-3".to_string()),
                        b"AC-4" => return Some("AC-4".to_string()),
                        b"Opus" => return Some("Opus".to_string()),
                        _ => {}
                    }
                }
            _ => {}
        }
        pos += 2 + len;
    }
    None
}

// ── PES / NAL Unit Parsing ───────────────────────────────────────────────

/// Try to extract video codec details from a PES-start TS packet.
fn try_parse_video_pes(pkt: &[u8], pid: u16, state: &mut MediaAnalysisState) {
    let payload_start = ts_payload_offset(pkt);
    if payload_start >= TS_PACKET_SIZE {
        return;
    }

    let payload = &pkt[payload_start..];

    // Check PES start code: 0x00 0x00 0x01
    if payload.len() < 9 || payload[0] != 0x00 || payload[1] != 0x00 || payload[2] != 0x01 {
        return;
    }

    // PES header data length
    let pes_header_data_len = payload[8] as usize;
    let es_start = 9 + pes_header_data_len;
    if es_start >= payload.len() {
        return;
    }
    let es_data = &payload[es_start..];

    // Determine codec and SPS state from stream state
    let (stream_type, sps_detected) = match state
        .programs
        .iter()
        .flat_map(|p| p.video_streams.iter())
        .find(|v| v.pid == pid)
    {
        Some(v) => (v.stream_type, v.sps_detected),
        None => return,
    };

    // SPS-based detection (codec, resolution, profile, level, and optionally frame rate from VUI)
    if !sps_detected {
        match stream_type {
            0x01 | 0x02 => {
                // MPEG-1 / MPEG-2 — look for sequence_header (start code 0x000001B3)
                // and optionally sequence_extension (0x000001B5) for HD sizes.
                if let Some(seq_info) = find_and_parse_mpeg2_sequence(es_data) {
                    tracing::info!(
                        "Media analysis: MPEG-{} PID 0x{:04X}: {}x{}{}, profile={}, level={}",
                        if stream_type == 0x01 { 1 } else { 2 },
                        pid,
                        seq_info.width,
                        seq_info.height,
                        seq_info
                            .frame_rate
                            .map(|f| format!(", {:.2} fps", f))
                            .unwrap_or_default(),
                        seq_info.profile,
                        seq_info.level,
                    );
                    if let Some(v) = state
                        .programs
                        .iter_mut()
                        .find_map(|p| p.video_streams.iter_mut().find(|v| v.pid == pid))
                    {
                        v.width = Some(seq_info.width);
                        v.height = Some(seq_info.height);
                        if let Some(fps) = seq_info.frame_rate {
                            v.frame_rate = Some(fps);
                            v.rate_from_bitstream = true;
                        }
                        v.profile = Some(seq_info.profile);
                        v.level = Some(seq_info.level);
                        v.sps_detected = true;
                    }
                }
            }
            0x1B => {
                // H.264/AVC — look for SPS NAL unit (type 7)
                if let Some(sps_info) = find_and_parse_h264_sps(es_data) {
                    tracing::info!(
                        "Media analysis: H.264 PID 0x{:04X}: {}x{}{}, profile={}, level={}",
                        pid,
                        sps_info.width,
                        sps_info.height,
                        sps_info
                            .frame_rate
                            .map(|f| format!(", {:.2} fps", f))
                            .unwrap_or_default(),
                        sps_info.profile,
                        sps_info.level,
                    );
                    if let Some(v) = state
                        .programs
                        .iter_mut()
                        .find_map(|p| p.video_streams.iter_mut().find(|v| v.pid == pid))
                    {
                        v.width = Some(sps_info.width);
                        v.height = Some(sps_info.height);
                        if let Some(fps) = sps_info.frame_rate {
                            v.frame_rate = Some(fps);
                            v.rate_from_bitstream = true;
                        }
                        v.profile = Some(sps_info.profile);
                        v.level = Some(sps_info.level);
                        v.sps_detected = true;
                    }
                }
            }
            0x24 => {
                // H.265/HEVC — look for SPS NAL unit (type 33). Each is read (none sets
                // `sps_detected`), so that a change of rate is followed: until 2026-11
                // an SPS with predicted reference picture sets stated none here, and
                // the measurement followed it.
                if let Some((sps_info, whole)) = find_and_parse_h265_sps(es_data)
                    && let Some(v) = state
                        .programs
                        .iter_mut()
                        .find_map(|p| p.video_streams.iter_mut().find(|v| v.pid == pid))
                    && sps_info.changes(v, whole)
                {
                    tracing::info!(
                        "Media analysis: H.265 PID 0x{:04X}: {}x{}{}, profile={}, level={}",
                        pid,
                        sps_info.width,
                        sps_info.height,
                        sps_info
                            .frame_rate
                            .map(|f| format!(", {:.2} fps", f))
                            .unwrap_or_default(),
                        sps_info.profile,
                        sps_info.level,
                    );
                    v.width = Some(sps_info.width);
                    v.height = Some(sps_info.height);
                    if let Some(fps) = sps_info.frame_rate {
                        v.frame_rate = Some(fps);
                        v.rate_from_bitstream = true;
                    } else if v.rate_from_bitstream {
                        // The SPS before it stated a rate: measured from here on.
                        v.frame_rate = None;
                        v.rate_from_bitstream = false;
                        v.ts_rate = Default::default();
                    }
                    v.profile = Some(sps_info.profile);
                    v.level = Some(sps_info.level);
                }
            }
            _ => {}
        }
    }

    // Timestamp-based frame rate — for as long as the bitstream states none.
    // Uses DTS (monotonic) when B-frames are present, PTS otherwise.
    let needs_ts_fps = state
        .programs
        .iter()
        .flat_map(|p| p.video_streams.iter())
        .any(|v| v.pid == pid && !v.rate_from_bitstream);

    if needs_ts_fps
        && let Some(ts) = extract_pes_decode_timestamp(payload)
            && let Some(v) = state
                .programs
                .iter_mut()
                .find_map(|p| p.video_streams.iter_mut().find(|v| v.pid == pid))
                && let Some((fps, note)) = v.ts_rate.observe(ts)
            {
                match note {
                    Some(RateNote::Settled) => tracing::info!(
                        "Media analysis: PID 0x{:04X} frame rate measured from DTS/PTS: {:.2} fps",
                        pid, fps
                    ),
                    Some(RateNote::Changing) => tracing::debug!(
                        "Media analysis: PID 0x{:04X} frame rate changing (DTS/PTS): {:.2} fps",
                        pid, fps
                    ),
                    None => {}
                }
                v.frame_rate = Some(fps);
            }
}

/// Timestamp span one frame-rate window covers (90 kHz): 2 s. A window's
/// rate is its frames over its span, so the jitter of the stamps inside it
/// cancels and only its two ends count — ±0.9 % on Chromium's capture-clock
/// stamps (single steps from 1 440 to 4 950 ticks at 30 fps), where 1 s
/// windows read ±1.8 %.
const RATE_WINDOW_90K: u64 = 180_000;

/// Windows the reported rate covers: the last ~10 s. Contiguous windows
/// share their ends, so the span's jitter is its two ends' over 10 s
/// (±0.2 % on Chromium's stamps), and a change too small to restart the
/// measurement — 30 to 29.97, a 1000/1001 step — has left it whole within
/// 10 s of the first window wholly past it.
const RATE_WINDOWS: usize = 5;

/// A window further than this from the reported rate (3 %) is a new rate,
/// and the windows before it are dropped: past a window's jitter, inside the
/// 4 % between the two closest standard rate families (24 / 25, 48 / 50).
const RATE_CHANGE: f64 = 0.03;

/// Windows this close to their mean (0.05 %, half a 1000/1001 step) are
/// steady: stamps clean enough that a change under [`RATE_CHANGE`] — 30 to
/// 29.97 — is a change worth a log line, and not the jitter of a capture
/// clock.
const RATE_STEADY: f64 = 0.0005;

/// Stream time (90 kHz) after one logged rate change before another is
/// logged at INFO: 60 s. A source that keeps changing (variable frame rate)
/// is logged at debug in between.
const RATE_LOG_HOLDOFF_90K: u64 = 60 * 90_000;

/// What a [`TimestampFrameRate`] reading says beyond the rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateNote {
    /// A rate that has held for [`RATE_WINDOWS`] windows and differs from
    /// the last one noted so: logged at INFO.
    Settled,
    /// A window more than [`RATE_CHANGE`] off: the measurement starts again.
    /// Logged at debug — a variable-frame-rate source does it every few
    /// seconds.
    Changing,
}

/// Frame rate of a video PID whose bitstream states none (no VUI timing —
/// WebRTC's OpenH264, many cameras), measured from its PES timestamps.
///
/// It was the mean step of the first 30 PES, set once for the life of the
/// flow: a WHIP publish from Chromium, which sends its first nine frames at
/// 15 fps before settling at 30, read 23.08 fps for the whole session and
/// for every publisher after it. Each window of [`RATE_WINDOW_90K`] is now
/// measured, and the rate reported is the frames over the span of the last
/// [`RATE_WINDOWS`] (~10 s): it settles through stamp jitter, a window more
/// than [`RATE_CHANGE`] off drops the windows before it (25 to 50 fps is
/// followed at the next window), and a smaller change (30 to 29.97) is
/// followed in full within ~10 s as the old windows roll out. A step
/// outside 1 200..=90 000 ticks (75 fps to 1 fps) is no frame — a
/// parameter-set PES at its picture's time, a gap, a timeline jump — and
/// counts towards nothing.
///
/// A new rate is noted ([`RateNote::Settled`], an INFO line) once it has
/// held for the whole span, and only when it differs from the rate noted
/// last — by [`RATE_CHANGE`], or by [`RATE_STEADY`] when every window
/// agrees that closely — and at most once in [`RATE_LOG_HOLDOFF_90K`] of
/// stream time; an INFO line every window as a variable-rate source moved
/// was what the measurement since the last change produced.
#[derive(Debug, Default)]
pub struct TimestampFrameRate {
    last_ts: Option<u64>,
    window_ticks: u64,
    window_frames: u64,
    /// `(ticks, frames)` of the last [`RATE_WINDOWS`] windows since the
    /// last change.
    windows: std::collections::VecDeque<(u64, u64)>,
    /// The rate last noted [`RateNote::Settled`].
    noted: Option<f64>,
    /// Stream time since then.
    since_noted_90k: u64,
}

impl TimestampFrameRate {
    /// One PES's timestamp (DTS, else PTS). Returns the rate when it closes
    /// a window, with what that reading says beyond it.
    pub fn observe(&mut self, ts: u64) -> Option<(f64, Option<RateNote>)> {
        let last = self.last_ts.replace(ts)?;
        let step = ts.wrapping_sub(last) & (PTS_MODULUS_90KHZ - 1);
        if !(1_200..=90_000).contains(&step) {
            return None;
        }
        self.window_ticks += step;
        self.window_frames += 1;
        if self.window_ticks < RATE_WINDOW_90K {
            return None;
        }
        let window = (self.window_ticks, self.window_frames);
        (self.window_ticks, self.window_frames) = (0, 0);
        self.since_noted_90k = self.since_noted_90k.saturating_add(window.0);

        let rate = |(ticks, frames): (u64, u64)| frames as f64 * 90_000.0 / ticks as f64;
        let off = |a: f64, b: f64| (a / b - 1.0).abs();
        let changing = self.reported().is_some_and(|reported| off(rate(window), reported) > RATE_CHANGE);
        if changing {
            self.windows.clear();
        }
        self.windows.push_back(window);
        if self.windows.len() > RATE_WINDOWS {
            self.windows.pop_front();
        }
        let reported = self.reported()?;

        let note = if changing {
            Some(RateNote::Changing)
        } else if self.windows.len() == RATE_WINDOWS {
            let steady = self.windows.iter().all(|&w| off(rate(w), reported) <= RATE_STEADY);
            let differs = self.noted.is_none_or(|noted| {
                let by = off(reported, noted);
                by > RATE_CHANGE || (steady && by > RATE_STEADY)
            });
            let due = self.noted.is_none() || self.since_noted_90k >= RATE_LOG_HOLDOFF_90K;
            (differs && due).then(|| {
                (self.noted, self.since_noted_90k) = (Some(reported), 0);
                RateNote::Settled
            })
        } else {
            None
        };
        Some((reported, note))
    }

    /// Frames over span of the windows held.
    fn reported(&self) -> Option<f64> {
        let (ticks, frames) = self.windows.iter().fold((0, 0), |(t, f), &(wt, wf)| (t + wt, f + wf));
        (ticks > 0).then_some(frames as f64 * 90_000.0 / ticks as f64)
    }
}

/// Extract a monotonic decode timestamp from a PES header for frame rate measurement.
/// Returns DTS when present (B-frames), otherwise PTS (which is monotonic when no B-frames).
/// Value is a 33-bit timestamp in 90kHz clock ticks.
fn extract_pes_decode_timestamp(pes: &[u8]) -> Option<u64> {
    // PES header: [0x00, 0x00, 0x01, stream_id, len_hi, len_lo, flags1, flags2, hdr_data_len, ...]
    // flags2 byte (index 7): bits 7-6 = PTS_DTS_flags
    //   0b10 = PTS only (no B-frames, PTS is monotonic)
    //   0b11 = PTS + DTS (B-frames present, use DTS)
    if pes.len() < 14 {
        return None;
    }
    let pts_dts_flags = (pes[7] >> 6) & 0x03;
    if pts_dts_flags == 0b11 && pes.len() >= 19 {
        // DTS present — 5 bytes starting at index 14 (after the 5-byte PTS)
        let b = &pes[14..19];
        let dts = (((b[0] as u64 >> 1) & 0x07) << 30)
            | ((b[1] as u64) << 22)
            | (((b[2] as u64 >> 1) & 0x7F) << 15)
            | ((b[3] as u64) << 7)
            | ((b[4] as u64 >> 1) & 0x7F);
        return Some(dts);
    }
    if pts_dts_flags == 0b10 {
        // PTS only — monotonic (no B-frames)
        let b = &pes[9..14];
        let pts = (((b[0] as u64 >> 1) & 0x07) << 30)
            | ((b[1] as u64) << 22)
            | (((b[2] as u64 >> 1) & 0x7F) << 15)
            | ((b[3] as u64) << 7)
            | ((b[4] as u64 >> 1) & 0x7F);
        return Some(pts);
    }
    None
}

/// Try to extract audio codec details from a PES-start TS packet.
fn try_parse_audio_pes(pkt: &[u8], pid: u16, state: &mut MediaAnalysisState) {
    let payload_start = ts_payload_offset(pkt);
    if payload_start >= TS_PACKET_SIZE {
        return;
    }

    let payload = &pkt[payload_start..];

    // Check PES start code
    if payload.len() < 9 || payload[0] != 0x00 || payload[1] != 0x00 || payload[2] != 0x01 {
        return;
    }

    let pes_header_data_len = payload[8] as usize;
    let es_start = 9 + pes_header_data_len;
    if es_start + 4 > payload.len() {
        return;
    }
    let es_data = &payload[es_start..];

    // Look up the stream's PMT-declared type so we know which framing to expect.
    let stream_type = state
        .programs
        .iter()
        .flat_map(|p| p.audio_streams.iter())
        .find(|a| a.pid == pid)
        .map(|a| a.stream_type);

    match stream_type {
        // MPEG-1 / MPEG-2 audio (Layer I/II/III) — 4-byte header beginning 0xFFE_.
        Some(0x03) | Some(0x04) => {
            if es_data.len() >= 4
                && let Some(mp) = parse_mpeg_audio_header(es_data)
                    && let Some(a) = state
                        .programs
                        .iter_mut()
                        .find_map(|p| p.audio_streams.iter_mut().find(|a| a.pid == pid))
                    {
                        a.sample_rate_hz = Some(mp.sample_rate);
                        a.channels = Some(mp.channels);
                        a.codec = mp.codec_name;
                        a.header_detected = true;
                        tracing::info!(
                            "Media analysis: MPEG audio PID 0x{:04X}: {} Hz, {} ch, {}",
                            pid,
                            mp.sample_rate,
                            mp.channels,
                            a.codec,
                        );
                    }
        }
        // AAC-LATM (LOAS) — sync 0x2B7 in the top 11 bits. Real broadcasts
        // emit the full StreamMuxConfig in the first frame after a
        // multiplexer reconfiguration and reuse it (`useSameStreamMux=1`)
        // on every subsequent frame. We cache the parsed config per-PID
        // on the audio stream state so reused-config frames still latch
        // sample rate / channels / profile onto the dashboard.
        Some(0x11) => {
            if es_data.len() < 3 || es_data[0] != 0x56 || (es_data[1] & 0xE0) != 0xE0 {
                return;
            }
            let parsed = parse_loas_frame(es_data);
            if let Some(a) = state
                .programs
                .iter_mut()
                .find_map(|p| p.audio_streams.iter_mut().find(|a| a.pid == pid))
            {
                match parsed {
                    LoasParseResult::FullConfig(asc) => {
                        a.sample_rate_hz = Some(asc.sample_rate);
                        a.channels = Some(asc.channels);
                        a.codec = asc.profile_name.clone();
                        a.header_detected = true;
                        a.latm_cached = Some(crate::stats::collector::LatmCachedConfig {
                            sample_rate: asc.sample_rate,
                            channels: asc.channels,
                            profile_name: asc.profile_name.clone(),
                        });
                        tracing::info!(
                            "Media analysis: AAC-LATM PID 0x{:04X}: {} Hz, {} ch, {} (config frame)",
                            pid,
                            asc.sample_rate,
                            asc.channels,
                            a.codec,
                        );
                    }
                    LoasParseResult::ReuseSameMux => {
                        // Frame says "use the same StreamMuxConfig as last
                        // time". If we have a cached config for this PID
                        // (latched from an earlier `FullConfig` frame),
                        // reapply it to the live state — this is the
                        // dominant case in real broadcasts.
                        if !a.header_detected
                            && let Some(cached) = a.latm_cached.clone() {
                                a.sample_rate_hz = Some(cached.sample_rate);
                                a.channels = Some(cached.channels);
                                a.codec = cached.profile_name;
                                a.header_detected = true;
                                tracing::info!(
                                    "Media analysis: AAC-LATM PID 0x{:04X}: latched from cached \
                                     StreamMuxConfig ({} Hz, {} ch, {})",
                                    pid,
                                    cached.sample_rate,
                                    cached.channels,
                                    a.codec,
                                );
                            }
                    }
                    LoasParseResult::Unsupported => {}
                }
            }
        }
        // AAC-ADTS (stream_type 0x0F) — sync 0xFFF.
        _ => {
            if es_data.len() >= 7 && es_data[0] == 0xFF && (es_data[1] & 0xF0) == 0xF0
                && let Some(adts) = parse_adts_header(es_data)
                    && let Some(a) = state
                        .programs
                        .iter_mut()
                        .find_map(|p| p.audio_streams.iter_mut().find(|a| a.pid == pid))
                    {
                        a.sample_rate_hz = Some(adts.sample_rate);
                        a.channels = Some(adts.channels);
                        a.codec = adts.profile_name;
                        a.header_detected = true;
                        tracing::info!(
                            "Media analysis: AAC PID 0x{:04X}: {} Hz, {} ch, {}",
                            pid,
                            adts.sample_rate,
                            adts.channels,
                            a.codec,
                        );
                    }
        }
    }
}

// ── H.264 SPS Parser ────────────────────────────────────────────────────

struct SpsInfo {
    width: u16,
    height: u16,
    frame_rate: Option<f64>,
    profile: String,
    level: String,
}

impl SpsInfo {
    /// Whether this SPS says other of `v` than the last one did. One that is
    /// not `whole` may go on in the next packet, and says nothing of the rate
    /// where it has none.
    fn changes(&self, v: &VideoStreamState, whole: bool) -> bool {
        let stated = v.frame_rate.filter(|_| v.rate_from_bitstream);
        (Some(self.width), Some(self.height)) != (v.width, v.height)
            || Some(&self.profile) != v.profile.as_ref()
            || Some(&self.level) != v.level.as_ref()
            || (self.frame_rate != stated && (whole || self.frame_rate.is_some()))
    }
}

/// Find a H.264 SPS NAL unit in elementary stream data and parse it.
fn find_and_parse_h264_sps(data: &[u8]) -> Option<SpsInfo> {
    // Look for NAL start codes (0x00 0x00 0x01 or 0x00 0x00 0x00 0x01)
    let mut i = 0;
    while i + 4 < data.len() {
        let nal_start = if data[i] == 0x00 && data[i + 1] == 0x00 && data[i + 2] == 0x01 {
            Some(i + 3)
        } else if i + 4 < data.len()
            && data[i] == 0x00
            && data[i + 1] == 0x00
            && data[i + 2] == 0x00
            && data[i + 3] == 0x01
        {
            Some(i + 4)
        } else {
            None
        };

        if let Some(start) = nal_start {
            if start < data.len() {
                let nal_type = data[start] & 0x1F;
                if nal_type == 7 {
                    // SPS
                    // Find end of this NAL unit
                    let end = find_nal_end(data, start);
                    let sps_bytes = remove_emulation_prevention(&data[start..end]);
                    return parse_h264_sps(&sps_bytes);
                }
            }
            i = start;
        } else {
            i += 1;
        }
    }

    // Also try without start code — some PES packets have SPS directly
    if !data.is_empty() && (data[0] & 0x1F) == 7 {
        let sps_bytes = remove_emulation_prevention(data);
        return parse_h264_sps(&sps_bytes);
    }

    None
}

/// Parse H.264 SPS NAL unit (starting from the NAL header byte). `None`, and
/// so no resolution, profile or frame rate off it, also for a size, crop or
/// scaling list out of range (`engine::h264_sps`).
fn parse_h264_sps(data: &[u8]) -> Option<SpsInfo> {
    if data.len() < 4 {
        return None;
    }

    let mut reader = BitReader::new(&data[1..]); // Skip NAL header byte

    let profile_idc = reader.read_bits(8)? as u8;
    let _constraint_flags = reader.read_bits(8)?; // constraint_set0..5_flag + reserved
    let level_idc = reader.read_bits(8)? as u8;
    let _seq_parameter_set_id = reader.read_exp_golomb()?; // seq_parameter_set_id

    // For High profile and above, parse chroma/scaling info
    let mut chroma_format_idc = 1u32; // Default
    if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma_format_idc = reader.read_exp_golomb()?;
        if chroma_format_idc == 3 {
            reader.read_bits(1)?; // separate_colour_plane_flag
        }
        reader.read_exp_golomb()?; // bit_depth_luma_minus8
        reader.read_exp_golomb()?; // bit_depth_chroma_minus8
        reader.read_bits(1)?; // qpprime_y_zero_transform_bypass_flag
        let seq_scaling_matrix_present = reader.read_bits(1)?;
        if seq_scaling_matrix_present == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                let present = reader.read_bits(1)?;
                if present == 1 {
                    skip_scaling_list(if i < 6 { 16 } else { 64 }, || reader.read_signed_exp_golomb())?;
                }
            }
        }
    }

    reader.read_exp_golomb()?; // log2_max_frame_num_minus4
    let pic_order_cnt_type = reader.read_exp_golomb()?;
    if pic_order_cnt_type == 0 {
        reader.read_exp_golomb()?; // log2_max_pic_order_cnt_lsb_minus4
    } else if pic_order_cnt_type == 1 {
        reader.read_bits(1)?; // delta_pic_order_always_zero_flag
        reader.read_signed_exp_golomb()?; // offset_for_non_ref_pic
        reader.read_signed_exp_golomb()?; // offset_for_top_to_bottom_field
        let num_ref_frames_in_pic_order_cnt_cycle = reader.read_exp_golomb()?;
        for _ in 0..num_ref_frames_in_pic_order_cnt_cycle {
            reader.read_signed_exp_golomb()?;
        }
    }

    reader.read_exp_golomb()?; // max_num_ref_frames
    reader.read_bits(1)?; // gaps_in_frame_num_value_allowed_flag

    let pic_width_in_mbs_minus1 = reader.read_exp_golomb()?;
    let pic_height_in_map_units_minus1 = reader.read_exp_golomb()?;
    let frame_mbs_only_flag = reader.read_bits(1)?;

    if frame_mbs_only_flag == 0 {
        reader.read_bits(1)?; // mb_adaptive_frame_field_flag
    }

    reader.read_bits(1)?; // direct_8x8_inference_flag

    let frame_cropping_flag = reader.read_bits(1)?;
    let crop = if frame_cropping_flag == 1 {
        (
            reader.read_exp_golomb()?,
            reader.read_exp_golomb()?,
            reader.read_exp_golomb()?,
            reader.read_exp_golomb()?,
        )
    } else {
        (0, 0, 0, 0)
    };

    // Calculate dimensions
    let sub_width_c: u32 = if chroma_format_idc == 3 { 1 } else { 2 };
    let sub_height_c: u32 = if chroma_format_idc == 1 { 2 } else { 1 };
    let crop_unit_x = if chroma_format_idc == 0 { 1 } else { sub_width_c };
    let crop_unit_y = if chroma_format_idc == 0 {
        2 - frame_mbs_only_flag
    } else {
        sub_height_c * (2 - frame_mbs_only_flag)
    };

    let (width, height) = picture_size(
        pic_width_in_mbs_minus1,
        pic_height_in_map_units_minus1,
        frame_mbs_only_flag == 1,
        crop,
        (crop_unit_x, crop_unit_y),
    )?;

    // Try to get timing info (VUI parameters)
    let mut frame_rate = None;
    let vui_present = reader.read_bits(1).unwrap_or(0);
    if vui_present == 1 {
        frame_rate = parse_h264_vui_timing(&mut reader);
    }

    let profile = match profile_idc {
        66 => "Baseline",
        77 => "Main",
        88 => "Extended",
        100 => "High",
        110 => "High 10",
        122 => "High 4:2:2",
        244 => "High 4:4:4 Predictive",
        _ => "Unknown",
    };

    let level = format!("{}.{}", level_idc / 10, level_idc % 10);

    Some(SpsInfo {
        // At most 16384.
        width: width as u16,
        height: height as u16,
        frame_rate,
        profile: profile.to_string(),
        level,
    })
}

/// Parse VUI timing info from H.264 SPS to extract frame rate.
fn parse_h264_vui_timing(reader: &mut BitReader) -> Option<f64> {
    // aspect_ratio_info_present_flag
    if reader.read_bits(1)? == 1 {
        let sar_idc = reader.read_bits(8)?;
        if sar_idc == 255 {
            // Extended_SAR
            reader.read_bits(16)?; // sar_width
            reader.read_bits(16)?; // sar_height
        }
    }
    // overscan_info_present_flag
    if reader.read_bits(1)? == 1 {
        reader.read_bits(1)?; // overscan_appropriate_flag
    }
    // video_signal_type_present_flag
    if reader.read_bits(1)? == 1 {
        reader.read_bits(3)?; // video_format
        reader.read_bits(1)?; // video_full_range_flag
        if reader.read_bits(1)? == 1 {
            // colour_description_present_flag
            reader.read_bits(8)?; // colour_primaries
            reader.read_bits(8)?; // transfer_characteristics
            reader.read_bits(8)?; // matrix_coefficients
        }
    }
    // chroma_loc_info_present_flag
    if reader.read_bits(1)? == 1 {
        reader.read_exp_golomb()?;
        reader.read_exp_golomb()?;
    }
    // timing_info_present_flag
    if reader.read_bits(1)? == 1 {
        let num_units_in_tick = reader.read_bits(32)?;
        let time_scale = reader.read_bits(32)?;
        // A tick is a field's time.
        return vui_frame_rate(num_units_in_tick, time_scale, 2.0);
    }
    None
}

/// From here on the rate a VUI states is taken for a clock's, not the
/// pictures': 1000 is what FFmpeg's libx264 writes for a millisecond time
/// base, 90000 for MPEG's. The levels of H.265 allow 300 pictures a second
/// (fR, §A.4.2), and a high-speed source may state over three times that.
const VUI_CLOCK_RATE: f64 = 1000.0;

/// The frame rate a VUI's timing states. `None`, so that it is measured from
/// the timestamps instead, for one that is not above 0 and under
/// [`VUI_CLOCK_RATE`]. Until 2026-11 a `time_scale` of 0 was a rate of 0 fps,
/// and any other was taken whatever it came to.
fn vui_frame_rate(num_units_in_tick: u32, time_scale: u32, ticks_per_frame: f64) -> Option<f64> {
    let rate = f64::from(time_scale) / (ticks_per_frame * f64::from(num_units_in_tick));
    (rate > 0.0 && rate < VUI_CLOCK_RATE).then_some(rate)
}

// ── H.265 SPS Parser ────────────────────────────────────────────────────

/// Find a H.265 SPS NAL unit in elementary stream data and parse it. With it,
/// whether all of it is there, as another NAL unit behind it shows.
fn find_and_parse_h265_sps(data: &[u8]) -> Option<(SpsInfo, bool)> {
    let mut i = 0;
    while i + 4 < data.len() {
        let nal_start = if data[i] == 0x00 && data[i + 1] == 0x00 && data[i + 2] == 0x01 {
            Some(i + 3)
        } else if i + 4 < data.len()
            && data[i] == 0x00
            && data[i + 1] == 0x00
            && data[i + 2] == 0x00
            && data[i + 3] == 0x01
        {
            Some(i + 4)
        } else {
            None
        };

        if let Some(start) = nal_start {
            if start + 1 < data.len() {
                let nal_type = (data[start] >> 1) & 0x3F;
                if nal_type == 33 {
                    // SPS
                    let end = find_nal_end(data, start);
                    let sps_bytes = remove_emulation_prevention(&data[start..end]);
                    return Some((parse_h265_sps(&sps_bytes)?, end < data.len()));
                }
            }
            i = start;
        } else {
            i += 1;
        }
    }
    None
}

/// Parse H.265 SPS NAL unit. `None`, and so no resolution, profile or frame
/// rate off it, also for a size or crop out of range (`engine::hevc_sps`).
/// What is out of range past those costs the frame rate alone, as what cannot
/// be read there does.
fn parse_h265_sps(data: &[u8]) -> Option<SpsInfo> {
    if data.len() < 4 {
        return None;
    }

    let mut reader = BitReader::new(&data[2..]); // Skip 2-byte NAL header

    let _sps_video_parameter_set_id = reader.read_bits(4)?;
    let sps_max_sub_layers_minus1 = reader.read_bits(3)?;
    let _sps_temporal_id_nesting_flag = reader.read_bits(1)?;

    // profile_tier_level
    let general_profile_idc = reader.read_bits(5)? as u8; // general_profile_space(2) + general_tier_flag(1) + (we just read 5 to get profile)
    // Actually: general_profile_space(2), general_tier_flag(1), general_profile_idc(5)
    // Let me re-read correctly
    // We already read 4 bits above incorrectly. Let me restart the profile parsing.
    // The profile_tier_level structure is complex. For simplicity, extract key fields:

    // We need to re-approach. After the NAL header (2 bytes), SPS starts with:
    // sps_video_parameter_set_id (4 bits) - already read
    // sps_max_sub_layers_minus1 (3 bits) - already read
    // sps_temporal_id_nesting_flag (1 bit) - already read
    // Then profile_tier_level(1, sps_max_sub_layers_minus1)

    // profile_tier_level:
    // general_profile_space (2), general_tier_flag (1), general_profile_idc (5)
    let _general_profile_space = (general_profile_idc >> 3) & 0x03;
    let _general_tier_flag = (general_profile_idc >> 2) & 0x01;
    let _profile_idc = general_profile_idc & 0x1F;

    // Let me simplify: skip profile_tier_level entirely and just get resolution
    // profile_tier_level is 11 bytes minimum for the general part
    // general_profile_space(2) + general_tier_flag(1) + general_profile_idc(5) = 1 byte
    // general_profile_compatibility_flags(32) = 4 bytes
    // general_constraint_indicator_flags(48) = 6 bytes
    // general_level_idc(8) = 1 byte
    // = 12 bytes (96 bits) for the general part
    // Then sub_layer info if sps_max_sub_layers_minus1 > 0

    // We already consumed 5 bits (wrongly). Let's just consume remaining bits for profile_tier_level.
    // Restart with a cleaner approach:
    let reader2 = BitReader::new(&data[2..]);
    parse_h265_sps_clean(reader2, sps_max_sub_layers_minus1 as u8)
}

fn parse_h265_sps_clean(mut reader: BitReader, sps_max_sub_layers_minus1: u8) -> Option<SpsInfo> {
    let _sps_video_parameter_set_id = reader.read_bits(4)?;
    let _sps_max_sub_layers_minus1 = reader.read_bits(3)?;
    let _sps_temporal_id_nesting_flag = reader.read_bits(1)?;

    // profile_tier_level(1, sps_max_sub_layers_minus1)
    let _general_profile_space = reader.read_bits(2)?;
    let _general_tier_flag = reader.read_bits(1)?;
    let general_profile_idc = reader.read_bits(5)? as u8;
    let _general_profile_compat = reader.read_bits(32)?; // 32 compatibility flags
    // 48 bits of constraint flags
    reader.read_bits(32)?;
    reader.read_bits(16)?;
    let general_level_idc = reader.read_bits(8)? as u8;

    hevc_sps::skip_sub_layers(u32::from(sps_max_sub_layers_minus1), |n| reader.read_bits(n))?;

    let _sps_seq_parameter_set_id = reader.read_exp_golomb()?;
    let chroma_format_idc = reader.read_exp_golomb()?;
    if chroma_format_idc == 3 {
        reader.read_bits(1)?; // separate_colour_plane_flag
    }

    let pic_width_in_luma_samples = reader.read_exp_golomb()?;
    let pic_height_in_luma_samples = reader.read_exp_golomb()?;

    let conformance_window_flag = reader.read_bits(1)?;
    let conf_win = if conformance_window_flag == 1 {
        (
            reader.read_exp_golomb()?,
            reader.read_exp_golomb()?,
            reader.read_exp_golomb()?,
            reader.read_exp_golomb()?,
        )
    } else {
        (0, 0, 0, 0)
    };
    let sub_width_c: u32 = if chroma_format_idc == 1 || chroma_format_idc == 2 { 2 } else { 1 };
    let sub_height_c: u32 = if chroma_format_idc == 1 { 2 } else { 1 };
    let (width, height) = hevc_sps::picture_size(
        pic_width_in_luma_samples,
        pic_height_in_luma_samples,
        conf_win,
        (sub_width_c, sub_height_c),
    )?;

    // Parse remaining SPS fields to reach VUI (ITU-T H.265 §7.3.2.2.1)
    // Wrapped in a closure so any parse failure falls back to frame_rate: None
    let frame_rate = (|| -> Option<f64> {
        let bit_depth_luma_minus8 = reader.read_exp_golomb()?;
        let bit_depth_chroma_minus8 = reader.read_exp_golomb()?;
        let log2_max_pic_order_cnt_lsb_minus4 = reader.read_exp_golomb()?;
        tracing::trace!(
            "H.265 SPS VUI parse: bit_depth_luma_m8={}, bit_depth_chroma_m8={}, log2_max_poc_lsb_m4={}",
            bit_depth_luma_minus8, bit_depth_chroma_minus8, log2_max_pic_order_cnt_lsb_minus4
        );

        let sps_sub_layer_ordering_info_present_flag = reader.read_bits(1)?;
        let start = if sps_sub_layer_ordering_info_present_flag == 1 {
            0
        } else {
            sps_max_sub_layers_minus1
        };
        for _ in start..=sps_max_sub_layers_minus1 {
            reader.read_exp_golomb()?; // max_dec_pic_buffering_minus1
            reader.read_exp_golomb()?; // max_num_reorder_pics
            reader.read_exp_golomb()?; // max_latency_increase_plus1
        }
        tracing::trace!("H.265 SPS VUI parse: passed sub-layer ordering");

        let _log2_min_luma_coding_block_size_minus3 = reader.read_exp_golomb()?;
        let _log2_diff_max_min_luma_coding_block_size = reader.read_exp_golomb()?;
        let _log2_min_luma_transform_block_size_minus2 = reader.read_exp_golomb()?;
        let _log2_diff_max_min_luma_transform_block_size = reader.read_exp_golomb()?;
        let _max_transform_hierarchy_depth_inter = reader.read_exp_golomb()?;
        let _max_transform_hierarchy_depth_intra = reader.read_exp_golomb()?;

        let scaling_list_enabled_flag = reader.read_bits(1)?;
        tracing::trace!("H.265 SPS VUI parse: scaling_list_enabled={}", scaling_list_enabled_flag);
        if scaling_list_enabled_flag == 1 {
            let sps_scaling_list_data_present_flag = reader.read_bits(1)?;
            if sps_scaling_list_data_present_flag == 1 {
                skip_h265_scaling_list_data(&mut reader)?;
            }
        }

        let amp_enabled = reader.read_bits(1)?; // amp_enabled_flag
        let sao_enabled = reader.read_bits(1)?; // sample_adaptive_offset_enabled_flag

        let pcm_enabled_flag = reader.read_bits(1)?;
        tracing::trace!("H.265 SPS VUI parse: amp={}, sao={}, pcm={}", amp_enabled, sao_enabled, pcm_enabled_flag);
        if pcm_enabled_flag == 1 {
            reader.read_bits(4)?; // pcm_sample_bit_depth_luma_minus1
            reader.read_bits(4)?; // pcm_sample_bit_depth_chroma_minus1
            reader.read_exp_golomb()?; // log2_min_pcm_luma_coding_block_size_minus3
            reader.read_exp_golomb()?; // log2_diff_max_min_pcm_luma_coding_block_size
            reader.read_bits(1)?; // pcm_loop_filter_disabled_flag
        }

        hevc_sps::skip_ref_pic_sets(
            &mut reader,
            log2_max_pic_order_cnt_lsb_minus4,
            BitReader::read_bits,
            BitReader::read_exp_golomb,
        )?;
        tracing::trace!("H.265 SPS VUI parse: passed reference picture sets");

        let temporal_mvp = reader.read_bits(1)?; // sps_temporal_mvp_enabled_flag
        let strong_intra = reader.read_bits(1)?; // strong_intra_smoothing_enabled_flag

        let vui_parameters_present_flag = reader.read_bits(1)?;
        tracing::trace!(
            "H.265 SPS VUI parse: temporal_mvp={}, strong_intra={}, vui_present={}",
            temporal_mvp, strong_intra, vui_parameters_present_flag
        );
        if vui_parameters_present_flag == 1 {
            let result = parse_h265_vui_timing(&mut reader);
            tracing::trace!("H.265 SPS VUI parse: vui_timing result={:?}", result);
            return result;
        }
        None
    })();

    let profile = match general_profile_idc {
        1 => "Main",
        2 => "Main 10",
        3 => "Main Still Picture",
        4 => "Range Extensions",
        5 => "High Throughput",
        _ => "Unknown",
    };

    let level = format!(
        "{}.{}",
        general_level_idc / 30,
        (general_level_idc % 30) / 3
    );

    Some(SpsInfo {
        // At most 16384.
        width: width as u16,
        height: height as u16,
        frame_rate,
        profile: profile.to_string(),
        level,
    })
}

/// Parse VUI timing info from H.265 SPS to extract frame rate.
/// Nearly identical to H.264 VUI, but H.265 timing uses `vui_num_units_in_tick`
/// and `vui_time_scale` directly (no ×2 divisor like H.264).
fn parse_h265_vui_timing(reader: &mut BitReader) -> Option<f64> {
    // aspect_ratio_info_present_flag
    if reader.read_bits(1)? == 1 {
        let sar_idc = reader.read_bits(8)?;
        if sar_idc == 255 {
            reader.read_bits(16)?; // sar_width
            reader.read_bits(16)?; // sar_height
        }
    }
    // overscan_info_present_flag
    if reader.read_bits(1)? == 1 {
        reader.read_bits(1)?; // overscan_appropriate_flag
    }
    // video_signal_type_present_flag
    if reader.read_bits(1)? == 1 {
        reader.read_bits(3)?; // video_format
        reader.read_bits(1)?; // video_full_range_flag
        if reader.read_bits(1)? == 1 {
            // colour_description_present_flag
            reader.read_bits(8)?; // colour_primaries
            reader.read_bits(8)?; // transfer_characteristics
            reader.read_bits(8)?; // matrix_coefficients
        }
    }
    // chroma_loc_info_present_flag
    if reader.read_bits(1)? == 1 {
        reader.read_exp_golomb()?; // chroma_sample_loc_type_top_field
        reader.read_exp_golomb()?; // chroma_sample_loc_type_bottom_field
    }
    // neutral_chroma_indication_flag, field_seq_flag, frame_field_info_present_flag
    reader.read_bits(1)?;
    reader.read_bits(1)?;
    reader.read_bits(1)?;
    // default_display_window_flag
    if reader.read_bits(1)? == 1 {
        reader.read_exp_golomb()?; // def_disp_win_left_offset
        reader.read_exp_golomb()?; // def_disp_win_right_offset
        reader.read_exp_golomb()?; // def_disp_win_top_offset
        reader.read_exp_golomb()?; // def_disp_win_bottom_offset
    }
    // vui_timing_info_present_flag
    let timing_info_present = reader.read_bits(1)?;
    tracing::trace!("H.265 VUI: timing_info_present={}", timing_info_present);
    if timing_info_present == 1 {
        let num_units_in_tick = reader.read_bits(32)?;
        let time_scale = reader.read_bits(32)?;
        tracing::trace!("H.265 VUI: num_units_in_tick={}, time_scale={}", num_units_in_tick, time_scale);
        return vui_frame_rate(num_units_in_tick, time_scale, 1.0);
    }
    None
}

/// Skip H.265 scaling list data (ITU-T H.265 §7.3.4).
fn skip_h265_scaling_list_data(reader: &mut BitReader) -> Option<()> {
    for size_id in 0..4u32 {
        let count = if size_id == 3 { 2 } else { 6 };
        for _ in 0..count {
            let scaling_list_pred_mode_flag = reader.read_bits(1)?;
            if scaling_list_pred_mode_flag == 0 {
                reader.read_exp_golomb()?; // scaling_list_pred_matrix_id_delta
            } else {
                let coef_num = std::cmp::min(64, 1 << (4 + (size_id << 1)));
                if size_id > 1 {
                    reader.read_signed_exp_golomb()?; // scaling_list_dc_coef_minus8
                }
                for _ in 0..coef_num {
                    reader.read_signed_exp_golomb()?; // scaling_list_delta_coef
                }
            }
        }
    }
    Some(())
}

// ── MPEG-1 / MPEG-2 Sequence Header Parser ──────────────────────────────

/// Frame rate codes from MPEG-2 13818-2 Table 6-4.
const MPEG2_FRAME_RATES: [Option<f64>; 9] = [
    None,
    Some(24000.0 / 1001.0),
    Some(24.0),
    Some(25.0),
    Some(30000.0 / 1001.0),
    Some(30.0),
    Some(50.0),
    Some(60000.0 / 1001.0),
    Some(60.0),
];

/// Locate `sequence_header` (start code `0x000001B3`) in an elementary stream
/// buffer and parse it. If a `sequence_extension` (`0x000001B5`) follows we
/// fold its 2-bit horizontal/vertical extensions in to lift the size to the
/// 14-bit HD range.
fn find_and_parse_mpeg2_sequence(data: &[u8]) -> Option<SpsInfo> {
    let mut i = 0;
    while i + 4 <= data.len() {
        if data[i] == 0x00 && data[i + 1] == 0x00 && data[i + 2] == 0x01 && data[i + 3] == 0xB3 {
            let body = &data[i + 4..];
            if body.len() < 8 {
                return None;
            }
            // 12 bits horizontal_size, 12 bits vertical_size, 4 bits aspect_ratio,
            // 4 bits frame_rate_code.
            let mut w = ((body[0] as u32) << 4) | ((body[1] >> 4) as u32);
            let mut h = (((body[1] & 0x0F) as u32) << 8) | (body[2] as u32);
            let frame_rate_code = (body[3] & 0x0F) as usize;
            let frame_rate = MPEG2_FRAME_RATES
                .get(frame_rate_code)
                .copied()
                .flatten();

            // Default to MPEG-1 / MPEG-2 Main@Main if no extension is found.
            let mut profile = "Main".to_string();
            let mut level = "Main".to_string();

            // Look for sequence_extension immediately after this header — skip
            // forward past optional load_intra_quantiser_matrix /
            // load_non_intra_quantiser_matrix to find the next start code.
            if let Some(ext) = find_next_start_code(body, 8)
                && ext.code == 0xB5 && ext.body.len() >= 6 {
                    let id = (ext.body[0] >> 4) & 0x0F;
                    if id == 1 {
                        // sequence_extension layout (8 bits skipped above for id+1 nibble):
                        // profile_and_level_indication 8 bits
                        // progressive_sequence          1
                        // chroma_format                 2
                        // horizontal_size_extension     2
                        // vertical_size_extension       2
                        let pli = ((ext.body[0] & 0x0F) << 4) | ((ext.body[1] >> 4) & 0x0F);
                        // bits 6..4 of the 8-bit pli are profile, bits 3..0 are level.
                        let profile_code = (pli >> 4) & 0x07;
                        let level_code = pli & 0x0F;
                        profile = match profile_code {
                            1 => "High".to_string(),
                            2 => "Spatially Scalable".to_string(),
                            3 => "SNR Scalable".to_string(),
                            4 => "Main".to_string(),
                            5 => "Simple".to_string(),
                            _ => format!("Profile {}", profile_code),
                        };
                        level = match level_code {
                            4 => "High".to_string(),
                            6 => "High-1440".to_string(),
                            8 => "Main".to_string(),
                            10 => "Low".to_string(),
                            _ => format!("Level {}", level_code),
                        };
                        // horizontal_size_extension (2 bits) = bits 1..0 of byte ext.body[2]>>5..,
                        // vertical_size_extension (2 bits) = next 2 bits.
                        // Layout:
                        // ext.body[1] low nibble: progressive(1) chroma(2) hsize_ext(top1)
                        // ext.body[2] high bits: hsize_ext(low1) vsize_ext(2) bitrate_ext_top(...)
                        let hsize_ext =
                            (((ext.body[1] & 0x01) as u32) << 1) | ((ext.body[2] >> 7) as u32);
                        let vsize_ext = ((ext.body[2] >> 5) & 0x03) as u32;
                        w |= hsize_ext << 12;
                        h |= vsize_ext << 12;
                    }
                }

            if w == 0 || h == 0 {
                return None;
            }
            return Some(SpsInfo {
                width: w as u16,
                height: h as u16,
                frame_rate,
                profile,
                level,
            });
        }
        i += 1;
    }
    None
}

struct StartCodeRef<'a> {
    code: u8,
    body: &'a [u8],
}

/// Walk a buffer searching for the next MPEG-2 start code (`0x000001XX`).
fn find_next_start_code(data: &[u8], from: usize) -> Option<StartCodeRef<'_>> {
    let mut i = from;
    while i + 4 <= data.len() {
        if data[i] == 0x00 && data[i + 1] == 0x00 && data[i + 2] == 0x01 {
            return Some(StartCodeRef {
                code: data[i + 3],
                body: &data[i + 4..],
            });
        }
        i += 1;
    }
    None
}

// ── MPEG Audio (Layer I/II/III) Header Parser ───────────────────────────

struct MpegAudioInfo {
    sample_rate: u32,
    channels: u8,
    codec_name: String,
}

/// Parse a 4-byte MPEG-1/MPEG-2/MPEG-2.5 audio frame header. Only the fields
/// needed for analytics — sample rate, channel count, codec label — are
/// extracted; the bit-rate index is intentionally ignored.
fn parse_mpeg_audio_header(data: &[u8]) -> Option<MpegAudioInfo> {
    if data.len() < 4 {
        return None;
    }
    // Sync: 11 bits set.
    if data[0] != 0xFF || (data[1] & 0xE0) != 0xE0 {
        return None;
    }
    let version = (data[1] >> 3) & 0x03; // 00=MPEG2.5, 10=MPEG2, 11=MPEG1, 01=reserved
    let layer = (data[1] >> 1) & 0x03; // 11=I, 10=II, 01=III, 00=reserved
    if version == 0b01 || layer == 0b00 {
        return None;
    }
    let sr_idx = ((data[2] >> 2) & 0x03) as usize;
    if sr_idx >= 3 {
        return None;
    }
    // Sample-rate matrix: rows = sr_idx, cols = version bits
    // (MPEG1 / MPEG2 / MPEG2.5).
    let sample_rate: u32 = match (version, sr_idx) {
        (0b11, 0) => 44100, // MPEG-1
        (0b11, 1) => 48000,
        (0b11, 2) => 32000,
        (0b10, 0) => 22050, // MPEG-2
        (0b10, 1) => 24000,
        (0b10, 2) => 16000,
        (0b00, 0) => 11025, // MPEG-2.5
        (0b00, 1) => 12000,
        (0b00, 2) => 8000,
        _ => return None,
    };
    let mode = (data[3] >> 6) & 0x03; // 00=stereo, 01=jstereo, 10=dual, 11=mono
    let channels: u8 = if mode == 0b11 { 1 } else { 2 };
    let layer_name = match layer {
        0b11 => "Layer I",
        0b10 => "Layer II",
        0b01 => "Layer III",
        _ => "Layer ?",
    };
    let version_name = match version {
        0b11 => "MPEG-1",
        0b10 => "MPEG-2",
        0b00 => "MPEG-2.5",
        _ => "MPEG",
    };
    Some(MpegAudioInfo {
        sample_rate,
        channels,
        codec_name: format!("{} {}", version_name, layer_name),
    })
}

// ── AAC LOAS / LATM AudioSpecificConfig Parser ──────────────────────────

struct LatmInfo {
    sample_rate: u32,
    channels: u8,
    profile_name: String,
}

/// Parse a single LOAS frame and walk into the StreamMuxConfig to extract the
/// AudioSpecificConfig fields we surface in the UI. Only the shape commonly
/// seen on broadcast (audioMuxVersion=0, allStreamsSameTimeFraming=1,
/// numProgram=0, numLayer=0) is fully decoded; richer mux topologies bail
/// out and leave the stream marked undetected so we try again on the next
/// PES packet.
/// Result of parsing a LOAS-framed LATM frame.
enum LoasParseResult {
    /// Frame carries a full `StreamMuxConfig` — extract and cache.
    FullConfig(LatmInfo),
    /// Frame says "reuse the last `StreamMuxConfig`" — caller should
    /// look up its cached config for this PID.
    ReuseSameMux,
    /// Frame is well-formed LOAS but uses a feature we don't decode
    /// (multi-program / multi-layer / mux version > 0). Caller should
    /// fall back to whatever it had before.
    Unsupported,
}

fn parse_loas_frame(data: &[u8]) -> LoasParseResult {
    if data.len() < 3 || data[0] != 0x56 || (data[1] & 0xE0) != 0xE0 {
        return LoasParseResult::Unsupported;
    }
    // 13-bit audioMuxLengthBytes — we don't need its value, just to skip past it.
    let mut reader = BitReader::new(&data[2..]);
    if reader.read_bits(5).is_none() || reader.read_bits(8).is_none() {
        return LoasParseResult::Unsupported;
    }

    // audioMuxElement(muxConfigPresent=1) — useSameStreamMux flag.
    let Some(use_same_mux) = reader.read_bits(1) else {
        return LoasParseResult::Unsupported;
    };
    if use_same_mux == 1 {
        // Caller will look up the cached StreamMuxConfig for this PID.
        return LoasParseResult::ReuseSameMux;
    }
    // StreamMuxConfig
    let Some(audio_mux_version) = reader.read_bits(1) else {
        return LoasParseResult::Unsupported;
    };
    let _audio_mux_version_a = if audio_mux_version == 1 {
        match reader.read_bits(1) {
            Some(v) => v,
            None => return LoasParseResult::Unsupported,
        }
    } else {
        0
    };
    if audio_mux_version != 0 {
        return LoasParseResult::Unsupported;
    }
    let _all_streams_same_time_framing = match reader.read_bits(1) {
        Some(v) => v,
        None => return LoasParseResult::Unsupported,
    };
    let _num_sub_frames = match reader.read_bits(6) {
        Some(v) => v,
        None => return LoasParseResult::Unsupported,
    };
    let num_program = match reader.read_bits(4) {
        Some(v) => v,
        None => return LoasParseResult::Unsupported,
    };
    if num_program != 0 {
        return LoasParseResult::Unsupported;
    }
    let num_layer = match reader.read_bits(3) {
        Some(v) => v,
        None => return LoasParseResult::Unsupported,
    };
    if num_layer != 0 {
        return LoasParseResult::Unsupported;
    }

    // AudioSpecificConfig
    let mut aot = match reader.read_bits(5) {
        Some(v) => v as u8,
        None => return LoasParseResult::Unsupported,
    };
    if aot == 31 {
        let ext = match reader.read_bits(6) {
            Some(v) => v as u8,
            None => return LoasParseResult::Unsupported,
        };
        aot = 32 + ext;
    }
    let sf_idx = match reader.read_bits(4) {
        Some(v) => v as usize,
        None => return LoasParseResult::Unsupported,
    };
    let sample_rate = if sf_idx == 0xF {
        match reader.read_bits(24) {
            Some(v) => v,
            None => return LoasParseResult::Unsupported,
        }
    } else if sf_idx < AAC_SAMPLE_RATES.len() {
        AAC_SAMPLE_RATES[sf_idx]
    } else {
        return LoasParseResult::Unsupported;
    };
    let channel_config = match reader.read_bits(4) {
        Some(v) => v as u8,
        None => return LoasParseResult::Unsupported,
    };

    // Many broadcasts use HE-AAC v1/v2 signalled via SBR / PS extension —
    // the explicit signalling sits inside the rest of ASC. We don't need
    // to fully decode it; the audio object type tells us enough.
    let profile_name = match aot {
        1 => "AAC-Main",
        2 => "AAC-LC",
        3 => "AAC-SSR",
        4 => "AAC-LTP",
        5 => "HE-AAC",
        29 => "HE-AAC v2",
        _ => "AAC-LATM",
    }
    .to_string();

    let channels: u8 = match channel_config {
        0 => 2, // PCE — assume stereo for display
        1..=6 => channel_config,
        7 => 8,
        _ => 2,
    };

    LoasParseResult::FullConfig(LatmInfo {
        sample_rate,
        channels,
        profile_name,
    })
}

// ── AAC ADTS Parser ─────────────────────────────────────────────────────

struct AdtsInfo {
    sample_rate: u32,
    channels: u8,
    profile_name: String,
}

/// AAC sample rate lookup table indexed by sampling_frequency_index.
const AAC_SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// Parse an AAC ADTS header (7 or 9 bytes).
fn parse_adts_header(data: &[u8]) -> Option<AdtsInfo> {
    if data.len() < 7 {
        return None;
    }

    // Sync word check: 0xFFF
    if data[0] != 0xFF || (data[1] & 0xF0) != 0xF0 {
        return None;
    }

    let profile = ((data[2] >> 6) & 0x03) + 1; // object type = profile + 1
    let sampling_freq_index = ((data[2] >> 2) & 0x0F) as usize;
    let channel_config = ((data[2] & 0x01) << 2) | ((data[3] >> 6) & 0x03);

    if sampling_freq_index >= AAC_SAMPLE_RATES.len() {
        return None;
    }

    let profile_name = match profile {
        1 => "AAC-Main",
        2 => "AAC-LC",
        3 => "AAC-SSR",
        4 => "AAC-LTP",
        _ => "AAC",
    };

    Some(AdtsInfo {
        sample_rate: AAC_SAMPLE_RATES[sampling_freq_index],
        channels: channel_config,
        profile_name: profile_name.to_string(),
    })
}

// ── Bit Reader (Exp-Golomb) ──────────────────────────────────────────────

/// Simple bitstream reader for Exp-Golomb coded fields in NAL units.
struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bit_pos: u8, // 0-7, MSB first
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            bit_pos: 0,
        }
    }

    fn read_bit(&mut self) -> Option<u32> {
        if self.byte_pos >= self.data.len() {
            return None;
        }
        let bit = ((self.data[self.byte_pos] >> (7 - self.bit_pos)) & 1) as u32;
        self.bit_pos += 1;
        if self.bit_pos >= 8 {
            self.bit_pos = 0;
            self.byte_pos += 1;
        }
        Some(bit)
    }

    fn read_bits(&mut self, n: u8) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..n {
            value = (value << 1) | self.read_bit()?;
        }
        Some(value)
    }

    /// Read an unsigned Exp-Golomb coded value (ue(v)).
    fn read_exp_golomb(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u32;
        loop {
            let bit = self.read_bit()?;
            if bit == 1 {
                break;
            }
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None; // Prevent infinite loop on bad data
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros as u8)?;
        Some((1 << leading_zeros) - 1 + suffix)
    }

    /// Read a signed Exp-Golomb coded value (se(v)).
    fn read_signed_exp_golomb(&mut self) -> Option<i32> {
        let code = self.read_exp_golomb()?;
        let value = code.div_ceil(2) as i32;
        if code % 2 == 0 {
            Some(-value)
        } else {
            Some(value)
        }
    }
}

// ── NAL Unit Helpers ─────────────────────────────────────────────────────

/// Find the end of a NAL unit (next start code or end of data).
fn find_nal_end(data: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i + 2 < data.len() {
        if data[i] == 0x00 && data[i + 1] == 0x00 && (data[i + 2] == 0x01 || data[i + 2] == 0x00)
        {
            return i;
        }
        i += 1;
    }
    data.len()
}

/// Remove emulation prevention bytes (0x00 0x00 0x03 → 0x00 0x00).
fn remove_emulation_prevention(data: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if i + 2 < data.len() && data[i] == 0x00 && data[i + 1] == 0x00 && data[i + 2] == 0x03 {
            result.push(0x00);
            result.push(0x00);
            i += 3; // Skip the 0x03
        } else {
            result.push(data[i]);
            i += 1;
        }
    }
    result
}

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// The flow's keepalive, raw TS whatever the input's framing, does not
    /// settle the payload format: the RTP datagram after it does.
    #[test]
    fn a_keepalive_first_leaves_the_payload_format_to_the_media() {
        let acc =
            MediaAnalysisAccumulator::new("srt".into(), "unknown".into(), false, None, false, None);
        let mut detected = false;
        process_packet(&crate::engine::flow::null_ts_packet(), &acc, &mut detected);
        assert!(!detected);
        assert_eq!(acc.state.lock().unwrap().payload_format, "unknown");

        let mut rtp = vec![0x80, 33, 0, 1, 0, 0, 0, 90, 0, 0, 0, 1];
        rtp.extend_from_slice(&[0x47, 0x01, 0x00, 0x10]);
        rtp.extend_from_slice(&[0xFF; 184]);
        let media = RtpPacket {
            data: bytes::Bytes::from(rtp),
            sequence_number: 1,
            rtp_timestamp: 90,
            recv_time_us: 0,
            is_raw_ts: false,
            upstream_seq: None,
            upstream_leg_id: None,
            sender_timestamp_us: None,
        };
        process_packet(&media, &acc, &mut detected);
        assert!(detected);
        assert_eq!(acc.state.lock().unwrap().payload_format, "rtp_ts");
    }

    /// VH1.ts: every PMT-PID packet carries a 0xC0 section ahead of the
    /// PMT. The analyzer used to list program 2010 with no streams.
    #[test]
    fn pmt_behind_a_private_section_is_analysed() {
        use crate::engine::ts_test_fixtures::{vh1_pat_packet, vh1_pmt_packet};
        let acc = MediaAnalysisAccumulator::new(
            "udp".into(),
            "raw_ts".into(),
            false,
            None,
            false,
            None,
        );
        let mut state = acc.state.lock().unwrap();
        process_ts_packet(&vh1_pat_packet(), &mut state);
        process_ts_packet(&vh1_pmt_packet(), &mut state);
        assert_eq!(state.programs.len(), 1);
        let p = &state.programs[0];
        assert_eq!(p.program_number, 2010);
        assert_eq!(p.video_streams.iter().map(|v| v.pid).collect::<Vec<_>>(), vec![0x0E0F]);
        assert_eq!(p.audio_streams.iter().map(|a| a.pid).collect::<Vec<_>>(), vec![0x0E10]);
    }

    /// A PAT leaving a program out and a PMT naming other streams for it,
    /// each announcing the next table (`current_next_indicator` 0), change
    /// nothing the analyser reports. Read as the PAT, it dropped the
    /// program and what was learned of its streams at every repetition; as
    /// the PMT, it replaced the program's streams.
    #[test]
    fn announced_tables_change_nothing_reported() {
        use crate::engine::ts_test_fixtures::{
            announced, announced_section, packetize_sections, pat_packet, pmt_section,
        };
        let acc = MediaAnalysisAccumulator::new("udp".into(), "raw_ts".into(), false, None, false, None);
        let mut state = acc.state.lock().unwrap();
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[]), (0x0F, 0x101, &[])]);
        let next_pmt = announced_section(pmt_section(1, 1, 0x200, &[], &[(0x24, 0x200, &[])]));
        for pkt in [
            pat_packet(&[(1, 0x1000), (2, 0x1100)], 0, 0),
            packetize_sections(0x1000, &[&pmt], 0)[0],
            announced(pat_packet(&[(2, 0x1100)], 1, 1)),
            packetize_sections(0x1000, &[&next_pmt], 1)[0],
        ] {
            process_ts_packet(&pkt, &mut state);
        }
        let programs: Vec<u16> = state.programs.iter().map(|p| p.program_number).collect();
        assert_eq!(programs, [1, 2]);
        let p = &state.programs[0];
        assert_eq!(p.video_streams.iter().map(|v| v.pid).collect::<Vec<_>>(), [0x100]);
        assert_eq!(p.audio_streams.iter().map(|a| a.pid).collect::<Vec<_>>(), [0x101]);
    }

    /// A PAT in force behind the next one that runs past the packet leaves
    /// the programs the analyser holds as they are. Read clipped to the
    /// packet it dropped 9 of 24 programs and what was learned of their
    /// streams, and with its header cut (41 programs) every program, at
    /// every repetition (edge#212).
    #[test]
    fn a_pat_in_force_running_past_the_packet_drops_no_program() {
        use crate::engine::ts_test_fixtures::{
            next_pat_then_pat_in_force_unit, packetize_sections, pat_section, pmt_section,
        };
        for n in [24u16, 41] {
            let now: Vec<(u16, u16)> = (1..=n).map(|p| (p, 0x1000 + p)).collect();
            let next: Vec<(u16, u16)> = (1..=n).map(|p| (p, 0x1100 + p)).collect();
            let acc =
                MediaAnalysisAccumulator::new("udp".into(), "raw_ts".into(), false, None, false, None);
            let mut state = acc.state.lock().unwrap();
            let pmt = pmt_section(n, 0, 0x200, &[], &[(0x1B, 0x200, &[])]);
            let mut packets = packetize_sections(PAT_PID, &[&pat_section(&now, 0)], 0);
            packets.extend(packetize_sections(0x1000 + n, &[&pmt], 0));
            packets.extend(next_pat_then_pat_in_force_unit(&next, &now, 0, 2));
            for pkt in &packets {
                process_ts_packet(pkt, &mut state);
            }
            assert_eq!(state.programs.len(), n as usize, "{n} programs");
            let last = state.programs.last().unwrap();
            assert_eq!(last.program_number, n);
            let video: Vec<u16> = last.video_streams.iter().map(|v| v.pid).collect();
            assert_eq!(video, [0x200], "{n} programs: the last program's streams kept");
        }
    }

    /// The frame rate an analyser reports, frame by frame, for an H.264
    /// stream whose bitstream states none (no SPS at all) stamped `steps`
    /// ticks apart.
    fn reported_rates(steps: impl IntoIterator<Item = u64>) -> Vec<Option<f64>> {
        reported_rates_of(false, &AVC_SLICE, steps)
    }

    const AVC_SLICE: [u8; 8] = [0, 0, 0, 1, 0x41, 0x9A, 0x00, 0x10];
    const HEVC_SLICE: [u8; 8] = [0, 0, 0, 1, 0x02, 0x01, 0xD0, 0x21];

    /// The same of a stream, H.264 or H.265, every frame of which is `es`.
    fn reported_rates_of(h265: bool, es: &[u8], steps: impl IntoIterator<Item = u64>) -> Vec<Option<f64>> {
        let frames = std::iter::once(0).chain(steps).map(|step| (es, step));
        reported_video(h265, frames).into_iter().map(|(_, rate)| rate).collect()
    }

    /// The width and frame rate an analyser reports, frame by frame, for a
    /// stream of `(access unit, ticks since the one before it)`.
    fn reported_video<'a>(
        h265: bool,
        frames: impl IntoIterator<Item = (&'a [u8], u64)>,
    ) -> Vec<(Option<u16>, Option<f64>)> {
        use crate::engine::rtmp::ts_mux::{PCR_LEAD_90K, STREAM_TYPE_H265, TsMuxer};
        let acc =
            MediaAnalysisAccumulator::new("webrtc".into(), "raw_ts".into(), false, None, false, None);
        let mut state = acc.state.lock().unwrap();
        let mut muxer = TsMuxer::new();
        if h265 {
            muxer.set_video_stream_type(STREAM_TYPE_H265);
        }
        let mut pts = PCR_LEAD_90K;
        let mut reported = Vec::new();
        for (i, (es, step)) in frames.into_iter().enumerate() {
            pts += step;
            for chunk in muxer.mux_video(es, pts, pts, i == 0) {
                for pkt in chunk.chunks(188) {
                    process_ts_packet(pkt, &mut state);
                }
            }
            let v = &state.programs[0].video_streams[0];
            reported.push((v.width, v.frame_rate));
        }
        reported
    }

    /// Chromium's 30 fps WHIP publish: nine frames at 15 fps, then 30 fps
    /// on capture-clock stamps that jitter by up to half a frame. Measured
    /// once from the first 30 steps it read 23.08 fps for good; it reads
    /// 30, and stays there without flapping with the jitter.
    #[test]
    fn a_ramping_jittered_source_reads_its_settled_rate() {
        let jitter = [3_060, 2_970, 2_970, 3_150, 2_880, 1_440, 4_560, 2_970];
        assert_eq!(jitter.iter().sum::<u64>(), 8 * 3_000);
        let steps = std::iter::repeat_n(6_030, 9).chain(jitter.into_iter().cycle().take(30 * 60));
        let reported = reported_rates(steps);
        let last = reported.last().unwrap().expect("a rate");
        assert!((last - 30.0).abs() < 0.02, "read {last:.3} fps for 30");
        // From 6 s on, never further than 0.5 % from 30 — where single
        // windows of these stamps read 29.74 to 30.26.
        for (i, fps) in reported.iter().enumerate().skip(9 + 30 * 6) {
            let fps = fps.expect("a rate");
            assert!((fps / 30.0 - 1.0).abs() < 0.005, "frame {i}: {fps:.3} fps");
        }
    }

    /// A real change of rate is followed: 25 fps for 10 s, then 50.
    #[test]
    fn a_rate_change_is_followed() {
        let steps = std::iter::repeat_n(3_600, 250).chain(std::iter::repeat_n(1_800, 300));
        let reported = reported_rates(steps);
        assert_eq!(reported[250], Some(25.0), "25 fps before the change");
        let last = reported.last().unwrap().expect("a rate");
        assert!((last - 50.0).abs() < 1e-9, "read {last} fps for 50");
    }

    /// Every reading a [`TimestampFrameRate`] gives for a stream stamped
    /// `steps` ticks apart: `(stream seconds, rate, note)`.
    fn meter_readings(steps: impl IntoIterator<Item = u64>) -> Vec<(f64, f64, Option<RateNote>)> {
        let mut meter = TimestampFrameRate::default();
        let mut ts = 1_000_000u64;
        meter.observe(ts);
        let mut at = 0u64;
        let mut readings = Vec::new();
        for step in steps {
            ts += step;
            at += step;
            if let Some((fps, note)) = meter.observe(ts) {
                readings.push((at as f64 / 90_000.0, fps, note));
            }
        }
        readings
    }

    fn settled(readings: &[(f64, f64, Option<RateNote>)]) -> Vec<(f64, f64)> {
        readings.iter().filter(|r| r.2 == Some(RateNote::Settled)).map(|r| (r.0, r.1)).collect()
    }

    /// A 1000/1001 change — 30 to 29.97, under the 3 % that restarts the
    /// measurement — is followed in full within ~12 s (the window it falls
    /// in, then ten seconds of windows) and noted once. Measured since the
    /// last restart, the rate crept towards the new one by dilution: 29.995
    /// twelve seconds on after a minute at 30, never 29.97.
    #[test]
    fn a_1000_1001_rate_change_is_followed_within_a_bounded_time() {
        let readings = meter_readings(std::iter::repeat_n(3_000, 30 * 90).chain(std::iter::repeat_n(3_003, 30 * 60)));
        let ntsc = 30_000.0 / 1_001.0;
        for &(at, fps, _) in &readings {
            if at <= 90.0 {
                assert!((fps - 30.0).abs() < 1e-9, "{at:.1} s: {fps}");
            } else if at >= 90.0 + 12.0 {
                assert!((fps - ntsc).abs() < 1e-9, "{at:.1} s: {fps} for {ntsc}");
            }
        }
        let noted = settled(&readings);
        assert_eq!(noted.len(), 2, "30, then 29.97, each once: {noted:?}");
        assert!((noted[0].1 - 30.0).abs() < 1e-9 && noted[0].0 <= 12.0, "{noted:?}");
        assert!((noted[1].1 - ntsc).abs() < 1e-4 && noted[1].0 <= 90.0 + 12.0, "{noted:?}");
        assert!(readings.iter().all(|r| r.2 != Some(RateNote::Changing)), "never restarted");
    }

    /// Capture-clock jitter — Chromium's stamps, steps of 1 440 to 4 560
    /// ticks, and stamps ±10 ms off a 30 fps grid at random — neither moves
    /// the rate more than 0.5 % once the windows are full nor notes a
    /// change: one INFO line in ten minutes. The ±10 ms stamps move the
    /// 10 s rate by up to 0.2 %, past the 0.05 % a steady source's change is
    /// noted at, so only the windows' own spread (up to 1 %) keeps it from
    /// noting one every minute.
    #[test]
    fn jitter_does_not_flap_the_rate() {
        let chromium = [3_060, 2_970, 2_970, 3_150, 2_880, 1_440, 4_560, 2_970];
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut jitter = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % 1_801) as i64 - 900
        };
        let mut previous = jitter();
        let grid: Vec<u64> = (0..30 * 600)
            .map(|_| {
                let next = jitter();
                let step = 3_000 + next - previous;
                previous = next;
                step as u64
            })
            .collect();
        for steps in [chromium.into_iter().cycle().take(30 * 600).collect(), grid] {
            let readings = meter_readings(steps);
            for &(at, fps, _) in readings.iter().filter(|r| r.0 >= 10.0) {
                assert!((fps / 30.0 - 1.0).abs() < 0.005, "{at:.1} s: {fps}");
            }
            assert_eq!(settled(&readings).len(), 1, "{:?}", settled(&readings));
            assert!(readings.iter().all(|r| r.2 != Some(RateNote::Changing)));
        }
    }

    /// A variable-rate source flipping between 30 and 24 fps every 4 s
    /// never holds a rate for the whole span: each flip is noted at debug
    /// (`Changing`), none at INFO. One flipping every 20 s is noted at INFO
    /// at most once a minute.
    #[test]
    fn a_variable_rate_source_is_noted_at_debug() {
        let flips = |secs: usize| {
            (0..).flat_map(move |i| {
                let step = if i % 2 == 0 { 3_000 } else { 3_750 };
                std::iter::repeat_n(step, secs * 90_000 / step as usize)
            })
        };
        let fast = meter_readings(flips(4).take(30 * 120));
        assert!(settled(&fast).is_empty(), "{:?}", settled(&fast));
        assert!(fast.iter().filter(|r| r.2 == Some(RateNote::Changing)).count() >= 20);

        let slow = meter_readings(flips(20).take(30 * 300));
        let noted = settled(&slow);
        assert!(!noted.is_empty() && noted.windows(2).all(|w| w[1].0 - w[0].0 >= 60.0), "{noted:?}");
    }

    #[test]
    fn test_adts_header_44100_stereo() {
        // ADTS header: AAC-LC, 44100 Hz, 2 channels
        // Sync: 0xFFF, ID=0 (MPEG-4), Layer=0, Protection=1 (no CRC)
        // Profile: 01 (AAC-LC), SFI: 0100 (44100), Private: 0, Channel: 010
        let header: [u8; 7] = [0xFF, 0xF1, 0x50, 0x80, 0x00, 0x1F, 0xFC];
        let result = parse_adts_header(&header).unwrap();
        assert_eq!(result.sample_rate, 44100);
        assert_eq!(result.channels, 2);
        assert_eq!(result.profile_name, "AAC-LC");
    }

    #[test]
    fn test_adts_header_48000_stereo() {
        // AAC-LC, 48000 Hz, 2 channels
        // Profile: 01, SFI: 0011 (48000), Channel: 010
        let header: [u8; 7] = [0xFF, 0xF1, 0x4C, 0x80, 0x00, 0x1F, 0xFC];
        let result = parse_adts_header(&header).unwrap();
        assert_eq!(result.sample_rate, 48000);
        assert_eq!(result.channels, 2);
        assert_eq!(result.profile_name, "AAC-LC");
    }

    #[test]
    fn test_adts_invalid_sync() {
        let header: [u8; 7] = [0xFF, 0x00, 0x50, 0x80, 0x00, 0x1F, 0xFC];
        assert!(parse_adts_header(&header).is_none());
    }

    #[test]
    fn test_exp_golomb_reader() {
        // ue(0) = 1 (binary: 1)
        // ue(1) = 010 (binary: 010)
        // ue(2) = 011
        // ue(3) = 00100
        let data = [0b10100110, 0b01000000];
        let mut reader = BitReader::new(&data);
        assert_eq!(reader.read_exp_golomb(), Some(0)); // 1 → 0
        assert_eq!(reader.read_exp_golomb(), Some(1)); // 010 → 1
        assert_eq!(reader.read_exp_golomb(), Some(2)); // 011 → 2
        assert_eq!(reader.read_exp_golomb(), Some(3)); // 00100 → 3
    }

    #[test]
    fn test_emulation_prevention_removal() {
        let data = [0x00, 0x00, 0x03, 0x01, 0x00, 0x00, 0x03, 0x00];
        let result = remove_emulation_prevention(&data);
        assert_eq!(result, vec![0x00, 0x00, 0x01, 0x00, 0x00, 0x00]);
    }

    /// Build a synthetic LOAS frame with a full StreamMuxConfig + AAC-LC
    /// AudioSpecificConfig signalling (sf_idx, channel_config). Returns
    /// the framed bytes ready to feed `parse_loas_frame`.
    ///
    /// Bit layout (after the 24-bit syncword + length prefix):
    ///   useSameStreamMux : 1
    ///   audioMuxVersion  : 1
    ///   allStreamsSameTimeFraming : 1
    ///   numSubFrames     : 6
    ///   numProgram       : 4
    ///   numLayer         : 3
    ///   AOT              : 5
    ///   sf_idx           : 4
    ///   channel_config   : 4
    fn make_loas_full_config(use_same_mux: u8, sf_idx: u8, channel_config: u8) -> Vec<u8> {
        // Pack the bitstream after the syncword.
        let mut bits: Vec<u8> = Vec::new();
        let mut bitpos = 0u8;
        let mut cur: u8 = 0;
        let push = |bits_out: &mut Vec<u8>, value: u32, n: u8, bitpos: &mut u8, cur: &mut u8| {
            for i in (0..n).rev() {
                let bit = ((value >> i) & 1) as u8;
                *cur |= bit << (7 - *bitpos);
                *bitpos += 1;
                if *bitpos == 8 {
                    bits_out.push(*cur);
                    *cur = 0;
                    *bitpos = 0;
                }
            }
        };
        // 13-bit audioMuxLengthBytes (skip past)
        push(&mut bits, 0, 13, &mut bitpos, &mut cur);
        push(&mut bits, use_same_mux as u32, 1, &mut bitpos, &mut cur);
        if use_same_mux == 0 {
            push(&mut bits, 0, 1, &mut bitpos, &mut cur); // audioMuxVersion=0
            push(&mut bits, 1, 1, &mut bitpos, &mut cur); // allStreamsSameTimeFraming
            push(&mut bits, 0, 6, &mut bitpos, &mut cur); // numSubFrames
            push(&mut bits, 0, 4, &mut bitpos, &mut cur); // numProgram
            push(&mut bits, 0, 3, &mut bitpos, &mut cur); // numLayer
            push(&mut bits, 2, 5, &mut bitpos, &mut cur); // AOT=2 (AAC-LC)
            push(&mut bits, sf_idx as u32, 4, &mut bitpos, &mut cur);
            push(&mut bits, channel_config as u32, 4, &mut bitpos, &mut cur);
        }
        if bitpos > 0 {
            bits.push(cur);
        }
        // Prepend the 24-bit syncword (top 11 bits = 0x2B7).
        // 0x2B7 = 0b101 0110 0111 → 0x56, 0xE0 in the leading byte pair.
        let mut framed = vec![0x56u8, 0xE0u8];
        // Merge the next 5 bits from `bits` into byte[1] low bits.
        // Our `push` started writing from bitpos=0 of a fresh byte stream,
        // so `bits[0]` already has bit 0 of audioMuxLengthBytes at MSB.
        // Easier: just append everything after the 11 sync bits — the
        // parser reads after `data[2..]` so bits[0..] are read directly.
        framed.extend_from_slice(&bits);
        framed
    }

    /// First frame carries a full StreamMuxConfig — must populate sample
    /// rate / channels / profile correctly.
    #[test]
    fn loas_full_config_frame_parses() {
        // sf_idx=3 → 48000 Hz, channel_config=2 → stereo.
        let frame = make_loas_full_config(0, 3, 2);
        match parse_loas_frame(&frame) {
            LoasParseResult::FullConfig(info) => {
                assert_eq!(info.sample_rate, 48000);
                assert_eq!(info.channels, 2);
                assert_eq!(info.profile_name, "AAC-LC");
            }
            _ => panic!("expected FullConfig for synthetic ASC frame"),
        }
    }

    /// `useSameStreamMux=1` frames must return `ReuseSameMux` (NOT None
    /// or Unsupported) so the caller can pull from its per-PID cache.
    /// This is the fix for the "audio sample rate stuck on detecting"
    /// bug on Brazilian ISDB-Tb captures.
    #[test]
    fn loas_reuse_same_mux_returns_reuse_marker() {
        let frame = make_loas_full_config(1, 0, 0);
        assert!(matches!(
            parse_loas_frame(&frame),
            LoasParseResult::ReuseSameMux
        ));
    }

    #[test]
    fn test_h264_sps_1080p() {
        // Minimal H.264 SPS for 1920x1080 High profile, level 4.0
        // NAL header (0x67 = SPS)
        // Profile: High (100), Level: 40
        // This is a real-world SPS from a 1080p H.264 stream (simplified)
        let sps_data: Vec<u8> = vec![
            0x67, // NAL header: forbidden(0) + nal_ref_idc(3) + nal_type(7=SPS)
            0x64, // profile_idc = 100 (High)
            0x00, // constraint_set flags
            0x28, // level_idc = 40 (Level 4.0)
            0xAD, // seq_parameter_set_id=0 (ue=0→1), chroma_format_idc=1(ue=0→1)
            // This is a simplification; real SPS has more Exp-Golomb fields
        ];
        // A proper test would need a fully valid SPS bitstream. The parser
        // should gracefully handle truncated data by returning None.
        let result = parse_h264_sps(&sps_data);
        // With this truncated data, we may not get a result, and that's OK
        // The parser should not panic on truncated input
        let _ = result;
    }

    #[test]
    fn test_language_descriptor() {
        // ISO 639 descriptor: tag=0x0A, length=4, "eng" + audio_type
        let desc = [0x0A, 0x04, b'e', b'n', b'g', 0x00];
        let lang = parse_language_descriptor(&desc);
        assert_eq!(lang, Some("eng".to_string()));
    }

    #[test]
    fn test_language_descriptor_none() {
        // Non-language descriptor
        let desc = [0x05, 0x04, 0x48, 0x44, 0x4D, 0x56];
        let lang = parse_language_descriptor(&desc);
        assert!(lang.is_none());
    }

    #[test]
    fn test_private_stream_ac3_descriptor() {
        // AC-3 descriptor tag 0x6A
        let desc = [0x6A, 0x01, 0x00];
        let codec = detect_private_stream_codec(&desc);
        assert_eq!(codec, Some("AC-3".to_string()));
    }

    #[test]
    fn test_private_stream_eac3_descriptor() {
        // E-AC-3 descriptor tag 0x7A
        let desc = [0x7A, 0x01, 0x00];
        let codec = detect_private_stream_codec(&desc);
        assert_eq!(codec, Some("E-AC-3".to_string()));
    }

    #[test]
    fn test_bit_reader_basic() {
        let data = [0b10110100];
        let mut reader = BitReader::new(&data);
        assert_eq!(reader.read_bits(3), Some(0b101));
        assert_eq!(reader.read_bits(5), Some(0b10100));
    }

    #[test]
    fn test_signed_exp_golomb() {
        // se(v): code_num → value mapping:
        // 0 → 0, 1 → 1, 2 → -1, 3 → 2, 4 → -2
        let data = [0b10100110, 0b01000000];
        let mut reader = BitReader::new(&data);
        assert_eq!(reader.read_signed_exp_golomb(), Some(0)); // ue=0 → se=0
        assert_eq!(reader.read_signed_exp_golomb(), Some(1)); // ue=1 → se=1
        assert_eq!(reader.read_signed_exp_golomb(), Some(-1)); // ue=2 → se=-1
        assert_eq!(reader.read_signed_exp_golomb(), Some(2)); // ue=3 → se=2
    }

    /// edge#213: an SPS whose size, crop or scaling list is out of range is
    /// not read.
    #[test]
    fn an_h264_sps_out_of_range_is_not_read() {
        use super::super::h264_sps::tests::{Sps, crops, edge_213, sizes};
        let size_of = |sps: &Sps| {
            find_and_parse_h264_sps(&sps.annex_b()).map(|i| (u32::from(i.width), u32::from(i.height)))
        };
        for (i, sps) in edge_213().iter().enumerate() {
            assert_eq!(size_of(sps), None, "{i}");
        }
        for (sps, size) in sizes().into_iter().chain(crops()) {
            assert_eq!(size_of(&sps), size);
        }
        let high = |deltas| Sps { profile: 100, scaling_list: Some(deltas), ..Sps::default() };
        assert_eq!(size_of(&high(&[-128, -128, -8])), Some((1920, 1088)));
        assert_eq!(size_of(&high(&[-129, 121])), None);
        assert_eq!(size_of(&high(&[-129, -128, -8])), None);
    }

    #[test]
    fn a_real_h264_sps_has_the_size_ffprobe_reads() {
        use super::super::h264_sps::tests::{high_sps, real_sps};
        let size_of =
            |sps: &[u8]| find_and_parse_h264_sps(sps).map(|i| (u32::from(i.width), u32::from(i.height)));
        for (what, sps, size) in real_sps() {
            assert_eq!(size_of(&sps), Some(size), "{what}");
        }
        for (i, (sps, size)) in high_sps().iter().enumerate() {
            assert_eq!(size_of(&sps.annex_b()), Some(*size), "{i}");
        }
    }

    #[test]
    fn a_random_h264_sps_never_panics() {
        use super::super::h264_sps::tests::{RANDOM, random_sps};
        for sps in random_sps(RANDOM) {
            let _ = parse_h264_sps(&sps);
        }
    }

    fn h265_info(data: &[u8]) -> Option<SpsInfo> {
        find_and_parse_h265_sps(data).map(|(info, _whole)| info)
    }

    /// edge#213: an HEVC SPS whose size or crop is out of range is not read.
    #[test]
    fn an_h265_sps_out_of_range_is_not_read() {
        use super::super::hevc_sps::tests::{crops, sizes};
        for (sps, size) in sizes().into_iter().chain(crops()) {
            let info = h265_info(&sps.annex_b());
            assert_eq!(info.as_ref().map(|i| (u32::from(i.width), u32::from(i.height))), size);
            assert_eq!(info.and_then(|i| i.frame_rate), size.map(|_| 25.0));
        }
    }

    /// edge#213: what an SPS says between its size and its VUI is bounded
    /// before anything is held, read or looped by it. Past a bound the size
    /// is read and the frame rate is not.
    #[test]
    fn an_h265_sps_out_of_range_past_its_size_has_no_frame_rate() {
        use super::super::hevc_sps::tests::{Sps, edge_213};
        let rate = |sps: Sps| {
            let info = h265_info(&sps.annex_b()).unwrap();
            assert_eq!((info.width, info.height), (1920, 1080));
            info.frame_rate
        };
        assert_eq!(rate(edge_213()), None);
        let sets = |ref_pic_sets| Sps { ref_pic_sets, ..Sps::default() };
        let negative = |pics| Sps { ref_pic_sets: 2, pics: (pics, 0), ..Sps::default() };
        let positive = |pics| Sps { ref_pic_sets: 2, pics: (0, pics), ..Sps::default() };
        let long_term = |pics| Sps { long_term_pics: Some(pics), ..Sps::default() };
        let lsb = |minus4| Sps { log2_max_poc_lsb_minus4: minus4, ..long_term(2) };
        let lsb_unused = |minus4| Sps { log2_max_poc_lsb_minus4: minus4, ..Sps::default() };
        let fields: [(&dyn Fn(u32) -> Sps, u32); 6] =
            [(&sets, 64), (&negative, 16), (&positive, 16), (&long_term, 32), (&lsb, 12), (&lsb_unused, 12)];
        for (i, (sps, max)) in fields.into_iter().enumerate() {
            for at in [0, 1, max] {
                assert_eq!(rate(sps(at)), Some(25.0), "{i}: {at}");
            }
            // 252 and 4 cut to a byte are 0.
            for past in [max + 1, 252, 256 + max, u32::MAX - 4, u32::MAX - 1] {
                assert_eq!(rate(sps(past)), None, "{i}: {past}");
            }
        }
        // Both at their bound.
        assert_eq!(rate(Sps { ref_pic_sets: 64, pics: (16, 16), ..Sps::default() }), Some(25.0));
    }

    #[test]
    fn a_real_h265_sps_has_the_size_and_rate_ffprobe_reads() {
        for (what, sps, size, rate) in super::super::hevc_sps::tests::real_sps() {
            let info = h265_info(&[&[0, 0, 1], &sps[..]].concat()).unwrap();
            assert_eq!((u32::from(info.width), u32::from(info.height)), size, "{what}");
            assert_eq!(info.frame_rate, rate, "{what}");
        }
    }

    #[test]
    fn an_h265_sps_is_read_past_its_sub_layers() {
        for sps in super::super::hevc_sps::tests::sub_layered() {
            let info = h265_info(&sps.annex_b()).unwrap();
            assert_eq!((info.width, info.height), (720, 576), "{:?}", sps.sub_layers);
            assert_eq!(info.frame_rate, Some(25.0), "{:?}", sps.sub_layers);
        }
    }

    #[test]
    fn a_random_h265_sps_in_range_is_read_as_it_was_written() {
        use super::super::hevc_sps::tests::{VALID, valid_sps};
        for (i, (sps, says)) in valid_sps(VALID).enumerate() {
            let info = h265_info(&[&[0, 0, 1], &sps[..]].concat()).unwrap();
            let unit = [(1, 1), (2, 2), (2, 1), (1, 1)][says.chroma as usize];
            let size = hevc_sps::picture_size(says.coded.0, says.coded.1, says.conf_win, unit).unwrap();
            assert_eq!((u32::from(info.width), u32::from(info.height)), size, "{i}");
            let rate = says.timing.map(|(units, scale)| f64::from(scale) / f64::from(units));
            assert_eq!(info.frame_rate, rate.filter(|rate| (f64::MIN_POSITIVE..1000.0).contains(rate)), "{i}");
            let level = u32::from(says.level);
            assert_eq!(info.level, format!("{}.{}", level / 30, level % 30 / 3), "{i}");
        }
    }

    /// A VUI whose timing gives no rate, or a clock's, states none.
    #[test]
    fn a_vui_rate_is_above_0_and_under_a_clocks() {
        use super::super::h264_sps::tests::Sps as Avc;
        use super::super::hevc_sps::tests::Sps as Hevc;
        for (timing, rate) in [
            ((1, 25), Some(25.0)),
            ((1001, 60_000), Some(60_000.0 / 1001.0)),
            ((1, 300), Some(300.0)),
            ((1, 999), Some(999.0)),
            ((4_294_968, u32::MAX), Some(f64::from(u32::MAX) / 4_294_968.0)),
            ((4_294_967, u32::MAX), None),
            ((1, 1000), None),
            ((1001, 1_001_000), None),
            ((1, 1001), None),
            ((1, 90_000), None),
            ((1, u32::MAX), None),
            ((u32::MAX, 1), Some(1.0 / f64::from(u32::MAX))),
            ((1, 0), None),
            ((u32::MAX, 0), None),
            ((0, 25), None),
            ((0, 0), None),
        ] {
            let info = h265_info(&Hevc { timing, ..Hevc::default() }.annex_b()).unwrap();
            assert_eq!((info.width, info.frame_rate), (1920, rate), "H.265 {timing:?}");
            // H.264's tick is a field's.
            let info = find_and_parse_h264_sps(&Avc { timing: Some(timing), ..Avc::default() }.annex_b());
            let info = info.unwrap();
            let rate = (timing.0 > 0 && timing.1 > 0)
                .then(|| f64::from(timing.1) / (2.0 * f64::from(timing.0)))
                .filter(|rate| *rate < 1000.0);
            assert_eq!((info.width, info.frame_rate), (1920, rate), "H.264 {timing:?}");
        }
        let avc = |timing| {
            find_and_parse_h264_sps(&Avc { timing: Some(timing), ..Avc::default() }.annex_b()).unwrap().frame_rate
        };
        assert_eq!(avc((1, 50)), Some(25.0));
        assert_eq!(avc((1, 1999)), Some(999.5));
        assert_eq!(avc((1, 2000)), None);
        assert_eq!(avc((1001, 60_000)), Some(30_000.0 / 1001.0));
    }

    /// A stream whose VUI states no rate is measured from its timestamps; one
    /// whose VUI does is not.
    #[test]
    fn a_stream_whose_vui_gives_no_rate_is_measured() {
        use super::super::h264_sps::tests::Sps as Avc;
        use super::super::hevc_sps::tests::Sps as Hevc;
        let steps = || std::iter::repeat_n(1_800, 200);
        let avc = |timing| [&Avc { timing: Some(timing), ..Avc::default() }.annex_b()[..], &AVC_SLICE].concat();
        let hevc = |timing| [&Hevc { timing, ..Hevc::default() }.annex_b()[..], &HEVC_SLICE].concat();
        let last = |h265, es: &[u8]| *reported_rates_of(h265, es, steps()).last().unwrap();
        assert_eq!(last(false, &avc((1, 60))), Some(30.0));
        assert_eq!(last(true, &hevc((1, 30))), Some(30.0));
        for timing in [(1, 0), (0, 0), (1, 90_000), (1, 180_000)] {
            assert_eq!(last(false, &avc(timing)), Some(50.0), "H.264 {timing:?}");
            assert_eq!(last(true, &hevc(timing)), Some(50.0), "H.265 {timing:?}");
        }
    }

    /// A source that starts again, its PMT the same, is shown by its new SPS:
    /// Quick Sync 720p50, then 1080p59.94, then back.
    #[test]
    fn an_h265_sps_that_changes_is_followed() {
        let real = super::super::hevc_sps::tests::real_sps();
        let frames = |what: &str, frames, step| {
            let (_, sps, ..) = real.iter().find(|(name, ..)| name.starts_with(what)).unwrap();
            let pps = [0, 0, 0, 1, 0x44, 0x01, 0xC0, 0x73];
            let idr = [&[0, 0, 0, 1], &sps[..], &pps, &HEVC_SLICE].concat();
            std::iter::once((idr, step))
                .chain(std::iter::repeat_n((HEVC_SLICE.to_vec(), step), 49))
                .cycle()
                .take(frames)
        };
        let stream: Vec<_> = frames("Quick Sync 720p50", 200, 1_800)
            .chain(frames("Quick Sync 1080p59.94", 250, 1_501))
            .chain(frames("Quick Sync 720p50", 200, 1_800))
            .collect();
        let reported = reported_video(true, stream.iter().map(|(es, step)| (&es[..], *step)));
        for (i, shown) in reported.into_iter().enumerate() {
            let ntsc = (200..450).contains(&i);
            let sps = if ntsc { (Some(1920), Some(60_000.0 / 1001.0)) } else { (Some(1280), Some(50.0)) };
            assert_eq!(shown, sps, "frame {i}");
        }
    }

    /// One that states no rate behind one that does is measured, and afresh:
    /// not with what was measured before that one. One that states a rate
    /// again is taken at once.
    #[test]
    fn an_h265_sps_that_states_no_rate_any_more_is_measured() {
        use super::super::hevc_sps::tests::Sps;
        let stating = |timing| [&Sps { timing, ..Sps::default() }.annex_b()[..], &HEVC_SLICE].concat();
        let (none, stated) = (stating((1, 0)), stating((1, 25)));
        let no_vui = [&Sps { vui: false, ..Sps::default() }.annex_b()[..], &HEVC_SLICE].concat();
        for silent in [&none, &no_vui] {
            let stream = std::iter::repeat_n((&silent[..], 3_000), 400)
                .chain(std::iter::repeat_n((&stated[..], 3_000), 5))
                .chain(std::iter::repeat_n((&silent[..], 3_003), 100))
                .chain(std::iter::repeat_n((&stated[..], 3_003), 5));
            let rates: Vec<_> = reported_video(true, stream).into_iter().map(|(_, rate)| rate).collect();
            assert_eq!(rates[399], Some(30.0));
            assert_eq!(rates[400..405], [Some(25.0); 5]);
            // 2 s of it are 60 steps of 3003 ticks.
            assert_eq!(rates[405..465], [None; 60]);
            assert_eq!(rates[465..505], [Some(30_000.0 / 1001.0); 40]);
            assert_eq!(rates[505..], [Some(25.0); 5]);
        }
        // Measured on where neither states one.
        let smaller = [&Sps { width: 1280, vui: false, ..Sps::default() }.annex_b()[..], &HEVC_SLICE].concat();
        let stream = std::iter::repeat_n((&no_vui[..], 3_000), 100).chain(std::iter::repeat_n((&smaller[..], 3_000), 5));
        let shown = reported_video(true, stream);
        assert_eq!(shown[99], (Some(1920), Some(30.0)));
        assert_eq!(shown[100..], [(Some(1280), Some(30.0)); 5]);
    }

    /// An SPS that its packet cuts before its timing leaves the rate as it
    /// was, if it is the one the rate is from as far as it goes.
    #[test]
    fn an_h265_sps_cut_before_its_timing_says_nothing_of_the_rate() {
        use super::super::hevc_sps::tests::Sps;
        // What of an access unit its first packet has room for, behind a PCR
        // and a PTS.
        const ROOM: usize = 162;
        let whole = [&Sps::default().annex_b()[..], &HEVC_SLICE].concat();
        let shown = |sps: &Sps, there: usize| {
            let sei = [&[0, 0, 0, 1, 0x4E, 0x01][..], &vec![0xFF; ROOM - 10 - there], &[0, 0, 0, 1]].concat();
            let cut = [&sei[..], &sps.nal(), &HEVC_SLICE, &[0xFF; 200]].concat();
            let stream = [(&whole[..], 3_600), (&cut[..], 3_600)];
            *reported_video(true, stream).last().unwrap()
        };
        let another = Sps { width: 1280, height: 720, timing: (1, 50), ..Sps::default() };
        let mut seen = Vec::new();
        for there in 1..=another.nal().len() {
            assert_eq!(shown(&Sps::default(), there), (Some(1920), Some(25.0)), "{there}");
            let shown = shown(&another, there);
            if seen.last() != Some(&shown) {
                seen.push(shown);
            }
        }
        // Not read as far as its size, as far as that, and as its timing.
        assert_eq!(seen, [(Some(1920), Some(25.0)), (Some(1280), None), (Some(1280), Some(50.0))]);
        // One that states none, with 0 to 4 bytes of the start code behind it:
        // three show where it ends.
        let silent = Sps { vui: false, ..Sps::default() };
        let rates = [0, 1, 2, 3, 4].map(|behind| shown(&silent, silent.nal().len() + behind).1);
        assert_eq!(rates, [Some(25.0), Some(25.0), Some(25.0), None, None]);
    }

    /// Nothing is taken off an SPS that says what the last one did, however
    /// the rate shown came about.
    #[test]
    fn an_sps_changes_what_it_says_other_than_the_last() {
        let sps = |width, height, frame_rate, profile: &str, level: &str| SpsInfo {
            width,
            height,
            frame_rate,
            profile: profile.into(),
            level: level.into(),
        };
        let stream = |frame_rate, rate_from_bitstream| VideoStreamState {
            pid: 0x100,
            codec: String::new(),
            stream_type: 0x24,
            width: Some(1920),
            height: Some(1080),
            frame_rate,
            profile: Some("Main".into()),
            level: Some("4.0".into()),
            sps_detected: false,
            rate_from_bitstream,
            ts_rate: Default::default(),
        };
        let says = |frame_rate| sps(1920, 1080, frame_rate, "Main", "4.0");
        let (stated, measured) = (stream(Some(25.0), true), stream(Some(25.0), false));
        for whole in [false, true] {
            assert!(!says(Some(25.0)).changes(&stated, whole));
            assert!(says(Some(50.0)).changes(&stated, whole));
            assert_eq!(says(None).changes(&stated, whole), whole);
            assert!(!says(None).changes(&measured, whole));
            assert!(says(Some(25.0)).changes(&measured, whole));
            for other in [
                sps(1280, 1080, Some(25.0), "Main", "4.0"),
                sps(1920, 720, Some(25.0), "Main", "4.0"),
                sps(1920, 1080, Some(25.0), "Main 10", "4.0"),
                sps(1920, 1080, Some(25.0), "Main", "4.1"),
            ] {
                assert!(other.changes(&stated, whole));
            }
        }
    }

    #[test]
    fn a_random_h265_sps_never_panics() {
        use super::super::hevc_sps::tests::{RANDOM, random_sps};
        for sps in random_sps(RANDOM) {
            if let Some(info) = parse_h265_sps(&remove_emulation_prevention(&sps)) {
                assert!((1..=16_384).contains(&info.width) && (1..=16_384).contains(&info.height));
            }
        }
    }
}
