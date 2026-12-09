// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! File-backed media-player input.
//!
//! Plays one or more local assets — pre-encoded MPEG-TS, MP4 / MOV
//! containers, or still images — as a paced fresh MPEG-TS feed onto the
//! per-input broadcast channel. Designed for the "fallback while live is
//! gone" use case: combine a media-player input with a live primary on a
//! PID-bus Hitless leg of an Assembled flow and the assembler's 200 ms
//! stall threshold cuts over to the player automatically.
//!
//! Files live under the edge's media-library directory (default
//! `~/.bilbycast/media/`, override via `BILBYCAST_MEDIA_DIR`). The manager
//! UI uploads files via chunked WS commands; see `crate::media`.
//!
//! # Source kinds
//!
//! | Kind | Pacing | Codecs | Features required |
//! |------|--------|--------|--------------------|
//! | `ts`    | embedded PCR (or `paced_bitrate_bps`) | passthrough — anything inside the TS | none |
//! | `mp4`   | sample PTS              | H.264 / HEVC video, AAC audio | none (pure-Rust mp4 demux + TsMuxer) |
//! | `image` | encoder frame rate      | re-encode to H.264 + silent AAC | `media-codecs` + `fdk-aac` |
//!
//! The TS path is the lowest-CPU, lowest-latency option — recommended for
//! pre-baked broadcast slates. MP4 and image paths exist for operator
//! convenience (most slate assets live as MP4 in production media stores
//! and as PNG / JPEG marketing artwork).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, anyhow};
use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncReadExt, AsyncSeekExt, BufReader};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::config::models::{MediaPlayerInputConfig, MediaPlayerSource};
use crate::engine::packet::RtpPacket;
use crate::manager::events::{EventSender, EventSeverity, category};
use crate::stats::collector::{FlowStatsAccumulator, MediaPlayerStats, media_player_state};

#[cfg(all(feature = "media-codecs", feature = "fdk-aac"))]
mod image_slate;
#[cfg(all(feature = "media-codecs", feature = "fdk-aac"))]
mod mp4_demux;

// The playlist compatibility planner is pure logic over asset manifests with
// no codec/demuxer dependency, so it is always available (the manager needs
// it to validate a playlist regardless of which media features this edge was
// built with).
pub mod planner;

// The transition state machine is the pure-logic core of the Phase 3
// controller (state graph, generation counter, operator-Next idempotency).
pub mod transition;

// Phase 3b: the controller command surface (operator-Next channel, readiness
// check, runtime flag). The controller LOOP lives in this file
// (`run_controlled`) because it needs the private play_source/PlayerSession;
// this module holds the independent, testable pieces.
pub mod controller;

// Phase 6: explicit rational frame-rate conversion cadence for normalised
// playback. Pure integer arithmetic with no codec/hardware dependency (the
// vendored FFmpeg has `--disable-avfilter`, so there is no fps filter to
// delegate to). Driven by the normalisation pipeline once that lands.
pub mod frame_rate;

/// 188-byte MPEG-TS packet size.
const TS_PACKET: usize = 188;
/// MPEG-TS sync byte (every TS packet starts with this).
const SYNC_BYTE: u8 = 0x47;
/// Maximum trailer length across supported TS packet-size variants:
/// 188 (none), 192-byte M2TS / AVCHD / Blu-ray BDAV (4-byte timestamp prefix
/// — see note in [`detect_ts_packet_size_in_buf`] re: prefix vs. suffix),
/// 204-byte DVB Reed-Solomon (16-byte parity suffix). 16 bytes covers all
/// known broadcast variants.
const MAX_TS_TRAILER: usize = 16;
/// Bundle 7 × 188 = 1316 bytes per `RtpPacket` — the standard MPEG-TS-over-RTP
/// payload framing the rest of the engine already assumes.
pub(super) const PACKETS_PER_BUNDLE: usize = 7;
pub(super) const BUNDLE_SIZE: usize = TS_PACKET * PACKETS_PER_BUNDLE;
/// Fallback when the file has no PCR and no `paced_bitrate_bps` override.
const DEFAULT_FALLBACK_BITRATE_BPS: u64 = 4_000_000;

/// Async-to-OS-thread queue depth for the TS-file pacer. Sized to absorb
/// short scheduler stalls on the producer side without growing wire-side
/// latency: 16 × 1316 B ≈ 21 KB ≈ 34 ms of buffer at 5 Mbps, ≈ 56 µs at
/// 3 Gbps. Producer-side `try_send` is the failure path on overflow — the
/// async loop yields back to tokio and retries so backpressure flows
/// through the channel rather than dropping bundles upstream of the pacer.
const PACER_QUEUE_CAP: usize = 16;

/// Messages from the file-reading async task to the OS-thread pacer.
///
/// Each message carries a fully-prepared `RtpPacket` (transcoder + post-
/// process already applied on the async side under `block_in_place`) plus
/// the producer's latest cumulative-bitrate estimate. Embedding the rate
/// in every bundle (rather than a separate `Bitrate` variant) sidesteps
/// the producer's channel-full backpressure: when the queue is saturated
/// — the steady state for a fast file reader and a 5 Mbps wire pace —
/// an out-of-band rate update would be dropped by `try_send`, leaving
/// the OS thread stuck on its initial rate. Carrying the rate on each
/// bundle guarantees the OS thread sees the current estimate within
/// one bundle period of any change.
struct PacerMsg {
    pkt: crate::engine::packet::RtpPacket,
    /// **Explicit absolute emission deadline** in the pacer's monotonic
    /// clock domain (`crate::engine::wire_emit::monotonic_now_ns`).
    ///
    /// - `Some(t)` — the producer has computed the exact wall time this
    ///   bundle must hit the wire. The OS thread sleeps to `t` and emits,
    ///   ignoring `bitrate_bps`/`content_src_bytes`. Used by the **MP4
    ///   path** (`mp4_demux::play_demuxed`), which anchors each video
    ///   sample's first (PCR-bearing) bundle to the sample's true
    ///   presentation time and spreads the sample's remaining bundles
    ///   across the sample's own duration. This keeps PCR-packet arrival
    ///   exactly linear in PCR value (TR-101290 PCR_AC / PCR_repetition
    ///   pass) while still smoothing a large sample's packet burst — the
    ///   byte-rate mode below can't do both, because byte-rate pacing
    ///   decouples packet arrival from the sample-timestamp PCR clock and
    ///   drifts on VBR content (verified on hardware: byte-rate pacing an
    ///   MP4 grew `pcr_accuracy_errors` continuously, this deadline mode
    ///   holds them at zero).
    /// - `None` — byte-rate mode: the OS thread computes the deadline from
    ///   `bitrate_bps` + `content_src_bytes`.
    ///
    /// The TS-passthrough path (`play_ts_file`) used to be the `None` case,
    /// on the reasoning that a TS has no per-sample presentation timeline
    /// and "real TS files are well-behaved / near-CBR". The second half was
    /// the load-bearing half and it is false: on VBR the estimated rate is
    /// wrong by construction, and byte-rate mode integrates that error
    /// forward without bound. It now anchors on the source's own PCR
    /// instead — which *is* its presentation timeline, and was in the bytes
    /// the whole time — so a TS message carries `Some` from its first PCR
    /// onward. `BILBYCAST_MEDIA_PLAYER_PCR_DEADLINES=0` restores the old
    /// behaviour.
    ///
    /// **A TS pacer thread therefore sees both modes in sequence**: byte-rate
    /// until the first PCR, deadlines after. Anything hoisted out of the
    /// receive loop must survive that transition — `next_target_wall` in
    /// particular is frozen at its pre-PCR value for the rest of the file.
    target_ns: Option<u64>,
    /// Producer's current bitrate estimate (bps) for the file. The OS
    /// thread re-anchors `iter_start_wall` whenever this differs from
    /// its last-seen value. Ignored when `target_ns` is `Some`.
    bitrate_bps: u64,
    /// Number of **source** TS bytes this message represents — i.e. how
    /// much file-content was consumed to produce `pkt`, *including* bytes
    /// from any preceding source bundles the transcoder buffered without
    /// emitting (decode reorder + encoder latency). The pacer derives this
    /// message's wall-clock duration as `content_src_bytes * 8 / bitrate_bps`.
    ///
    /// **Why not pace by a fixed `BUNDLE_SIZE`?** In passthrough every
    /// emitted message is exactly one `BUNDLE_SIZE` source bundle, so a
    /// fixed slice was accidentally correct. With an input-level transcoder
    /// the emitted-message count diverges from the source-bundle count
    /// (the transcoder buffers, then flushes several frames in one call),
    /// so a fixed-`BUNDLE_SIZE` slice under-times the merged messages and
    /// the file plays ~2 % fast (measured: Sky-Witness 1080i25 looped in
    /// ~167.5 s instead of 171.5 s; wire PCR ran +20 000 ppm vs wallclock,
    /// breaking receiver clock recovery -> audio dropout). Crediting each
    /// message with the actual source bytes it carries conserves content
    /// time exactly, independent of how the transcoder chunks its output.
    content_src_bytes: u64,
}

/// Public entry point. Matches the signature shape of `input_test_pattern`
/// and `input_bonded` so the flow runtime calls it through the same
/// per-input forwarder pipeline.
#[allow(clippy::too_many_arguments)]
pub fn spawn_media_player_input(
    config: MediaPlayerInputConfig,
    per_input_tx: broadcast::Sender<RtpPacket>,
    stats: Arc<FlowStatsAccumulator>,
    cancel: CancellationToken,
    events: EventSender,
    flow_id: String,
    input_id: String,
    av_sync_pacer: Option<Arc<crate::engine::av_sync_mux::AvSyncPacer>>,
    // Operator-command channel (Phase 3b). `None` when the flow runtime did
    // not wire one (the controller is opt-in); the legacy loop ignores it.
    cmd_rx: Option<tokio::sync::mpsc::Receiver<controller::MediaPlayerCommand>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        run(
            config,
            per_input_tx,
            stats,
            cancel,
            events,
            flow_id,
            input_id,
            av_sync_pacer,
            cmd_rx,
        )
        .await;
    })
}

/// Resolve the media-library directory. Order:
///
/// 1. `BILBYCAST_MEDIA_DIR` env var (operator override)
/// 2. `$XDG_DATA_HOME/bilbycast/media/` (Linux desktop convention)
/// 3. `$HOME/.bilbycast/media/` (Unix fallback)
/// 4. `./media/` (final fallback when running detached from a $HOME)
///
/// The directory may not exist yet — callers that need to write to it
/// should `tokio::fs::create_dir_all` first.
pub fn media_dir() -> PathBuf {
    if let Ok(p) = std::env::var("BILBYCAST_MEDIA_DIR") {
        return PathBuf::from(p);
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        return PathBuf::from(xdg).join("bilbycast").join("media");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".bilbycast").join("media");
    }
    PathBuf::from("./media")
}

/// Resolve a media filename inside the media directory, rejecting any
/// attempt to escape it via traversal. The validator already does most
/// of the work at config save time; this is a defence-in-depth check
/// against operators editing config.json by hand.
pub fn resolve_media_path(name: &str) -> Result<PathBuf> {
    if name.contains('/') || name.contains('\\') || name.contains('\0') || name.contains("..") {
        return Err(anyhow!("media filename '{name}' is not allowed"));
    }
    Ok(media_dir().join(name))
}

#[allow(clippy::too_many_arguments)]
async fn run(
    config: MediaPlayerInputConfig,
    per_input_tx: broadcast::Sender<RtpPacket>,
    stats: Arc<FlowStatsAccumulator>,
    cancel: CancellationToken,
    events: EventSender,
    flow_id: String,
    input_id: String,
    av_sync_pacer: Option<Arc<crate::engine::av_sync_mux::AvSyncPacer>>,
    cmd_rx: Option<tokio::sync::mpsc::Receiver<controller::MediaPlayerCommand>>,
) {
    events.emit_flow(
        EventSeverity::Info,
        category::FLOW,
        format!(
            "Media-player input '{input_id}' started ({} source(s), loop={}, shuffle={})",
            config.sources.len(),
            config.loop_playback,
            config.shuffle,
        ),
        &flow_id,
    );

    // Build the ingress transcoder once for the whole playlist lifetime so
    // PMT discovery and codec buffers persist across file transitions.
    let mut transcoder = match crate::engine::input_transcode::InputTranscoder::new(
        config.audio_encode.as_ref(),
        config.transcode.as_ref(),
        config.video_encode.as_ref(),
        None,
    ) {
        Ok(t) => {
            if let Some(ref t) = t {
                tracing::info!("Media-player input: ingress transcode active — {}", t.describe());
            }
            t
        }
        Err(e) => {
            events.emit_flow(
                EventSeverity::Critical,
                category::FLOW,
                format!("Media-player input transcode disabled: {e}"),
                &flow_id,
            );
            None
        }
    };
    if let Some(t) = transcoder.as_mut() {
        // A loop splice steps the file's PTS forward over audio that is
        // continuous content: the audio replacer steps its output PTS with
        // the audio's own PES PTS instead of inserting silence (which would
        // put a gap into the programme audio every loop). Every stream of
        // the next file moves by the same splice offset, so following the
        // audio PTS keeps the file's own A/V relationship, as passthrough
        // does.
        t.set_audio_gap_fill(crate::engine::ts_audio_replace::GapFill::Relabel);
    }
    crate::engine::input_transcode::register_ingress_stats(
        stats.as_ref(),
        &input_id,
        transcoder.as_mut(),
        config.audio_encode.as_ref(),
        config.video_encode.as_ref(),
        &events,
    );
    // Media-player CAN play MPTS files — full post-process chain wires
    // up program_filter / pid_overrides_rewriter / pid_map. Synthetic-TS
    // file types (image / mp4 → TsMuxer) get pid_overrides handled by
    // the muxer; for TS-passthrough files, the post-process rewriter
    // re-PIDs them.
    let passthrough_clock = config.passthrough_clock.unwrap_or(false);
    let av_skew_for_post = stats.as_ref().av_skew_reporter_for_input(&input_id);
    let mut post = crate::engine::input_post_process::InputPostProcess::from_config(
        &crate::engine::input_post_process::InputPostProcessConfig {
            program_number: config.program_number,
            pid_overrides: config.pid_overrides.as_ref(),
            pid_map: config.pid_map.as_ref(),
            passthrough_clock,
            av_sync_pacer: av_sync_pacer.as_ref(),
            av_skew: Some(&av_skew_for_post),
        },
    );
    // The muxer-mode clock rewriter reports a source-clock fallback (no
    // PMT learned) as `clock_rewrite_pmt_not_learned`.
    if let Some(p) = post.as_mut() {
        p.set_event_sender(&events, &input_id);
    }
    if let Some(ref _p) = post {
        tracing::info!(
            "Media-player input '{input_id}': ingress post-process active (passthrough_clock={passthrough_clock})"
        );
    }

    let mut seq_num: u16 = 0;
    // One continuity state for the whole playlist's lifetime — carried
    // across loops and file transitions so the on-wire CC + PTS + PCR
    // sequence is continuous regardless of how many times we wrap around
    // or move between sources.
    let mut cont = SpliceContinuity::default();
    // Per-input demux cache — persists across the playlist loop so a looping
    // MP4 is demuxed once, not re-read into RAM every loop. See
    // `mp4_demux::DemuxCache` / `DemuxCacheField`.
    let mut demux_cache = DemuxCacheField::default();

    // Playout telemetry for the whole input's lifetime — see
    // `MediaPlayerStats` doc comment for why this exists independently of
    // `play_source()`'s `Result`. Registered once so the manager can read
    // it via `InputStats.media_player_stats` immediately, even before the
    // first source starts.
    let media_stats = Arc::new(MediaPlayerStats::default());
    stats.set_media_player_stats(&input_id, media_stats.clone());

    // ── Phase 3b controller path (default ON, per-input opt-out) ─────────
    // When the controller is enabled AND the flow runtime wired a command
    // channel, drive playout through the transition state machine so operator
    // `Next` works and natural EOS / loop / Next all commit through one path.
    // Otherwise fall straight through to the legacy sequential loop below,
    // which is left byte-for-byte unchanged (the rollback guarantee).
    if controller::controller_enabled(config.operator_control)
        && let Some(cmd_rx) = cmd_rx {
            run_controlled(
                &config, &per_input_tx, &stats, &cancel, &events, &flow_id, &input_id,
                &mut seq_num, &mut cont, &mut transcoder, &mut post, &mut demux_cache,
                &media_stats, cmd_rx,
            )
            .await;
            return;
        }

    loop {
        let mut order: Vec<usize> = (0..config.sources.len()).collect();
        if config.shuffle && order.len() > 1 {
            shuffle_indices(&mut order);
        }

        // Datagram packetization: bundle at most this many bytes (an integer
        // multiple of 188) into each emitted RtpPacket. Default 7 × 188 =
        // 1316 B (SRT payload size / internet-safe MTU). See
        // `MediaPlayerInputConfig::ts_packets_per_datagram`.
        let bundle_size = (config.ts_packets_per_datagram.max(1) as usize) * TS_PACKET;
        for (pos, &idx) in order.iter().enumerate() {
            if cancel.is_cancelled() {
                return;
            }
            let source = &config.sources[idx];
            media_stats.current_source_index.store(idx as u64, Ordering::Relaxed);
            media_stats.state.store(media_player_state::STARTING, Ordering::Relaxed);
            // Phase 5 transport: the next item is the following playlist entry,
            // or (when looping) the head of the next pass — best-effort under
            // shuffle, which re-orders on wrap.
            let next_source = if pos + 1 < order.len() {
                Some(&config.sources[order[pos + 1]])
            } else if config.loop_playback {
                Some(&config.sources[order[0]])
            } else {
                None
            };
            begin_source_telemetry(media_stats.as_ref(), next_source);
            let mut session = PlayerSession {
                seq_num: &mut seq_num,
                per_input_tx: &per_input_tx,
                stats: &stats,
                cancel: &cancel,
                cont: &mut cont,
                transcoder: &mut transcoder,
                pid_overrides: config.pid_overrides.as_ref(),
                post: &mut post,
                bundle_size,
                pcr_deadlines: controller::pcr_deadlines_enabled(config.pcr_deadlines),
                media_stats: &media_stats,
                events: &events,
                flow_id: &flow_id,
                input_id: &input_id,
                demux_cache: &mut demux_cache,
            };
            let result = play_source(source, &config, &mut session).await;
            if let Err(e) = result {
                media_stats.state.store(media_player_state::FAILED, Ordering::Relaxed);
                let error_code = classify_playback_error(&e);
                events.emit_flow_with_details(
                    EventSeverity::Critical,
                    category::FLOW,
                    format!(
                        "Media-player input '{input_id}': source[{idx}] failed: {e}"
                    ),
                    &flow_id,
                    serde_json::json!({
                        "error_code": error_code,
                        "flow_id": flow_id,
                        "input_id": input_id,
                        "source_index": idx,
                        "source_kind": source_kind_str(source),
                        "source_name": source_name_str(source),
                        "error": e.to_string(),
                    }),
                );
                // Don't tight-loop on a bad file — sleep before moving on.
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
        }

        if !config.loop_playback {
            media_stats.state.store(media_player_state::EXHAUSTED, Ordering::Relaxed);
            events.emit_flow(
                EventSeverity::Info,
                category::FLOW,
                format!(
                    "Media-player input '{input_id}': playlist exhausted (loop=false), idle until cancelled"
                ),
                &flow_id,
            );
            cancel.cancelled().await;
            return;
        }
    }
}

/// Per-iteration handle the source players use to publish bundles, advance
/// the wire sequence counter, and check cancellation. Borrowed (not owned)
/// so each playlist iteration sees a fresh borrow without re-allocating.
pub(super) struct PlayerSession<'a> {
    pub(super) seq_num: &'a mut u16,
    pub(super) per_input_tx: &'a broadcast::Sender<RtpPacket>,
    pub(super) stats: &'a Arc<FlowStatsAccumulator>,
    pub(super) cancel: &'a CancellationToken,
    /// Continuity carried across loop and playlist boundaries — see
    /// [`SpliceContinuity`].
    pub(super) cont: &'a mut SpliceContinuity,
    /// Optional ingress transcoder. None ⇒ passthrough. Borrowed from
    /// the task-level state so it persists across the playlist.
    pub(super) transcoder: &'a mut Option<crate::engine::input_transcode::InputTranscoder>,
    /// Optional PID overrides — when set, synthesised TS muxers (mp4,
    /// image-slate) use these PIDs for PAT/PMT/PCR/video/audio so the
    /// media-player output PID layout aligns with the rest of the flow.
    pub(super) pid_overrides: Option<&'a crate::config::models::TsPidOverridesMap>,
    /// Optional ingress post-process (program_filter / pid_overrides /
    /// pid_map) applied to every emitted TS chunk before publishing onto
    /// the broadcast channel. None ⇒ no post-processing (zero cost).
    pub(super) post: &'a mut Option<crate::engine::input_post_process::InputPostProcess>,
    /// Maximum size in bytes of each emitted datagram (`RtpPacket`) — always
    /// an integer multiple of 188 (the TS packet size). Set once from
    /// [`crate::config::models::MediaPlayerInputConfig::ts_packets_per_datagram`]
    /// (default 7 × 188 = 1316 B, the SRT payload size / internet-safe MTU).
    /// The per-source bundling loops flush at this threshold, so it caps every
    /// datagram uniformly across the ts / mp4 / image source kinds: smaller →
    /// more, smaller datagrams for a low-MTU / tunnel path; larger → jumbo
    /// datagrams for a LAN. Tests construct with the module [`BUNDLE_SIZE`].
    pub(super) bundle_size: usize,
    /// Whether TS playout paces on deadlines anchored to the asset's own PCR
    /// (`true`) or on the legacy byte-rate estimate (`false`).
    ///
    /// Resolved once at input spawn — per-input
    /// [`crate::config::models::MediaPlayerInputConfig::pcr_deadlines`], then
    /// the node-wide `tuning.media_player_pcr_deadlines` — in exactly the same
    /// shape as [`Self::bundle_size`] above, which is likewise read from the
    /// input's config once and carried rather than re-resolved per source.
    pub(super) pcr_deadlines: bool,
    /// Playout telemetry for the whole input's lifetime — see
    /// [`MediaPlayerStats`] doc comment. Shared (not per-source) so progress
    /// counters and pacer-lateness history survive across playlist entries.
    pub(super) media_stats: &'a Arc<MediaPlayerStats>,
    /// Event sender + scope, used for the pacer-lateness latch alarm
    /// (`media_player_pacer_lagging` / `_recovered`) alongside the existing
    /// `media_player_source_*` failure events emitted in `run()`.
    pub(super) events: &'a EventSender,
    pub(super) flow_id: &'a str,
    pub(super) input_id: &'a str,
    /// Per-input demux cache — lets a looping MP4 be demuxed once instead of
    /// re-read into RAM every loop (see `mp4_demux::DemuxCache`). Borrowed
    /// from the task-level state so it persists across the playlist. `()` on
    /// builds without MP4 support (the `mp4` source kind errors there anyway).
    pub(super) demux_cache: &'a mut DemuxCacheField,
}

/// The demux-cache type threaded through [`PlayerSession`]. Real cache with
/// MP4 support compiled in; a zero-sized `()` placeholder otherwise (the
/// `mp4` source kind returns an error without the codecs, so it's never used).
/// A cfg-selected alias keeps `PlayerSession` and its construction sites free
/// of `#[cfg]` noise — both variants implement `Default`, so callers just
/// write `DemuxCacheField::default()`.
#[cfg(all(feature = "media-codecs", feature = "fdk-aac"))]
pub(super) type DemuxCacheField = mp4_demux::DemuxCache;
#[cfg(not(all(feature = "media-codecs", feature = "fdk-aac")))]
pub(super) type DemuxCacheField = ();

/// 30 ms gap inserted between the previous file's last emitted PTS and the
/// next file's first emitted PTS. ≥ 1 video frame at every common rate
/// (24 / 25 / 30 / 50 / 60 fps), enough to keep some hardware decoders
/// from treating a same-tick splice as a stuck timestamp.
const SPLICE_GUARD_TICKS_90K: u64 = 2_700;

/// The inter-file splice guard expressed in nanoseconds of wall time.
/// Keeps the wall gap between looped files equal to the PTS gap.
pub(super) fn splice_guard_ns() -> u64 {
    // 90 kHz ticks -> ns
    SPLICE_GUARD_TICKS_90K * (1_000_000_000 / 90_000)
}


/// Longest a PAT or PMT may go without going out again across a splice
/// before its last copy is repeated. TR 101 290 1.3 / 1.5 allow 500 ms. The
/// check runs at every packet and every filler (fillers are at most 35 ms
/// apart), and a table's deadline is its bundle's; the rest of the margin is
/// the outputs'. A program-filtered output keeps one program's packets out
/// of each filler datagram and re-chunks them into 7-packet datagrams, so
/// across a splice a lone table waits for six more packets: Spain program
/// 186's copies arrived up to 131 ms after their deadline, 531 ms after the
/// last table, when they were due at 400 ms.
const PSI_SPLICE_REPEAT_NS: u64 = 300_000_000;

/// How long after a file opens its splice may still repeat the previous
/// file's PSI. A playlist file whose PAT no longer lists a PMT PID drops it
/// at once; this bounds the rest.
const PSI_SPLICE_GUARD_NS: u64 = 3_000_000_000;

/// PAT / PMT repetition across a splice (TR 101 290 1.3 PAT_error, 1.5
/// PMT_error: each at least every 500 ms).
///
/// A looped file's PSI cadence stops at its last table and restarts at its
/// first: the gap across a splice is the tail after the last table, the
/// splice's wall gap, and the head before the first. On Spain that was
/// 267 + ~257 + 368 ms = 893 ms of PAT (the file repeats it every 475 ms),
/// 955 ms of PMT on 770_H. Nothing downstream repeats it: the ingress
/// rewriter's PSI_RR guard latches off on an MPTS (verbatim passthrough) and
/// runs before an output's program filter, and it re-emits only after 500 ms
/// have already gone by.
///
/// So the player keeps each table's latest complete unit in force as it
/// went out (a PAT or PMT announcing the next one, `current_next_indicator`
/// 0, is not the table: repeated as its last copy, no receiver honouring
/// the indicator would take it for the one in force), with the pacing
/// deadline it left at, and from the moment a file opens until that file
/// sends the table itself (at most [`PSI_SPLICE_GUARD_NS`]) sends the last
/// copy again whenever [`PSI_SPLICE_REPEAT_NS`] has gone by — through the
/// splice's filler PCRs and the new file's head, CC continued. Within a file
/// nothing is added: its own cadence is what it is.
///
/// Only a TS file's own PSI is repeated, and only into the TS file after
/// it: a file this input muxes itself (an MP4, an image slate) forgets the
/// tables ([`Self::forget`]). Kept across one, the last TS file's PAT and
/// PMT went out at the head of the next TS file — seconds stale, so due at
/// once — describing a layout neither file had; a receiver version-keyed
/// on that PMT then ignored the new file's own if it carried the same
/// version. And a table the new file has started to send is not repeated
/// until that unit is through: a copy of the old one landing between the
/// packets of a multi-packet PMT on the same PID truncated the new section.
#[derive(Default)]
pub(super) struct PsiRepeat {
    tables: Vec<PsiTable>,
    /// PMT PIDs of the latest PAT that went out.
    pmt_pids: Vec<u16>,
    /// Deadline of the first packet the current file scheduled.
    opened_ns: Option<u64>,
}

struct PsiTable {
    pid: u16,
    /// Reassembly of a PMT unit (`None` on the PAT, taken whole from one
    /// packet).
    collector: Option<crate::engine::ts_parse::PsiUnitCollector>,
    /// The latest complete unit, as it went out.
    unit: Vec<[u8; TS_PACKET]>,
    /// Pacing deadline it last went out at.
    last_ns: u64,
    /// The current file has sent it itself: no repeating it any more.
    fresh: bool,
    /// The current file has started a unit of it.
    started: bool,
}

impl PsiRepeat {
    /// A file opens: every table is owed until it sends it.
    fn open_file(&mut self) {
        self.opened_ns = None;
        for t in &mut self.tables {
            t.fresh = false;
            t.started = false;
        }
    }

    /// A file whose PSI this does not see plays (one this input muxes
    /// itself): nothing is owed to the file after it.
    fn forget(&mut self) {
        *self = Self::default();
    }

    /// Whether any table is still owed across the current splice.
    fn guarding(&self) -> bool {
        self.tables.iter().any(|t| !t.fresh && !t.unit.is_empty())
    }

    /// A packet of the file went out at `at_ns` (its bundle's deadline):
    /// learn the PAT's PMT PIDs and each table's latest complete unit.
    fn observe(&mut self, pkt: &[u8; TS_PACKET], at_ns: Option<u64>) {
        let pid = ((pkt[1] as u16 & 0x1F) << 8) | pkt[2] as u16;
        let pusi = pkt[1] & 0x40 != 0;
        if at_ns.is_some() && self.opened_ns.is_none() {
            self.opened_ns = at_ns;
        }
        if pid == 0 {
            if !pusi {
                return;
            }
            // The PAT in force, which may sit behind an announced one.
            let Some(start) = crate::engine::ts_parse::pat_section_offset(pkt) else {
                return;
            };
            let programs = crate::engine::ts_parse::parse_pat_programs_at(pkt, start);
            if programs.is_empty() || !crate::engine::ts_parse::verify_psi_crc(pkt, start) {
                return;
            }
            self.pmt_pids = programs.iter().map(|(_, p)| *p).collect();
            let pmts = &self.pmt_pids;
            self.tables.retain(|t| t.pid == 0 || pmts.contains(&t.pid));
            let t = self.table(0);
            t.unit = vec![*pkt];
            t.last_ns = at_ns.unwrap_or(0);
            t.fresh = true;
            return;
        }
        if !self.pmt_pids.contains(&pid) {
            return;
        }
        let t = self.table(pid);
        t.started |= pusi;
        let unit = t
            .collector
            .get_or_insert_with(crate::engine::ts_parse::PsiUnitCollector::pmt)
            .push_packet(pkt, |_| {});
        if let Some(unit) = unit {
            t.unit = unit;
            t.last_ns = at_ns.unwrap_or(0);
            t.fresh = true;
        }
    }

    /// Whether a packet on `pid` is PSI this repeats.
    fn wants(&self, pid: u16) -> bool {
        pid == 0 || self.pmt_pids.contains(&pid)
    }

    fn table(&mut self, pid: u16) -> &mut PsiTable {
        match self.tables.iter().position(|t| t.pid == pid) {
            Some(i) => &mut self.tables[i],
            None => {
                self.tables.push(PsiTable {
                    pid,
                    collector: None,
                    unit: Vec::new(),
                    last_ns: 0,
                    fresh: false,
                    started: false,
                });
                self.tables.last_mut().expect("just pushed")
            }
        }
    }

    /// Before something leaves at `at_ns` during a splice: the units of the
    /// tables owed and not sent for [`PSI_SPLICE_REPEAT_NS`], PAT first, CC
    /// still to be continued by the caller.
    fn due(&mut self, at_ns: u64) -> Vec<[u8; TS_PACKET]> {
        let opened = *self.opened_ns.get_or_insert(at_ns);
        if at_ns.saturating_sub(opened) > PSI_SPLICE_GUARD_NS {
            for t in &mut self.tables {
                t.fresh = true;
            }
            return Vec::new();
        }
        let mut out = Vec::new();
        for t in &mut self.tables {
            if t.fresh || t.unit.is_empty() || t.last_ns == 0 {
                continue;
            }
            // The new file is part-way through its own unit on this PID:
            // an old copy here would cut it short.
            if t.started && t.collector.as_ref().is_some_and(|c| c.mid_unit()) {
                continue;
            }
            if at_ns.saturating_sub(t.last_ns) >= PSI_SPLICE_REPEAT_NS {
                out.extend_from_slice(&t.unit);
                t.last_ns = at_ns;
            }
        }
        out
    }
}

/// Continuity state threaded through every `play_*_file` call so the wire
/// stream stays smooth across loop and playlist boundaries.
///
/// Without this, every loop or file transition would reset CC to 0, jump
/// PTS/DTS/PCR backward, and leave receivers re-initialising their decoder
/// state on a 1–2 s glitch. With it, the on-wire MPEG-TS is one continuous
/// stream from the receiver's perspective, regardless of how many files
/// the playlist contains or how many times any of them loops.
///
/// Allocation policy: the only allocator activity on the data path is the
/// first-seen-PID insert into [`Self::last_cc`] (≤ ~10 entries across a
/// playlist's lifetime). Per-packet rewriting is in-place on the existing
/// 188-byte buffer.
#[derive(Default)]
pub(super) struct SpliceContinuity {
    /// Per-PID continuity counter as last sent on the wire. A fresh
    /// `play_*_file` call rewrites every emitted packet's CC so the
    /// sequence picks up immediately after the previous file's, instead
    /// of resetting to whatever the source happened to start at.
    last_cc: HashMap<u16, u8>,

    /// 90 kHz PTS value the next file should emit on its first PES.
    /// Initially 0 (cold start); after each file closes, set to
    /// `last_emitted_output_pts_90k + SPLICE_GUARD_TICKS_90K`.
    next_target_output_pts_90k: u64,

    /// Last 90 kHz PTS emitted on the wire by the most recent file.
    /// Drives the next file's [`Self::next_target_output_pts_90k`].
    last_emitted_output_pts_90k: u64,

    /// Monotonic wall-clock deadline (ns) of the last bundle the previous
    /// file scheduled, or 0 on a cold start.
    ///
    /// Lets the next file place its epoch so the WALL gap between loops
    /// equals the PTS gap. Without it each loop re-anchored to
    /// `now + PREROLL`, so wall advanced by `file_span + preroll +
    /// teardown` while PTS advanced by only `file_span +
    /// SPLICE_GUARD_TICKS_90K` (30 ms) — the emitted timeline ran
    /// systematically SHORT of real time every loop, draining the
    /// receiver's buffer monotonically. On a 24/7 slate that is tens of
    /// seconds a day on a stream that looks clean over any short window.
    last_scheduled_deadline_ns: u64,

    /// The previous file was a TS file paced on its PCR: its last
    /// anchor-PID PCR's `(pacing deadline ns, output value 27 MHz, PID)`.
    /// The next TS file schedules its first PCR at `deadline + PCR gap` so
    /// the wall gap across the splice equals the PCR gap (defect 3d:
    /// re-epoching at `now` ran each loop ~70-85 ms ahead of real time —
    /// gate 5's +84-89 ppm over a 10-minute loop). `None` after any other
    /// kind of file, or a byte-rate-paced one.
    ts_last_pcr: Option<(u64, u64, u16)>,

    /// The previous TS file's last output PCR on every *other* PCR PID — the
    /// other programs of an MPTS played whole. Their fillers across the
    /// splice ride the anchor's (see `ts_loop_carry`); without them each
    /// such program went the whole splice gap with no PCR at all.
    ts_last_other_pcrs: Vec<(u16, u64)>,

    /// The previous TS file's last output timestamp on every other audio /
    /// video PID (DTS for video) and the step it needs past it: the next
    /// file's offset keeps each of them moving forward (see
    /// `play_ts_file`'s splice target).
    ts_last_es: Vec<(u16, u64, u64)>,

    /// The previous TS file's audio access-unit lengths, `(PID, samples,
    /// rate)` — the grid `whole_audio_frames` keeps each audio PID on.
    ts_last_audio_au: Vec<(u16, u32, u32)>,

    /// The previous TS file's last emitted video DTS (output domain, 90 kHz)
    /// and its DTS step. The next TS file raises its target PTS so its
    /// first kept video DTS lands past it (defect 7b: the next loop's first
    /// video DTS used to land before the previous loop's last — the anchor
    /// considered only audio and PCR).
    last_video_dts: Option<(u64, u64)>,

    /// PAT / PMT repetition across a splice (see [`PsiRepeat`]).
    pub(super) psi: PsiRepeat,

    /// Identity of the previous file. Distinguishes a same-file loop
    /// (no real boundary, no need to flag) from a playlist transition
    /// (different file → set discontinuity_indicator).
    last_source_id: Option<String>,

    /// Codec/PID layout of the previous file. Used by MP4 + image paths
    /// to decide whether to bump the synthesised PMT `version_number`
    /// and whether to flag the splice as a real discontinuity.
    last_layout: Option<StreamLayout>,

    /// Monotonic synthesised-PMT `version_number`, mod 32. Bumped only
    /// on a real layout change — gratuitous bumps cause receiver decoder
    /// re-init (audible audio dropouts on Apple decoders specifically).
    pmt_version: u8,

    /// One-shot flag: set at file open when the upcoming first packet
    /// should carry `discontinuity_indicator=1`. Consumed (cleared) by
    /// the first emitted packet that has space for the flag.
    pending_discontinuity: bool,

    /// True after the very first file has played. Used to gate
    /// [`Self::pending_discontinuity`] — the cold-start file has no
    /// preceding stream to be discontinuous from.
    has_played_at_least_one_file: bool,

    /// Converged cumulative bitrate from the previous `play_ts_file` /
    /// `play_demuxed` call. Carried across loops so the OS-thread pacer
    /// starts at the known-good rate instead of the head-scan estimate
    /// (which overshoots by 10-20% on the first second of every loop,
    /// accumulating wire_tx excess that never drains).
    ///
    /// **Only valid for a loop of the same source** — see
    /// [`Self::last_converged_bitrate_source`]. Read this field directly
    /// only through a check against that source id; a bare read here would
    /// reintroduce issue #68 (a playlist transition to a different file
    /// with a different bitrate starting its pacer at the previous file's
    /// rate).
    pub(super) last_converged_bitrate_bps: Option<u64>,
    /// Source identity (matches [`source_name_str`]) that produced
    /// [`Self::last_converged_bitrate_bps`]. `SpliceContinuity` persists
    /// for the whole playlist's lifetime, so without this scope check the
    /// carried rate leaks across a transition to a genuinely different
    /// file — a materially different bitrate, frame rate, or GOP structure
    /// then starts the new file's pacer at the wrong rate, producing pacer
    /// queue growth / excess lateness / bursty delivery right at the
    /// playlist boundary (issue #68). `None` until the first file closes.
    pub(super) last_converged_bitrate_source: Option<String>,
}

impl SpliceContinuity {
    /// Where a file whose TS this input muxes itself (an MP4, an image
    /// slate) starts its timeline: the previous file's continuation, or on
    /// the flow's first file the muxer's PCR lead. The muxer's PCR runs that
    /// far behind the first timestamp, so from 0 the first PCR sat just below
    /// the 33-bit wrap and wrapped 100 ms in.
    pub(super) fn muxed_start_pts_90k(&self) -> u64 {
        if self.has_played_at_least_one_file {
            self.next_target_output_pts_90k
        } else {
            self.next_target_output_pts_90k.max(crate::engine::rtmp::ts_mux::PCR_LEAD_90K)
        }
    }

    /// The muxer for a file whose TS this input muxes itself, started at
    /// [`Self::muxed_start_pts_90k`]. After the first file that timeline
    /// continues the one already on the wire, so the muxer is told so
    /// (`TsMuxer::continue_timeline`): its PCR keeps the lead from the
    /// first frame. A fresh muxer takes a first timestamp inside its PCR
    /// lead for a timeline starting there and holds the PCR at 0 — right at
    /// a cold start, wrong at a continuation that lands within a second
    /// before the 33-bit wrap (every 26.5 h), where it held the PCR up to a
    /// second ahead of the frames.
    pub(super) fn ts_muxer(&self) -> crate::engine::rtmp::ts_mux::TsMuxer {
        let mut m = crate::engine::rtmp::ts_mux::TsMuxer::new();
        if self.has_played_at_least_one_file {
            m.continue_timeline();
        }
        m
    }

    /// Called by `play_source` before dispatching to the per-format
    /// player. Compares the new source against the previous one and
    /// arms `pending_discontinuity` if the layout (or the source itself)
    /// has changed.
    pub(super) fn open_file(&mut self, source_id: &str) {
        let is_transition = self
            .last_source_id
            .as_deref()
            .is_some_and(|prev| prev != source_id);
        // First-ever file: never flag — there's no preceding stream to be
        // discontinuous from. Self-loop (same source_id): no flag — our
        // CC + PTS rewriting keeps the splice clean. Real transition: flag.
        //
        // (Reverted from 2189c62's "always flag" behaviour: that change
        // armed DI=1 every loop iteration and, paired with the last-PCR
        // close_file anchor below, introduced a small `SPLICE_GUARD`-sized
        // PCR jump every ~170 s loop. VLC's audio decoder did not
        // re-zero its buffer fill on every DI=1, so the small jumps
        // compounded into perceptible A/V drift over 5+ minutes. The
        // pre-2189c62 behaviour — anchor on max-emitted-PTS so PCR
        // continues from where the file naturally ended — kept audio in
        // sync across loops on the Sky Witness 1080i25 testbed.)
        if self.has_played_at_least_one_file && is_transition {
            self.pending_discontinuity = true;
        }
        self.last_source_id = Some(source_id.to_string());
        self.psi.open_file();
    }

    /// [`Self::open_file`] for a file whose TS this input muxes itself (an
    /// MP4, an image slate): its PSI never passes [`PsiRepeat::observe`],
    /// so the previous TS file's tables are forgotten rather than repeated
    /// into the TS file after it (see [`PsiRepeat`]).
    pub(super) fn open_muxed_file(&mut self, source_id: &str) {
        self.open_file(source_id);
        self.psi.forget();
    }

    /// Called by each per-format player at the end of a file to update
    /// the target PTS for the *next* file's first emit. `last_pts_90k`
    /// is the high-water-mark 90 kHz PTS the caller wants the next file's
    /// timeline to continue from.
    ///
    /// **TS-passthrough callers should prefer `max_audio_pts` over
    /// `max_video_pts`.** Real broadcast captures end with the last video
    /// PES PTS ~1 s past the last audio PES PTS (mux buffering — video is
    /// muxed ahead of decode time). Anchoring on `max_video_pts` shoves
    /// the next loop's first PCR forward by that delta, leaving a ~1 s
    /// audio gap on the wire every loop (receiver buffer underruns →
    /// audible silence per loop). Anchoring on `max_audio_pts` keeps the
    /// audio timeline tight: the next loop's first audio PES starts
    /// `SPLICE_GUARD + audio_mux_delay` after the previous loop's last
    /// audio sample (~200 ms total) instead of ~1 s.
    ///
    /// Synthesised paths (`play_mp4`, `play_image_file`) where audio and
    /// video are muxed in lockstep have a single max-PTS and pass it
    /// directly.
    /// Wall-clock deadline (ns) of the last bundle the previous file
    /// scheduled, or 0 if none (cold start, or a byte-rate-paced entry).
    pub(super) fn last_scheduled_deadline_ns(&self) -> u64 {
        self.last_scheduled_deadline_ns
    }

    pub(super) fn close_file(&mut self, last_pts_90k: u64) {
        self.close_file_with_deadline(last_pts_90k, 0);
    }

    /// As [`Self::close_file`], but also records the wall-clock deadline
    /// of the last bundle scheduled, so the next file can continue the
    /// wall timeline instead of re-anchoring to `now`. Pass 0 when the
    /// caller does not pace against absolute deadlines (the byte-rate
    /// TS path), which leaves the next file to cold-start its epoch.
    pub(super) fn close_file_with_deadline(
        &mut self,
        last_pts_90k: u64,
        last_deadline_ns: u64,
    ) {
        self.ts_last_pcr = None;
        self.ts_last_other_pcrs.clear();
        self.ts_last_es.clear();
        self.ts_last_audio_au.clear();
        self.last_video_dts = None;
        self.last_scheduled_deadline_ns = last_deadline_ns;
        self.last_emitted_output_pts_90k = last_pts_90k;
        // 33-bit wrap: PTS is 33 bits, target rolls over with it.
        self.next_target_output_pts_90k = last_pts_90k
            .wrapping_add(SPLICE_GUARD_TICKS_90K)
            & 0x1_FFFF_FFFF;
        self.has_played_at_least_one_file = true;
    }

    /// The TS variant of [`Self::close_file`]: also carries the last
    /// anchor-PID PCR (see [`Self::ts_last_pcr`]) and the last video DTS
    /// (see [`Self::last_video_dts`]) to the next TS file. Leaves
    /// `last_scheduled_deadline_ns` at 0, as before, so an MP4 after a TS
    /// still cold-starts its own epoch.
    pub(super) fn close_ts_file(
        &mut self,
        last_pts_90k: u64,
        last_pcr: Option<(u64, u64, u16)>,
        last_video_dts: Option<(u64, u64)>,
        last_other_pcrs: Vec<(u16, u64)>,
        last_es: Vec<(u16, u64, u64)>,
        last_audio_au: Vec<(u16, u32, u32)>,
    ) {
        self.close_file(last_pts_90k);
        self.ts_last_pcr = last_pcr;
        self.last_video_dts = last_video_dts;
        self.ts_last_es = last_es;
        self.ts_last_audio_au = last_audio_au;
        if last_pcr.is_some() {
            self.ts_last_other_pcrs = last_other_pcrs;
        }
    }

    /// Update [`Self::last_layout`]; if it changed, bump `pmt_version`.
    /// Returns true if the layout changed (i.e. this is a real layout
    /// boundary, not just a same-file loop).
    pub(super) fn update_layout(&mut self, new_layout: StreamLayout) -> bool {
        let changed = self.last_layout.as_ref() != Some(&new_layout);
        if changed {
            self.pmt_version = self.pmt_version.wrapping_add(1) & 0x1F;
            self.last_layout = Some(new_layout);
        }
        changed
    }

    /// The carried pacer bitrate, scoped to a loop of `source_id` — `None`
    /// on a genuine transition to a different source, even though
    /// [`Self::last_converged_bitrate_bps`] itself is still populated from
    /// whatever source played last. See the field doc comment and issue
    /// #68 for why this scope check exists.
    pub(super) fn carried_bitrate_for(&self, source_id: &str) -> Option<u64> {
        if self.last_converged_bitrate_source.as_deref() == Some(source_id) {
            self.last_converged_bitrate_bps
        } else {
            None
        }
    }

    /// Record the converged pacer bitrate for `source_id`, called at the
    /// end of each per-format player. Pairs with
    /// [`Self::carried_bitrate_for`] — always write both fields together so
    /// they can never disagree about which source the rate belongs to.
    pub(super) fn set_converged_bitrate(&mut self, source_id: &str, bps: u64) {
        self.last_converged_bitrate_bps = Some(bps);
        self.last_converged_bitrate_source = Some(source_id.to_string());
    }
}

/// Stream-layout fingerprint used by the MP4 + image paths to decide
/// whether a file boundary is a real layout change (codec / PID / audio
/// added or removed). Match → no PMT version bump. Mismatch → bump.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StreamLayout {
    pub video_pid: Option<u16>,
    pub video_stream_type: Option<u8>,
    pub audio_pid: Option<u16>,
    pub audio_stream_type: Option<u8>,
}

/// Map a playback failure onto a stable `error_code` string carried in the
/// `Media-player source failed` Critical event's `details`. The manager UI
/// keys off these codes (rather than the free-form message) to attribute
/// failures and decide whether to highlight the file in the library picker.
///
/// Emit `media_player_transition_started` (Phase 3b) — a boundary was armed
/// and is about to commit.
fn emit_transition_started(
    events: &EventSender,
    flow_id: &str,
    input_id: &str,
    transition_id: &str,
    generation: u64,
    from_index: usize,
    to_index: usize,
    trigger: &str,
) {
    events.emit_flow_with_details(
        EventSeverity::Info,
        category::FLOW,
        format!("Media-player input '{input_id}': transition {from_index}→{to_index} ({trigger})"),
        flow_id,
        serde_json::json!({
            "error_code": "media_player_transition_started",
            "flow_id": flow_id,
            "input_id": input_id,
            "transition_id": transition_id,
            "generation": generation,
            "from_index": from_index,
            "to_index": to_index,
            "trigger": trigger,
        }),
    );
}

/// Emit `media_player_transition_completed` (Phase 3b) — the new source's
/// generation is now on air.
fn emit_transition_completed(
    events: &EventSender,
    flow_id: &str,
    input_id: &str,
    cr: &transition::CommitResult,
) {
    events.emit_flow_with_details(
        EventSeverity::Info,
        category::FLOW,
        format!(
            "Media-player input '{input_id}': transition complete {}→{} (gen {})",
            cr.previous_index, cr.new_index, cr.new_generation
        ),
        flow_id,
        serde_json::json!({
            "error_code": "media_player_transition_completed",
            "flow_id": flow_id,
            "input_id": input_id,
            "transition_id": cr.transition_id,
            "generation": cr.new_generation,
            "previous_index": cr.previous_index,
            "current_index": cr.new_index,
        }),
    );
}

/// Emit `media_player_next_prepare_failed` (Phase 3b) — an operator `Next`
/// target could not be prepared, so the current source stays on air.
fn emit_next_prepare_failed(events: &EventSender, flow_id: &str, input_id: &str, target_index: usize) {
    events.emit_flow_with_details(
        EventSeverity::Warning,
        category::FLOW,
        format!("Media-player input '{input_id}': Next target[{target_index}] not ready — keeping current source"),
        flow_id,
        serde_json::json!({
            "error_code": "media_player_next_prepare_failed",
            "flow_id": flow_id,
            "input_id": input_id,
            "target_index": target_index,
        }),
    );
}

/// Walks `anyhow`'s error chain looking for an `io::Error` first (file
/// open / read failures preserve `io::Error` via `.with_context`), then
/// falls back to message-pattern matching for parse-level errors that
/// originate as plain `anyhow!` macros.
pub(super) fn classify_playback_error(err: &anyhow::Error) -> &'static str {
    for cause in err.chain() {
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            return match io_err.kind() {
                std::io::ErrorKind::NotFound => "media_player_source_missing",
                std::io::ErrorKind::PermissionDenied => "media_player_source_missing",
                std::io::ErrorKind::InvalidData => "media_player_source_unsupported",
                _ => "media_player_source_render_failed",
            };
        }
    }
    let msg = err.to_string();
    let msg_lc = msg.to_lowercase();
    if msg_lc.contains("no sync byte")
        || msg_lc.contains("not mpeg-ts")
        || msg_lc.contains("severely corrupt")
        || msg_lc.contains("fragmented mp4")
    {
        return "media_player_source_unsupported";
    }
    if msg_lc.contains("requires the 'media-codecs'") {
        return "media_player_source_codec_unsupported";
    }
    "media_player_source_failed"
}

fn source_kind_str(source: &MediaPlayerSource) -> &'static str {
    match source {
        MediaPlayerSource::Ts { .. } => "ts",
        MediaPlayerSource::Mp4 { .. } => "mp4",
        MediaPlayerSource::Image { .. } => "image",
    }
}

fn source_name_str(source: &MediaPlayerSource) -> &str {
    match source {
        MediaPlayerSource::Ts { name, .. } => name,
        MediaPlayerSource::Mp4 { name } => name,
        MediaPlayerSource::Image { name, .. } => name,
    }
}

/// Phase 3b controller loop. Replaces the legacy sequential playlist loop
/// when the controller is enabled, driving every boundary — natural EOS,
/// loop wrap, and operator `Next` — through the transition state machine.
///
/// Structure: for the active source, run `play_source` on a per-source child
/// cancel token while `select!`ing on the operator-command channel. A `Next`
/// that the state machine accepts and whose target is openable cancels the
/// child token (cutting the current source), then commits; natural completion
/// arms and commits the next boundary. The transition machine owns the
/// generation counter and the double-click / hold semantics; this loop only
/// performs the I/O each decision implies.
#[allow(clippy::too_many_arguments)]
async fn run_controlled(
    config: &MediaPlayerInputConfig,
    per_input_tx: &broadcast::Sender<RtpPacket>,
    stats: &Arc<FlowStatsAccumulator>,
    cancel: &CancellationToken,
    events: &EventSender,
    flow_id: &str,
    input_id: &str,
    seq_num: &mut u16,
    cont: &mut SpliceContinuity,
    transcoder: &mut Option<crate::engine::input_transcode::InputTranscoder>,
    post: &mut Option<crate::engine::input_post_process::InputPostProcess>,
    demux_cache: &mut DemuxCacheField,
    media_stats: &Arc<MediaPlayerStats>,
    mut cmd_rx: tokio::sync::mpsc::Receiver<controller::MediaPlayerCommand>,
) {
    use transition::{NextOutcome, NextRequest, TransitionMachine, TransitionTrigger};

    let bundle_size = (config.ts_packets_per_datagram.max(1) as usize) * TS_PACKET;
    // Draw the first permutation here; each loop wrap re-permutes at the commit
    // that lands back on index 0 (see `reshuffle_on_wrap` below). `order` holds
    // indices INTO `config.sources`, while the state machine's indices are into
    // `order`, so permuting it never disturbs the machine's stable index space.
    let mut order: Vec<usize> = (0..config.sources.len()).collect();
    if config.shuffle && order.len() > 1 {
        shuffle_indices(&mut order);
    }
    if order.is_empty() {
        cancel.cancelled().await;
        return;
    }

    let mut sm = TransitionMachine::new(order.len(), config.loop_playback);
    let mut tid_counter: u64 = 0;
    sm.begin_playing();
    events.emit_flow(
        EventSeverity::Info,
        category::FLOW,
        format!("Media-player input '{input_id}': controller path active (operator Next enabled)"),
        flow_id,
    );

    loop {
        if cancel.is_cancelled() {
            return;
        }
        let active = sm.active_index();
        let cfg_idx = order[active];
        let source = &config.sources[cfg_idx];
        media_stats.current_source_index.store(cfg_idx as u64, Ordering::Relaxed);
        media_stats.generation.store(sm.generation(), Ordering::Relaxed);
        media_stats.state.store(media_player_state::STARTING, Ordering::Relaxed);
        // Phase 5 transport: the next item the state machine would advance to
        // (next in order, or the head when looping).
        let next_source = {
            let next_active = if active + 1 < order.len() {
                Some(active + 1)
            } else if config.loop_playback {
                Some(0)
            } else {
                None
            };
            next_active.map(|na| &config.sources[order[na]])
        };
        begin_source_telemetry(media_stats.as_ref(), next_source);

        // Per-source child token: cancelling it cuts only this source (for an
        // operator Next); the input-wide `cancel` still stops everything.
        let source_cancel = cancel.child_token();
        let mut session = PlayerSession {
            seq_num: &mut *seq_num,
            per_input_tx,
            stats,
            cancel: &source_cancel,
            cont: &mut *cont,
            transcoder: &mut *transcoder,
            pid_overrides: config.pid_overrides.as_ref(),
            post: &mut *post,
            bundle_size,
            pcr_deadlines: controller::pcr_deadlines_enabled(config.pcr_deadlines),
            media_stats,
            events,
            flow_id,
            input_id,
            demux_cache: &mut *demux_cache,
        };
        let play_fut = play_source(source, config, &mut session);
        tokio::pin!(play_fut);

        let mut was_cut = false;
        let mut play_result: Result<()> = Ok(());
        let mut cmd_closed = false;
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => { return; }
                res = &mut play_fut => { play_result = res; break; }
                maybe_cmd = cmd_rx.recv(), if !cmd_closed => {
                    let cmd = match maybe_cmd {
                        Some(c) => c,
                        None => { cmd_closed = true; continue; }
                    };
                    match cmd {
                        controller::MediaPlayerCommand::Next { expected_generation, request_id, reply } => {
                            tid_counter += 1;
                            let tid_val = tid_counter;
                            let outcome = sm.request_next(
                                &NextRequest { expected_generation, request_id },
                                || format!("mp-{tid_val}"),
                            );
                            // Pull out target + transition id without holding a
                            // borrow across the `reply.send(outcome)` move.
                            let accepted = match &outcome {
                                NextOutcome::Accepted { target_index, transition_id, .. } => {
                                    Some((*target_index, transition_id.clone()))
                                }
                                _ => None,
                            };
                            match accepted {
                                Some((target, tid_str)) => {
                                    if controller::source_openable(&config.sources[order[target]]) {
                                        let cur_gen = sm.generation();
                                        let _ = reply.send(outcome);
                                        emit_transition_started(events, flow_id, input_id, &tid_str, cur_gen, active, target, "operator_next");
                                        source_cancel.cancel();
                                        was_cut = true;
                                        break;
                                    } else {
                                        sm.cancel_armed();
                                        let _ = reply.send(NextOutcome::Rejected { code: "media_player_next_not_ready" });
                                        emit_next_prepare_failed(events, flow_id, input_id, target);
                                    }
                                }
                                None => {
                                    let _ = reply.send(outcome);
                                }
                            }
                        }
                    }
                }
            }
        }

        if was_cut {
            // Let the cancelled source finish returning (releases file/codec
            // state) before committing the boundary.
            let _ = play_fut.as_mut().await;
            let cr = sm.commit();
            media_stats.generation.store(cr.new_generation, Ordering::Relaxed);
            reshuffle_on_wrap(config, &mut order, &cr);
            emit_transition_completed(events, flow_id, input_id, &cr);
            sm.settle_playing();
            continue;
        }

        // Natural completion (or error).
        if let Err(e) = &play_result {
            media_stats.state.store(media_player_state::FAILED, Ordering::Relaxed);
            let error_code = classify_playback_error(e);
            events.emit_flow_with_details(
                EventSeverity::Critical,
                category::FLOW,
                format!("Media-player input '{input_id}': source[{cfg_idx}] failed: {e}"),
                flow_id,
                serde_json::json!({
                    "error_code": error_code,
                    "flow_id": flow_id,
                    "input_id": input_id,
                    "source_index": cfg_idx,
                    "source_kind": source_kind_str(source),
                    "source_name": source_name_str(source),
                    "error": e.to_string(),
                }),
            );
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }

        let trigger = if active + 1 >= order.len() {
            TransitionTrigger::Loop
        } else {
            TransitionTrigger::NaturalEos
        };
        tid_counter += 1;
        let tid_val = tid_counter;
        match sm.arm_natural(trigger, || format!("mp-{tid_val}")) {
            Some(_target) => {
                // Best-effort readiness: if the next file is missing, play_source
                // will error and the loop's error handler sleeps 2 s, matching
                // the legacy loop's behaviour.
                sm.set_next_ready(true);
                if sm.on_current_exhausted() {
                    let cr = sm.commit();
                    media_stats.generation.store(cr.new_generation, Ordering::Relaxed);
                    reshuffle_on_wrap(config, &mut order, &cr);
                    sm.settle_playing();
                }
            }
            None => {
                media_stats.state.store(media_player_state::EXHAUSTED, Ordering::Relaxed);
                events.emit_flow(
                    EventSeverity::Info,
                    category::FLOW,
                    format!("Media-player input '{input_id}': playlist exhausted (loop=false), idle until cancelled"),
                    flow_id,
                );
                // Keep answering `Next` while parked. `cmd_rx` is owned by this
                // task and the only `recv()` lives in the per-source select!
                // that has already exited, so simply awaiting cancellation here
                // strands every subsequent Next: `cmd_tx.send()` still succeeds
                // (nothing removes the entry from `media_player_command_txs`),
                // the buffered message keeps its oneshot::Sender alive, and the
                // dispatcher's unbounded `reply_rx.await` never resolves — no
                // command_ack, and one parked handler task per press holding
                // Arc clones until the flow stops.
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => return,
                        cmd = cmd_rx.recv() => match cmd {
                            Some(controller::MediaPlayerCommand::Next { reply, .. }) => {
                                let _ = reply.send(NextOutcome::Rejected {
                                    code: transition::reject_code::PLAYLIST_EXHAUSTED,
                                });
                            }
                            None => {
                                cancel.cancelled().await;
                                return;
                            }
                        },
                    }
                }
            }
        }
    }
}

/// Phase 5 transport telemetry, called as each source begins. Records the
/// wall-clock start (the snapshot derives elapsed-in-source from it), clears the
/// per-source known duration (an MP4 sets it once opened; TS/image leave it
/// unknown), and evaluates whether the next playlist item can be opened right
/// now so the UI can flag a `Next` that would cut to dead air. Cheap: one clock
/// read plus one stat of the next file, once per source transition.
fn begin_source_telemetry(media_stats: &MediaPlayerStats, next_source: Option<&MediaPlayerSource>) {
    let now_ms = crate::util::time::now_us() / 1000;
    media_stats.current_source_started_ms.store(now_ms, Ordering::Relaxed);
    media_stats.current_source_duration_ms.store(0, Ordering::Relaxed);
    // Reset video-presence to "unknown" so a previous source's value never
    // lingers; the per-format player stamps it once it knows (MP4 sets it
    // accurately from the demux, the TS path leaves it unknown).
    media_stats.current_source_has_video.store(0, Ordering::Relaxed);
    let ready = match next_source {
        Some(s) if controller::source_openable(s) => 1,
        Some(_) => 2,
        None => 0,
    };
    media_stats.next_source_ready.store(ready, Ordering::Relaxed);
}

async fn play_source(
    source: &MediaPlayerSource,
    cfg: &MediaPlayerInputConfig,
    session: &mut PlayerSession<'_>,
) -> Result<()> {
    // Source identity used by SpliceContinuity to distinguish a same-file
    // loop (no flag) from a real playlist transition (flag).
    let source_id = source_name_str(source).to_string();
    match source {
        MediaPlayerSource::Ts { .. } => session.cont.open_file(&source_id),
        MediaPlayerSource::Mp4 { .. } | MediaPlayerSource::Image { .. } => {
            session.cont.open_muxed_file(&source_id)
        }
    }

    match source {
        MediaPlayerSource::Ts { name, program_number } => {
            let path = resolve_media_path(name)?;
            play_ts_file(&path, cfg.paced_bitrate_bps, *program_number, session).await
        }
        MediaPlayerSource::Mp4 { name } => {
            let path = resolve_media_path(name)?;
            play_mp4(&path, cfg.paced_bitrate_bps, session).await
        }
        MediaPlayerSource::Image {
            name,
            fps,
            bitrate_kbps,
            audio_silence,
            duration_secs,
        } => {
            let path = resolve_media_path(name)?;
            play_image(&path, *fps, *bitrate_kbps, *audio_silence, *duration_secs, session).await
        }
    }
}

// ── TS file player ───────────────────────────────────────────────────────

/// Play one MPEG-TS file end-to-end. Pacing prefers embedded PCR; if the
/// file has no PCR-bearing packets in the first second of reading, falls
/// back to `paced_bitrate_bps` (or [`DEFAULT_FALLBACK_BITRATE_BPS`] when
/// the operator left that unset).
///
/// When `program_number` is `Some(n)`, every packet is run through a
/// [`TsProgramFilter`] before the per-packet rewriters and pacing — only
/// the target program's PAT (rewritten to single-program form), PMT, PCR,
/// and ES PIDs reach the bundle. Other-program packets are dropped before
/// pacing so the wire pace tracks the target program's PCR cadence rather
/// than the cross-program average. When `None`, the file passes through
/// unchanged (full MPTS or SPTS, identical to legacy behaviour).
async fn play_ts_file(
    path: &Path,
    paced_bitrate_bps: Option<u64>,
    program_number: Option<u16>,
    session: &mut PlayerSession<'_>,
) -> Result<()> {
    session.media_stats.reader_mode.store(
        crate::stats::collector::media_player_reader_mode::TS,
        Ordering::Relaxed,
    );
    let mut file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("open {}", path.display()))?;

    // Auto-detect the on-disk TS stride (188 / 192 / 204) from the head.
    // 188 = canonical MPEG-TS. 192 = M2TS / AVCHD / Blu-ray BDAV (4-byte
    // timestamp prefix per packet). 204 = DVB Reed-Solomon parity suffix
    // (broadcast captures from professional DVB tuners). Anything else
    // falls back to 188 + the existing resync loop.
    // Single 512 KB head probe used for both stride detection AND
    // bitrate pre-scan. Sized to cover ~200 ms of source content even
    // at 10 Mbps, which is comfortably above the worst-case 40-ms
    // inter-PCR cadence — and on a multi-program MPTS the per-PID
    // PCR cadence still fits because the file's first PCR sits within
    // the first ~10 KB of any well-formed broadcast capture.
    //
    // Pre-scanning eliminates the per-loop slow-start that otherwise
    // leaves the pacer below source rate for several seconds every
    // time a media-player file restarts — the dominant source of
    // PCR-vs-wallclock drift across loops on short files (Ten.ts loops
    // every 63 s, so a 50-s slow-start covers most of the loop).
    // When a program filter is active, the filter needs PAT + PMT
    // discovery before it starts producing output. On a typical DVB-T
    // MPTS the PAT appears within the first ~100 KB, and the PMT
    // shortly after. With a 512 KB head, only ~50 KB of filtered
    // content survives — too little for scan_head_bitrate's 100 ms
    // minimum PCR span. 2 MB gives ~500 KB of filtered content on a
    // 4-program MPTS (660 ms at 5.5 Mbps), comfortably above the
    // threshold. Still fast on SSD (<5 ms).
    let head_size = if program_number.is_some() { 2 * 1024 * 1024 } else { 512 * 1024 };
    let mut head = vec![0u8; head_size];
    let head_len = file
        .read(&mut head)
        .await
        .with_context(|| format!("probe head of {}", path.display()))?;
    head.truncate(head_len);
    let stride = detect_ts_packet_size_in_buf(&head);
    let head_bitrate_raw = scan_head_bitrate(&head, stride);
    let head_bitrate = if let Some(pn) = program_number {
        // MPTS: scan_head_bitrate on the raw file measures the total mux
        // rate across all programs, not the target program's rate. That
        // overestimate causes the OS-thread pacer to emit 2-3× too fast
        // during the first second of every file loop, flooding the wire_tx
        // channel with excess packets that never drain (input rate equals
        // output rate after the cumulative estimator converges, so the
        // per-loop surplus accumulates indefinitely). Fix: filter the head
        // to the target program before scanning so the bitrate matches the
        // post-filter byte rate the wire emitter will actually pace.
        let mut filter = super::ts_program_filter::TsProgramFilter::new(pn);
        let mut filtered = Vec::with_capacity(head.len());
        let mut scratch = Vec::with_capacity(TS_PACKET);
        let mut pos = 0usize;
        while pos + TS_PACKET <= head.len() {
            if head[pos] == SYNC_BYTE {
                scratch.clear();
                filter.filter_into(&head[pos..pos + TS_PACKET], &mut scratch);
                filtered.extend_from_slice(&scratch);
                pos += stride;
            } else {
                pos += 1;
            }
        }
        let filtered_br = scan_head_bitrate(&filtered, TS_PACKET);
        tracing::info!(
            "media-player head bitrate: raw={} bps, filtered(prog {})={} bps, filtered_bytes={}/{}",
            head_bitrate_raw.unwrap_or(0),
            pn,
            filtered_br.unwrap_or(0),
            filtered.len(),
            head.len(),
        );
        filtered_br
    } else {
        head_bitrate_raw
    };
    // Phase 5 transport: estimate the TS file's playback duration for the
    // progress head from its total size and the head-probed *whole-mux* rate
    // (not the per-program filtered one — the file plays for its full wall
    // duration regardless of program down-selection). VBR makes this
    // approximate; it's a progress hint, not a seek index. `None`/0 leaves the
    // duration unknown → the UI shows an indeterminate "live" head.
    if let (Some(total_bps), Ok(meta)) = (head_bitrate_raw, tokio::fs::metadata(path).await)
        && total_bps > 0 && meta.len() > 0 {
            let dur_ms = (meta.len() as u128 * 8 * 1000 / total_bps as u128) as u64;
            session
                .media_stats
                .current_source_duration_ms
                .store(dur_ms, Ordering::Relaxed);
        }
    // Video ES, first PCR and first random-access point, for the loop
    // anchor's video term (7b) and the file-start gate.
    let head_info = scan_ts_head(&head, stride, program_number);
    drop(head);
    // Where each audio PID's last whole access unit ends (see
    // `scan_ts_tail`): applied by file offset as the packets are read.
    let tail_trims = read_tail_trims(&mut file, stride, &head_info).await;
    for t in &tail_trims {
        tracing::debug!(
            "media-player: {}: PID 0x{:04X} ends on an access unit cut short — its end leaves from file offset {}",
            path.display(),
            t.pid,
            t.cut_at
        );
    }
    file.seek(std::io::SeekFrom::Start(0))
        .await
        .with_context(|| format!("rewind {} after head probe", path.display()))?;
    let mut reader = BufReader::new(file);
    // File offset of the next byte the reader hands out.
    let mut file_pos: u64 = 0;

    let trailer_len = stride - TS_PACKET;
    let mut trailer_buf = [0u8; MAX_TS_TRAILER];

    let mut bundle = BytesMut::with_capacity(session.bundle_size);
    let mut packet = [0u8; TS_PACKET];

    // ── OS-thread pacer (CLOCK_TAI + clock_nanosleep on SCHED_FIFO) ──
    //
    // History: a per-bundle `tokio::time::sleep_until(target)` (~1.07 ms
    // bundle period at 5 Mbps) was unreliable below ~1 ms — slip of 100s
    // of µs per sleep accumulated through PCR re-anchors to -19 000 ppm
    // drift over 4 min on Sky Witness 1080i25 (2026-05-11). A previous
    // "skip short sleeps and burst" attempt overflowed wire_emit's UDP-
    // side mpsc with 5-8 % drops and 1 s of latency.
    //
    // The fix mirrors `engine::wire_emit`: a dedicated SCHED_FIFO std
    // thread sleeps on absolute CLOCK_TAI deadlines via
    // `clock_nanosleep(TIMER_ABSTIME)`. Absolute targets mean per-sleep
    // slip does not accumulate — each bundle fires within ~50 µs of its
    // computed deadline regardless of the previous bundle's actual fire
    // time. Pacing math lives on the thread (single `iter_start` anchor
    // for the file; bitrate refined from cumulative inter-PCR observations
    // sent across a control channel), so the async producer never re-
    // anchors against its own scheduler latency.
    // Priority: operator override > previous loop's converged rate >
    // head scan > default fallback. The carried rate eliminates the
    // 50-second convergence transient that otherwise overshoots on every
    // loop restart and accumulates wire_tx excess.
    //
    // The carried rate is scoped to a loop of *this exact source* — see
    // `SpliceContinuity::carried_bitrate_for`. `SpliceContinuity` persists
    // for the whole playlist, so a bare read of `last_converged_bitrate_bps`
    // would leak the previous (possibly very different) file's rate across
    // a playlist transition, starting the new file's pacer at the wrong
    // rate right at the boundary (issue #68).
    let source_id = path.file_name().and_then(|n| n.to_str()).unwrap_or("?");
    let carried = session.cont.carried_bitrate_for(source_id);
    let pacer_initial_bitrate = paced_bitrate_bps
        .or(carried)
        .or(head_bitrate)
        .unwrap_or(DEFAULT_FALLBACK_BITRATE_BPS);
    tracing::info!(
        "media-player pacer rate selection: carried={:?}, head={:?}, chosen={} bps",
        carried, head_bitrate, pacer_initial_bitrate,
    );
    let (pacer_tx, pacer_rx) =
        std::sync::mpsc::sync_channel::<PacerMsg>(PACER_QUEUE_CAP);
    let broadcast_for_pacer = session.per_input_tx.clone();
    let cancel_for_pacer = session.cancel.clone();
    let media_stats_for_pacer = session.media_stats.clone();
    let pacer_thread_name = format!("media-pacer-{source_id}");
    let pacer_thread = std::thread::Builder::new()
        .name(pacer_thread_name.clone())
        .spawn(move || {
            run_paced_emitter(
                pacer_thread_name,
                pacer_rx,
                broadcast_for_pacer,
                pacer_initial_bitrate,
                cancel_for_pacer,
                media_stats_for_pacer,
            );
        })
        .with_context(|| "spawn media-player pacer thread")?;

    // Windowed bitrate observation. A 2-second sliding window tracks
    // the instantaneous PCR-implied rate, re-anchoring every 2 seconds
    // so VBR content doesn't bias the estimate (the old cumulative
    // estimator measured from file-start, producing a running average
    // that overshot the instantaneous rate during the low-bitrate second
    // half of VBR files and caused the wire_tx channel to fill).
    let mut window_pcr_27mhz: Option<u64> = None;
    let mut window_byte_pos: u64 = 0;
    let mut current_bitrate_bps: u64 = pacer_initial_bitrate;
    // ── PCR-anchored emission deadlines (TS) ───────────────────────────
    // The byte-rate mode alone paces from an *estimated* rate. On VBR
    // content that estimate is wrong by construction, and an overestimate
    // makes the pacer emit faster than real time. Worse, the converged
    // rate is carried into the next loop (`carried_bitrate_for`), so on a
    // looping file the overshoot compounds every iteration.
    //
    // Hardware-diagnosed on bilby-pi (rk3568) with a VBR 6.6-10 Mbps
    // source: frame loss ran away (4 -> 1413 over 2 min) with 62
    // `send_packet` failures as the flood overran the RKMPP task queue
    // (kernel `force_dequeue`), which then tripped a permanent HW->CPU
    // demote. Pinning `paced_bitrate_bps` fixed it (62 -> 4 failures,
    // loss flat) — which is what identified the rate as the variable.
    //
    // Fix: anchor each bundle's absolute deadline on the PCR timeline the
    // source already carries, re-anchoring on every PCR. The estimated
    // rate is then only used to interpolate *within* one PCR interval, so
    // an overestimate can run ahead by at most that interval instead of
    // compounding without bound. This is the same deadline mode the MP4
    // path uses (`PacerMsg::target_ns`), including its
    // `MIN_BUNDLE_SPACING_NS` clamp, and that path has never exhibited
    // this failure.
    let mut pcr_span_27mhz: u64 = 0;
    let mut pacer_epoch_ns: Option<u64> = None;
    let mut last_pcr_target_ns: Option<u64> = None;
    let mut last_anchor_pcr_27mhz: Option<u64> = None;
    let mut bytes_since_pcr: u64 = 0;
    // Rollback lever for the whole PCR-anchored scheme, matching the
    // operator-control lever `input_media_player::controller` already
    // carries. The failure modes this mode can have are asset- AND
    // host-dependent (a spliced asset; a stalling disk, a clock step), which
    // is exactly the class that shows up on one customer node and nowhere in
    // the lab — and the only other remedy is rolling the whole release back,
    // which also takes away the black-panel fix this exists to deliver.
    // Hence two layers: the per-input field here, falling back to
    // `tuning.media_player_pcr_deadlines` node-wide.
    let pcr_deadlines_enabled = session.pcr_deadlines;
    let mut bytes_emitted: u64 = 0;
    // Source bytes the transcoder buffered without emitting yet. Credited to
    // the next emitted message so the pacer's content clock stays conserved
    // even though the transcoder emits fewer messages than source bundles.
    let mut pending_src_bytes: u64 = 0;
    // MPTS guard: lock onto the first PCR-bearing PID for every
    // pacing/anchoring computation. An MPTS file has one independent
    // 27 MHz clock per program; mixing PCRs from multiple PIDs into a
    // single anchor produces apparent multi-second discontinuities at
    // every PID switch and collapses the bitrate estimator (observed
    // values from PIDs whose clocks are offset by seconds blow well past
    // the 100 kbps–10 Gbps sanity bounds or oscillate the estimate
    // catastrophically). Mirrors `engine::wire_emit`'s `anchor_pid`
    // behaviour at the egress. `None` until the first PCR is seen;
    // every PCR-carrying packet on any other PID is then transparent
    // to the bitrate / splice-offset / max-PCR trackers (its PCR bytes
    // still pass through `rewrite_pcr_in_place` since `splice_offset_27m`
    // is a flat shift applied uniformly).
    let mut anchor_pcr_pid: Option<u16> = None;
    // Optional MPTS → SPTS down-select. Pre-allocated 188-byte scratch so
    // the per-packet path stays allocation-free (the filter writes 0 or
    // 188 bytes per input packet).
    let mut program_filter = program_number.map(super::ts_program_filter::TsProgramFilter::new);
    let mut filter_scratch: Vec<u8> = Vec::with_capacity(TS_PACKET);

    // ── Smooth-splice state ─────────────────────────────────────────────
    // The first PCR we encounter anchors the per-file splice offset:
    //   offset_27m = (target_first_output_pts × 300) − first_input_pcr
    // which is then applied to every PCR, PTS, and DTS we emit so the
    // wire timeline continues smoothly from the previous file. Pacing
    // math still uses the *raw* PCR deltas (wall-clock relative to the
    // file's own PCR baseline) — adding a constant offset preserves
    // those deltas, so pacing and rewriting are independent.
    //
    // Packets ahead of the first PCR are HELD (7a) rather than streamed
    // with the file's raw timestamps: at every loop a video PES sitting
    // ahead of the first PCR (Sky: packet 14 vs 23) used to reach the wire
    // ~20 550 s off the live timeline and trip a DI downstream. Once the
    // PCR arrives they go through the same rewrite path, in order.
    //
    // We track the highest emitted PTS on the **audio** PIDs (preferred)
    // and fall back to the highest emitted PTS across all PIDs when no
    // audio PID has been observed yet. Anchoring `close_file` on the
    // audio high-water-mark keeps the next loop's first audio PES
    // tightly adjacent to the previous loop's last audio sample —
    // critical because real broadcast captures end with last video PES
    // PTS ~1 s past the last audio PES PTS (mux buffering), and
    // anchoring on the overall max-PTS would shove the next file's
    // first PCR forward by that ~1 s delta, leaving an audible per-loop
    // gap on receivers. Anchoring on last-PCR is documented broken on
    // Sky Witness 1080i25 — see memory
    // `project_splice_di1_pcr_anchor_known_broken.md`.
    let mut target_pts_90k = session.cont.next_target_output_pts_90k;
    // Video term (7b): the next file's first kept video DTS must land past
    // the previous file's last one. The audio / PCR anchor alone put it
    // −51 ms behind on Sky (video leads the PCR by more at a file's end
    // than at its start). Only applied when the head showed both the first
    // PCR and the random-access point the gate will open on; otherwise the
    // gate plus the transcoder's monotonic admission cover it.
    if let (Some((last_dts, step)), Some((_, first_pcr)), Some(rap_dts)) = (
        session.cont.last_video_dts,
        head_info.first_pcr,
        head_info.first_rap_dts_90k,
    ) {
        let lead = pts_diff_90k(rap_dts, first_pcr / 300);
        let need = (last_dts as i64 + step as i64 - lead).rem_euclid(1 << 33) as u64;
        let raise = pts_diff_90k(need, target_pts_90k);
        if raise > 0 && raise < 10 * 90_000 {
            tracing::debug!(
                "media-player: loop target raised {} ms so video DTS stays monotonic across the splice",
                raise / 90
            );
            target_pts_90k = need;
        }
    }
    // Every other audio / video PID and every other PCR PID keeps moving
    // forward as well — the other programs of an MPTS played whole, whose
    // own ends and starts the anchor's terms know nothing of. The offset is
    // one flat shift, so the smallest one that moves each of them past its
    // last output timestamp (by 30 ms for audio, a frame for video, 1 ms
    // for a PCR) is the largest of what each asks for. Anchored on another
    // program alone, a program whose audio ran longer than the anchor's
    // overlapped itself at every loop, and one that ran shorter waited out
    // the difference in silence.
    if let Some((_, first_pcr)) = head_info.first_pcr {
        let base = (first_pcr / 300) as i128;
        let es = session.cont.ts_last_es.iter().filter_map(|(pid, last, step)| {
            let first = head_info.first_es.iter().find(|(p, _)| p == pid)?.1;
            Some((*last as i128 + *step as i128 - first as i128, *pid))
        });
        let pcrs = session.cont.ts_last_other_pcrs.iter().filter_map(|(pid, last)| {
            let first = head_info.first_pcrs.iter().find(|(p, _)| p == pid)?.1;
            Some(((*last / 300) as i128 + 90 - (first / 300) as i128, *pid))
        });
        for (d, pid) in es.chain(pcrs).collect::<Vec<_>>() {
            let need = (base + d).rem_euclid(1 << 33) as u64;
            let raise = pts_diff_90k(need, target_pts_90k);
            if raise > 0 && raise < 10 * 90_000 {
                tracing::debug!(
                    "media-player: loop target raised {} ms so PID 0x{pid:04X} stays monotonic",
                    raise / 90
                );
                target_pts_90k = need;
            }
        }
    }
    // Whole audio frames across the splice (see `whole_audio_frames`).
    let delta = splice_whole_frames(session.cont, &head_info, target_pts_90k);
    if delta > 0 {
        tracing::debug!(
            "media-player: loop target raised {:.1} ms so the audio gap across the splice is whole frames",
            delta as f64 / 90.0
        );
        target_pts_90k = (target_pts_90k + delta) & 0x1_FFFF_FFFF;
    }
    let mut splice = TsFileSplice::new(target_pts_90k, head_info.video);
    splice.gate_es_heads(&head_info.es_pids);
    // Packets held until the first anchor PCR (7a) and replayed through the
    // offset path once it arrives. The hold covers 100 ms — the longest
    // MPEG-TS lets a PCR go unrepeated, so the most any legal file can put
    // ahead of its first — of the fastest file the player paces
    // (`paced_bitrate_bps` tops out at 200 Mbps): 13 298 packets, 2.5 MB.
    // At 4096 it held 99 ms of a 62 Mbps UHD file with 100 ms PCR spacing,
    // and the ES past it — the file's opening IDR — was dropped at every
    // loop: the gate then waited a GOP for the next random-access point
    // while the loop's video term had reserved a slot for the IDR it never
    // sent. A file that runs a second of one PID's PES time without a PCR
    // carries none (MPEG-TS never allows it): that ends the hold at once,
    // its held ES are dropped and the rest streams unshifted, as it always
    // did. Only a file past the hold that is not such a file — its first
    // PCR more than 100 ms of 200 Mbps in — drops its ES from there to that
    // PCR (the raw timestamps are what 7a keeps off the wire).
    const HOLD_MAX_PACKETS: usize = (200_000_000 / 8 / 10usize).div_ceil(TS_PACKET);
    let mut held: Vec<[u8; TS_PACKET]> = Vec::new();
    let mut hold_overflowed = false;
    let mut pcr_less = false;
    let mut pre_pcr = PrePcrClock::default();
    let mut ready: Vec<[u8; TS_PACKET]> = Vec::with_capacity(16);
    // The TS carry from a previous TS file (3d), and this file's last
    // anchor PCR deadline for the next one.
    let carried = session.cont.ts_last_pcr;
    let carried_others = session.cont.ts_last_other_pcrs.clone();

    'packets: loop {
        if session.cancel.is_cancelled() {
            break;
        }

        match reader.read_exact(&mut packet).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => {
                return Err(anyhow::Error::from(e)
                    .context(format!("read {}", path.display())));
            }
        }
        let mut packet_at = file_pos;
        file_pos += TS_PACKET as u64;

        if packet[0] != SYNC_BYTE {
            // Best-effort resync — scan one byte at a time until 0x47 is the
            // 0th byte of a complete 188-byte slot. Bail after 1 MiB so a
            // malformed file doesn't burn CPU forever.
            let Some(skipped) = resync_to_sync_byte(&mut reader, &mut packet).await? else {
                break;
            };
            packet_at = file_pos + skipped;
            file_pos = packet_at + TS_PACKET as u64;
        }

        // Discard the per-packet trailer for non-188 strides. 192-byte M2TS
        // technically prefixes a 4-byte timestamp; for our wire-output use
        // (we just need the 188-byte TS body and don't propagate the BDAV
        // arrival timestamp) we treat it as a trailer to avoid an extra
        // realignment step. 204-byte DVB packets carry 16 bytes of RS
        // parity which the wire output never reproduces. Both cases just
        // need to be skipped.
        if trailer_len > 0 {
            match reader.read_exact(&mut trailer_buf[..trailer_len]).await {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => {
                    return Err(anyhow::Error::from(e)
                        .context(format!("trailer read {}", path.display())));
                }
            }
            file_pos += trailer_len as u64;
        }

        // An audio PID's end past its last whole access unit stays home.
        if !tail_trims.is_empty() && !apply_tail_trims(&mut packet, packet_at, &tail_trims) {
            continue;
        }

        // MPTS → SPTS down-select runs first so other-program packets are
        // dropped before pacing / CC rewriting / PCR rewriting touch them.
        // The filter emits exactly one of: 0 bytes (drop), 188 bytes (keep
        // unchanged), or 188 bytes (PAT → synthetic single-program PAT).
        if let Some(ref mut filter) = program_filter {
            filter_scratch.clear();
            filter.filter_into(&packet, &mut filter_scratch);
            if filter_scratch.is_empty() {
                continue;
            }
            // The filter is byte-level; for a single-input packet it never
            // emits more than one output packet, so this slice copy stays
            // bounded at TS_PACKET bytes.
            packet.copy_from_slice(&filter_scratch[..TS_PACKET]);
        }

        // Read the raw PCR (pre-rewrite) for pacing and offset anchoring.
        // Filter to the anchor PCR PID so MPTS files (multiple independent
        // 27 MHz clocks, one per program) anchor consistently — the first
        // PCR-bearing packet's PID becomes the anchor and PCRs from other
        // PIDs are ignored for pacing/anchoring. (Their bytes still pass
        // through `rewrite_pcr_in_place` with the constant splice offset
        // because that's a flat shift applied uniformly to every PCR.)
        let raw_pcr_any = extract_pcr_27mhz(&packet);
        let pcr_pid_early = ((packet[1] as u16 & 0x1F) << 8) | packet[2] as u16;
        if raw_pcr_any.is_some() && anchor_pcr_pid.is_none() {
            anchor_pcr_pid = Some(pcr_pid_early);
        }
        let raw_pcr = if anchor_pcr_pid == Some(pcr_pid_early) {
            raw_pcr_any
        } else {
            None
        };

        // An ES packet ahead of the first PCR, past the hold (see above).
        let mut drop_current = false;
        if splice.splice_offset_27m.is_none() {
            match raw_pcr {
                None if pcr_less => {}
                None if hold_overflowed => {
                    // Until the first PCR: the PSI goes on, the ES does not
                    // (its raw timestamps are what 7a keeps off the wire) —
                    // unless the file turns out to carry no PCR at all.
                    let pid = ((packet[1] as u16 & 0x1F) << 8) | packet[2] as u16;
                    let psi = pid <= 0x1F || pid == 0x1FFF || splice.pat_pmt_pids.contains(&pid);
                    if !psi {
                        if pre_pcr.observe(&packet) < PRE_PCR_GIVE_UP_90K {
                            continue 'packets;
                        }
                        pcr_less = true;
                        tracing::warn!(
                            "media-player: no PCR in the first second of {} — the file carries \
                             none; the rest streams unshifted",
                            path.display()
                        );
                    }
                }
                None => {
                    let advance = pre_pcr.observe(&packet);
                    if held.len() < HOLD_MAX_PACKETS && advance < PRE_PCR_GIVE_UP_90K {
                        held.push(packet);
                        continue 'packets;
                    }
                    // No PCR this far in: keep the PSI, drop the held ES
                    // (their raw timestamps are what 7a keeps off the
                    // wire). The ES after them is dropped too until the
                    // first PCR, which still anchors the offset below —
                    // unless the file already shows it has none.
                    hold_overflowed = true;
                    pcr_less = advance >= PRE_PCR_GIVE_UP_90K;
                    if pcr_less {
                        tracing::warn!(
                            "media-player: no PCR in the first second of {} — dropped the \
                             elementary-stream packets held so far; the file carries none, the \
                             rest streams unshifted",
                            path.display()
                        );
                    } else {
                        tracing::warn!(
                            "media-player: no PCR in the first {HOLD_MAX_PACKETS} packets of {} \
                             (100 ms at 200 Mbps; MPEG-TS allows 100 ms between PCRs) — dropping \
                             its elementary-stream packets until the first PCR",
                            path.display()
                        );
                    }
                    let psi_pids = held_psi_pids(&held);
                    for p in std::mem::take(&mut held) {
                        let pid = ((p[1] as u16 & 0x1F) << 8) | p[2] as u16;
                        if pid <= 0x1F || pid == 0x1FFF || psi_pids.contains(&pid) {
                            splice.push(p, anchor_pcr_pid, session.cont, &mut ready);
                        }
                    }
                    let pid = pcr_pid_early;
                    drop_current = !pcr_less
                        && !(pid <= 0x1F || pid == 0x1FFF || splice.pat_pmt_pids.contains(&pid));
                }
                Some(pcr) => {
                    // The file's first anchor PCR: fix the splice offset.
                    let splice_offset = (target_pts_90k as i128 * 300 - pcr as i128) as i64;
                    splice.splice_offset_27m = Some(splice_offset);
                    // 3d: continue the previous TS file's wall timeline.
                    if pcr_deadlines_enabled
                        && let Some((deadline, out_pcr, pid)) = carried
                        && Some(pid) == anchor_pcr_pid
                    {
                        let now = crate::engine::wire_emit::monotonic_now_ns();
                        if let Some((epoch, fillers)) =
                            ts_loop_carry(deadline, out_pcr, target_pts_90k * 300, now)
                        {
                            if epoch == now {
                                tracing::info!(
                                    "media-player: file open overran the {} ms PCR gap — \
                                     starting the next file now",
                                    pts_diff_90k(target_pts_90k, out_pcr / 300) / 90
                                );
                            }
                            pacer_epoch_ns = Some(epoch);
                            // Every other program's PCR PID (an MPTS played
                            // whole) gets fillers across the same gap, on its
                            // own clock (see `splice_fillers`); without them
                            // 770_H program 4030 went the whole splice with
                            // no PCR.
                            let gap_ns = epoch.saturating_sub(deadline);
                            let others: Vec<(u16, u64, u64)> = carried_others
                                .iter()
                                .filter_map(|(p, last)| {
                                    let raw = head_info.first_pcrs.iter().find(|(q, _)| q == p)?.1;
                                    let first = (raw as i128 + splice_offset as i128)
                                        .rem_euclid(crate::engine::ts_parse::PCR_MODULUS_27MHZ as i128)
                                        as u64;
                                    Some((*p, *last, first))
                                })
                                .collect();
                            // PCRs across the gap (TR 101 290 PCR_RR),
                            // already in output values: CC only. Each group
                            // goes out as full 1316-byte datagrams — the PCRs
                            // then null packets — because the UDP / RTP / SRT
                            // outputs re-chunk to 7 packets per datagram and
                            // would hold a lone 188-byte packet until the next
                            // file's data arrived (the loop diag saw every
                            // filler bunched 62 ms late).
                            for (at, pcrs) in
                                splice_fillers(pid, &fillers, deadline, gap_ns, &others, now)
                            {
                                let mut data = BytesMut::with_capacity(7 * TS_PACKET);
                                // A PAT / PMT owed across the splice rides
                                // the filler that is due when it is.
                                for mut p in session.cont.psi.due(at) {
                                    rewrite_cc(&mut p, session.cont);
                                    data.extend_from_slice(&p);
                                }
                                for (fpid, v) in pcrs {
                                    let mut p =
                                        crate::engine::ts_parse::pcr_only_packet(fpid, 0, v, false);
                                    rewrite_cc(&mut p, session.cont);
                                    data.extend_from_slice(&p);
                                }
                                while !data.len().is_multiple_of(7 * TS_PACKET) {
                                    data.extend_from_slice(&TS_NULL_PACKET);
                                }
                                let data = data.freeze();
                                if !emit_to_pacer(
                                    data,
                                    session,
                                    &pacer_tx,
                                    current_bitrate_bps,
                                    &mut pending_src_bytes,
                                    Some(at),
                                )
                                .await
                                {
                                    break 'packets;
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Some(pcr) = raw_pcr {
            // Windowed bitrate estimation. The window re-anchors every
            // 5 seconds of PCR-time so the estimate tracks VBR rate
            // changes within the file instead of biasing toward the
            // front-loaded I-frame data. The wire emitter paces at the
            // instantaneous PCR rate — the pacer must match it, not the
            // file-long average. Window of 2 s is long enough to smooth
            // per-PCR-pair noise (~0.4 % at 188 B / 50 KB granularity)
            // while short enough to track a 25 fps GOP structure (1-2
            // seconds per I-frame cycle).
            const WINDOW_27MHZ: u64 = 27_000_000 * 2; // 2 seconds
            const MIN_SPAN_27MHZ: u64 = 27_000_000;   // 1 second
            let pcr_byte_pos = bytes_emitted + bundle.len() as u64;
            match window_pcr_27mhz {
                None => {
                    window_pcr_27mhz = Some(pcr);
                    window_byte_pos = pcr_byte_pos;
                }
                Some(anchor_pcr) => {
                    let pcr_delta = pcr.wrapping_sub(anchor_pcr);
                    let bytes_delta = pcr_byte_pos.saturating_sub(window_byte_pos);
                    // Discontinuity (backward or > 60 s forward): reset.
                    if pcr_delta > 27_000_000 * 60 || (pcr_delta as i64) < 0 || bytes_delta == 0 {
                        window_pcr_27mhz = Some(pcr);
                        window_byte_pos = pcr_byte_pos;
                    } else if pcr_delta >= MIN_SPAN_27MHZ {
                        let pcr_us = pcr_delta / 27;
                        let observed_bps =
                            bytes_delta.saturating_mul(8 * 1_000_000) / pcr_us;
                        if (100_000..=10_000_000_000).contains(&observed_bps) {
                            let prev = current_bitrate_bps;
                            current_bitrate_bps = observed_bps;
                            tracing::debug!(
                                "media-player windowed bitrate: {} -> {} bps (span={} ms, bytes={})",
                                prev, observed_bps, pcr_us / 1000, bytes_delta,
                            );
                        }
                        // Re-anchor when the window exceeds 5 seconds
                        // so the next estimate reflects recent content.
                        if pcr_delta >= WINDOW_27MHZ {
                            window_pcr_27mhz = Some(pcr);
                            window_byte_pos = pcr_byte_pos;
                        }
                    }
                }
            }

            // Re-anchor the emission deadline on this PCR. Only the anchor
            // PID participates: an MPTS carries one independent 27 MHz
            // clock per program, and mixing them would step the deadline
            // by the inter-program skew (often seconds) at every PID
            // switch — the same trap the bitrate estimator guards against.
            if pcr_deadlines_enabled && anchor_pcr_pid == Some(pcr_pid_early) {
                last_pcr_target_ns = Some(pcr_deadline_ns(
                    pcr,
                    last_anchor_pcr_27mhz,
                    &mut pcr_span_27mhz,
                    &mut pacer_epoch_ns,
                    crate::engine::wire_emit::monotonic_now_ns(),
                ));
                last_anchor_pcr_27mhz = Some(pcr);
                bytes_since_pcr = 0;
            }
        }

        // Across a splice, a PAT / PMT owed by now goes out ahead of this
        // packet, in its bundle (see `PsiRepeat`).
        if session.cont.psi.guarding()
            && let Some(at) =
                ts_bundle_deadline(last_pcr_target_ns, bytes_since_pcr, current_bitrate_bps)
        {
            for mut p in session.cont.psi.due(at) {
                rewrite_cc(&mut p, session.cont);
                bundle.extend_from_slice(&p);
            }
        }
        // Held packets first (in order), then this one — all through the
        // same splice path: file-start video gate, CC, PCR / PES offset,
        // high-water marks, DI.
        for p in held.drain(..) {
            splice.push(p, anchor_pcr_pid, session.cont, &mut ready);
        }
        if !drop_current {
            splice.push(packet, anchor_pcr_pid, session.cont, &mut ready);
        }

        for p in ready.drain(..) {
            let pid = ((p[1] as u16 & 0x1F) << 8) | p[2] as u16;
            if session.cont.psi.wants(pid) {
                let at = ts_bundle_deadline(last_pcr_target_ns, bytes_since_pcr, current_bitrate_bps);
                session.cont.psi.observe(&p, at);
            }
            bundle.extend_from_slice(&p);
            if bundle.len() >= session.bundle_size {
                // Credit the exact bytes about to leave (== session.bundle_size at
                // this threshold, since appends are whole 188-byte packets) so the
                // windowed bitrate estimator stays correct for any datagram size.
                let blen = bundle.len() as u64;
                let target_ns = ts_bundle_deadline(
                    last_pcr_target_ns,
                    bytes_since_pcr,
                    current_bitrate_bps,
                );
                bytes_since_pcr = bytes_since_pcr.saturating_add(blen);
                bytes_emitted = bytes_emitted.saturating_add(blen);
                let data = std::mem::replace(
                    &mut bundle,
                    BytesMut::with_capacity(session.bundle_size),
                )
                .freeze();
                if !emit_to_pacer(
                    data,
                    session,
                    &pacer_tx,
                    current_bitrate_bps,
                    &mut pending_src_bytes,
                    target_ns,
                )
                .await
                {
                    break 'packets;
                }
            }
        }
    }

    // A file that ended before its first PCR: whatever PSI it held still
    // goes out (its ES would carry raw timestamps).
    if splice.splice_offset_27m.is_none() && !held.is_empty() {
        let psi_pids = held_psi_pids(&held);
        for p in std::mem::take(&mut held) {
            let pid = ((p[1] as u16 & 0x1F) << 8) | p[2] as u16;
            if pid <= 0x1F || pid == 0x1FFF || psi_pids.contains(&pid) {
                splice.push(p, anchor_pcr_pid, session.cont, &mut ready);
            }
        }
        for p in ready.drain(..) {
            bundle.extend_from_slice(&p);
        }
    }

    // Flush the trailing partial bundle so we don't lose the file's tail.
    if !bundle.is_empty() {
        let data = std::mem::replace(
            &mut bundle,
            BytesMut::with_capacity(session.bundle_size),
        )
        .freeze();
        let _ = emit_to_pacer(
            data,
            session,
            &pacer_tx,
            current_bitrate_bps,
            &mut pending_src_bytes,
            ts_bundle_deadline(last_pcr_target_ns, bytes_since_pcr, current_bitrate_bps),
        )
        .await;
    }

    // Carry the converged cumulative rate to the next loop of *this same
    // source* so the pacer starts at the known-good rate instead of the
    // head-scan estimate (see `carried_bitrate_for`/issue #68 above).
    session.cont.set_converged_bitrate(source_id, current_bitrate_bps);

    // Tear down the OS-thread pacer: dropping the sender lets the thread's
    // `recv_timeout` poll see `Disconnected` on its next iteration (within
    // 50 ms). Join from a blocking-friendly context so this thread isn't
    // pinned on a tokio worker while the pacer drains its remaining queue.
    drop(pacer_tx);
    let _ = tokio::task::spawn_blocking(move || pacer_thread.join()).await;

    // Hand off the splice anchor to `SpliceContinuity`.
    //
    // The anchor must satisfy two properties:
    //
    // 1. The next loop's first audio PES PTS should be tightly adjacent
    //    to this loop's last audio PTS — anchoring on
    //    `max_emitted_audio_pts_90k` keeps the audio gap to ~200 ms
    //    instead of ~1 s on real broadcast captures.
    // 2. The next loop's first PCR must be ≥ this loop's last PCR.
    //    Otherwise the output PCR sequence has a small backward jump at
    //    every loop boundary — typically ~60 ms on captures where video
    //    PES PTS ~1 s past audio PES PTS (mux look-ahead). That jump is
    //    below the rewriter's 500 ms discontinuity threshold so it
    //    slips through, and the wire pacer cumulatively falls behind
    //    wallclock at ~1000 ppm.
    //
    // We satisfy both by taking `max(audio_max, pcr_max)` (each falling
    // back as needed). On real broadcast captures with the video-mux-
    // ahead-of-audio shape `pcr_max > audio_max` so `pcr_max` wins,
    // costing an extra ~90 ms of audio gap per loop in exchange for
    // eliminating the 60 ms PCR drift. On synthetic / ffmpeg-generated
    // tracks where audio and video end together `audio_max ≈ pcr_max`
    // so behaviour is unchanged. The next file adds its own video term
    // (see `target_pts_90k` above) once it knows where its video starts.
    let anchor_pts = splice.loop_anchor_pts_90k();

    // 3d: the last anchor PCR's deadline and output value, so the next TS
    // file starts `PCR gap` after it on the wall clock. Only when this file
    // was paced on its PCR (byte-rate mode keeps its own per-file epoch).
    let ts_carry = match (
        pcr_deadlines_enabled,
        last_pcr_target_ns,
        last_anchor_pcr_27mhz,
        splice.splice_offset_27m,
        anchor_pcr_pid,
    ) {
        (true, Some(deadline), Some(raw), Some(off), Some(pid)) => Some((
            deadline,
            (raw as i128 + off as i128).rem_euclid(crate::engine::ts_parse::PCR_MODULUS_27MHZ as i128)
                as u64,
            pid,
        )),
        _ => None,
    };
    let video_carry = splice
        .max_video_dts_90k
        .map(|d| (d, splice.video_dts_step_90k.unwrap_or(3_600)));
    // The step each ES needs past its last timestamp (see `EsLast::carry`).
    let es_carry = splice.es_last.iter().map(|e| (e.pid, e.max, e.carry())).collect();
    session.cont.close_ts_file(
        anchor_pts,
        ts_carry,
        video_carry,
        std::mem::take(&mut splice.other_pcrs),
        es_carry,
        std::mem::take(&mut splice.audio_au),
    );
    Ok(())
}

/// A null packet (PID 0x1FFF, payload only, CC 0 — receivers ignore both).
const TS_NULL_PACKET: [u8; TS_PACKET] = {
    let mut p = [0xFFu8; TS_PACKET];
    p[0] = SYNC_BYTE;
    p[1] = 0x1F;
    p[3] = 0x10;
    p
};

/// PMT PIDs named by any PAT among `held` — with PIDs ≤ 0x1F and null,
/// what survives when held packets are dropped for want of a PCR.
fn held_psi_pids(held: &[[u8; TS_PACKET]]) -> HashSet<u16> {
    held.iter()
        .filter(|p| p[1] & 0x40 != 0 && ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == 0)
        .flat_map(|p| crate::engine::ts_parse::parse_pat_programs(p))
        .map(|(_, pmt)| pmt)
        .collect()
}

/// PES time a TS file may run without a PCR before it is taken to carry
/// none (MPEG-TS requires one every 100 ms): 1 s.
const PRE_PCR_GIVE_UP_90K: u64 = 90_000;

/// How far each PID's PES timestamps (DTS, else PTS) have advanced since its
/// first in the file — the evidence, before any PCR, of how much stream time
/// has gone by.
#[derive(Default)]
struct PrePcrClock {
    first: Vec<(u16, u64)>,
}

impl PrePcrClock {
    /// The advance of this packet's PID since its first timestamp (0 for a
    /// packet that starts no PES, or a step back).
    fn observe(&mut self, pkt: &[u8; TS_PACKET]) -> u64 {
        if pkt[1] & 0x40 == 0 {
            return 0;
        }
        let Some(ts) = crate::engine::ts_parse::extract_pes_dts(pkt)
            .or_else(|| crate::engine::ts_parse::extract_pes_pts(pkt))
        else {
            return 0;
        };
        let pid = ((pkt[1] as u16 & 0x1F) << 8) | pkt[2] as u16;
        match self.first.iter().find(|(p, _)| *p == pid) {
            Some((_, first)) => pts_diff_90k(ts, *first).max(0) as u64,
            None => {
                self.first.push((pid, ts));
                0
            }
        }
    }
}

/// Steps between PES starts an audio PID remembers for its carry across a
/// splice (see [`EsLast::carry`]).
const AUDIO_PES_STEPS_KEPT: usize = 8;

/// Longest step between an audio PID's PES starts that is taken as one PES
/// (90 kHz): 700 ms, the longest MPEG-TS lets a PTS go unrepeated. A muxer
/// packs audio PES far past a video frame's 100 ms: ffmpeg's mpegtsenc fills
/// one to 2930 bytes or half its 0.7 s mux delay (350 ms) — ~183 ms of
/// AAC-LC at 128 kbps, 104 ms of MP2 at 192 kbps — and broadcast muxers put
/// seven AAC frames (149 ms) in one. A longer step is a gap in the file.
const AUDIO_PES_STEP_MAX_90K: i64 = 63_000;

/// One audio / video PID of a TS file (not the gated video): its highest and
/// last output timestamp (DTS for video) and the steps between its PES
/// starts — what the next file's first timestamp on it must move past.
struct EsLast {
    pid: u16,
    video: bool,
    max: u64,
    last: u64,
    /// Video: the last step within 5–100 ms (a frame). Audio: the last
    /// [`AUDIO_PES_STEPS_KEPT`] steps within 5 ms –
    /// [`AUDIO_PES_STEP_MAX_90K`].
    steps: std::collections::VecDeque<u64>,
}

impl EsLast {
    fn new(pid: u16, video: bool, ts: u64) -> Self {
        let keep = if video { 1 } else { AUDIO_PES_STEPS_KEPT };
        Self { pid, video, max: ts, last: ts, steps: std::collections::VecDeque::with_capacity(keep) }
    }

    /// The next PES start on this PID, at output timestamp `ts`.
    fn observe(&mut self, ts: u64) {
        let step = pts_diff_90k(ts, self.last);
        let (longest, keep) =
            if self.video { (9_000, 1) } else { (AUDIO_PES_STEP_MAX_90K, AUDIO_PES_STEPS_KEPT) };
        if (450..=longest).contains(&step) {
            if self.steps.len() == keep {
                self.steps.pop_front();
            }
            self.steps.push_back(step as u64);
        }
        if pts_diff_90k(ts, self.max) > 0 {
            self.max = ts;
        }
        self.last = ts;
    }

    /// How far past [`Self::max`] the next file's first timestamp on this
    /// PID must land. Video: a frame (its last step, else 40 ms). Audio: the
    /// longest of its recent PES steps — the last PES plays about that long,
    /// and a muxer alternating two- and three-frame PES may end on the
    /// longer — or the 30 ms splice guard, whichever is longer. The guard
    /// alone put the next file's first PES inside the last one whenever a
    /// PES ran past 30 ms: AC-3 (32 ms), HE-AAC (42.7 / 46.4 ms), any muxer
    /// packing several frames per PES — overlapping AUs at every loop. Only
    /// the last step, it still overlapped a final PES longer than the one
    /// before it, and a PES past 100 ms (read as a video frame's bound)
    /// counted for nothing.
    ///
    /// An audio step more than twice the PID's (lower) median step is a
    /// hole in the audio — a dropout at a capture's end, an ad splice —
    /// not a PES, and never sets the carry: the splice offset is one shift
    /// for every program, so taking a 520 ms hole among 120 ms PES as "one
    /// PES" paused every program, the anchor's video included, for it at
    /// every loop. A muxer's own variation (two- and three-frame PES, 1.5x)
    /// stays inside the bound.
    fn carry(&self) -> u64 {
        if self.video {
            return self.steps.iter().copied().max().unwrap_or(3_600);
        }
        let mut sorted: Vec<u64> = self.steps.iter().copied().collect();
        sorted.sort_unstable();
        let Some(&median) = sorted.get(sorted.len().saturating_sub(1) / 2) else {
            return SPLICE_GUARD_TICKS_90K;
        };
        let longest = sorted.into_iter().filter(|s| *s <= 2 * median).max().unwrap_or(median);
        longest.max(SPLICE_GUARD_TICKS_90K)
    }
}

/// The later of two 33-bit timestamps — the one the other is behind,
/// modularly.
///
/// The splice's high-water marks were plain `>` / `max`: a timestamp just
/// under 2^33 beat every one after the wrap. A file's first-played copy
/// starts its timeline at 0 (its first PCR, the cold-start target), so any
/// PES it stamps before that PCR — the leading audio a muxer writes ahead of
/// its first PCR, held and replayed on the offset — lands just below 2^33.
/// That was the audio high-water mark for the whole file: the next loop's
/// target came out a few ms before 0 (the video and ES terms raise it only
/// by under 10 s), so every loop of a file longer than that restarted the
/// timeline near 0 — a backward step of the whole file on every PID, which
/// the ingress rewriter bridged with a DI while the new loop's leading PES,
/// held ahead of its first PCR, went out on the stale anchor ~60 s back
/// (vh1_h264_2997i.ts, every loop).
fn later_90k(a: u64, b: u64) -> u64 {
    if pts_diff_90k(a, b) > 0 { a } else { b }
}

/// Per-file state of the `play_ts_file` splice path: everything one packet
/// touches on its way out (file-start video gate → CC → PCR / PES offset →
/// high-water marks → DI). Held packets (7a) take the same path.
struct TsFileSplice {
    splice_offset_27m: Option<i64>,
    max_emitted_pts_90k: u64,
    max_emitted_audio_pts_90k: Option<u64>,
    /// Highest emitted PCR (90 kHz) on the anchor PID — `close_file`
    /// anchors the next loop's target ≥ it. Without this, real broadcast
    /// captures (whose video PES PTS ~1 s past the last AUDIO PES PTS at
    /// EOF, due to mux look-ahead) put the next loop's first PCR ~60 ms
    /// BEFORE the previous loop's last PCR — a backward PCR jump below the
    /// rewriter's 500 ms threshold, and the wire pacer falls behind at
    /// ~1000 ppm.
    max_emitted_pcr_90k: u64,
    /// Audio PIDs of the anchor PCR's program — the PMT whose PCR_PID is
    /// the anchor PID; the PAT's first program until that PMT is seen —
    /// rebuilt on every such PMT so version bumps that add / remove tracks
    /// are tracked. On an MPTS played whole the PAT's first program is not
    /// necessarily the anchor's: 770_H's first program (4010) runs 1.2 s
    /// ahead of the anchor PCR's (4070), and its audio high-water mark put
    /// every loop's target 1.27 s out — a 1.27 s gap in every program.
    pat_pmt_pids: Vec<u16>,
    /// PMT PIDs whose PMT has parsed this file ([`Self::psi_learned`]).
    learned_pmts: Vec<u16>,
    /// One section assembler per PMT PID: a PMT past ~180 bytes (an MPTS
    /// program with a dozen ES and their descriptors) spans packets, and
    /// read off one packet it named no PCR_PID and no ES at all.
    pmt_asms: Vec<(u16, crate::engine::ts_parse::SectionAssembler)>,
    audio_from_anchor: bool,
    audio_pids: HashSet<u16>,
    /// Last output PCR of every PCR PID but the anchor — carried to the
    /// next file for its filler PCRs.
    other_pcrs: Vec<(u16, u64)>,
    /// Every audio / video ES of every program (`true` = video), from all
    /// the PMTs, and per such PID but the gated video what the next file's
    /// first timestamp on it must move past ([`EsLast`]).
    es_kinds: Vec<(u16, bool)>,
    es_last: Vec<EsLast>,
    /// Every audio ES whose access units can be cut (from the PMTs), and
    /// each one's access-unit length `(samples, rate)` read off its first
    /// PES — carried to the next file for `whole_audio_frames`.
    audio_fmt: Vec<(u16, crate::engine::audio_au::AuFormat)>,
    audio_au: Vec<(u16, u32, u32)>,
    gate: VideoRapGate,
    /// Every other ES's leading continuation packets dropped
    /// ([`EsHeadGate`]).
    es_gate: EsHeadGate,
    /// Highest emitted video DTS (output domain) and the last DTS step —
    /// the next file's video term (7b).
    max_video_dts_90k: Option<u64>,
    video_dts_step_90k: Option<u64>,
    last_video_dts_90k: Option<u64>,
    gated: Vec<[u8; TS_PACKET]>,
    /// PIDs that already carried a packet this file — an in-stream PMT
    /// only starts the video gate on a PID nothing went out on yet (the
    /// head scan normally knows it from byte 0).
    seen_pids: Box<[bool; 8192]>,
}

impl TsFileSplice {
    fn new(target_pts_90k: u64, video: Option<(u16, u8)>) -> Self {
        Self {
            splice_offset_27m: None,
            max_emitted_pts_90k: target_pts_90k,
            max_emitted_audio_pts_90k: None,
            max_emitted_pcr_90k: target_pts_90k,
            pat_pmt_pids: Vec::new(),
            learned_pmts: Vec::new(),
            pmt_asms: Vec::new(),
            audio_from_anchor: false,
            audio_pids: HashSet::with_capacity(4),
            other_pcrs: Vec::new(),
            es_kinds: Vec::new(),
            es_last: Vec::new(),
            audio_fmt: Vec::new(),
            audio_au: Vec::new(),
            gate: VideoRapGate::new(video),
            es_gate: EsHeadGate::default(),
            max_video_dts_90k: None,
            video_dts_step_90k: None,
            last_video_dts_90k: None,
            gated: Vec::with_capacity(RAP_GATE_HOLD_MAX + 1),
            seen_pids: Box::new([false; 8192]),
        }
    }

    /// Gate the heads of the ES PIDs the file's head names
    /// ([`EsHeadGate`]), all but the video the [`VideoRapGate`] already
    /// gates.
    fn gate_es_heads(&mut self, pids: &[u16]) {
        for &pid in pids {
            if Some(pid) != self.gate.pid {
                self.es_gate.arm(pid, true);
            }
        }
    }

    /// Where the next file's timeline continues from (see the hand-off in
    /// `play_ts_file`): the later of the highest audio PTS and the highest
    /// anchor PCR — of every PES timestamp and that PCR with no audio.
    fn loop_anchor_pts_90k(&self) -> u64 {
        match self.max_emitted_audio_pts_90k {
            Some(a) => later_90k(a, self.max_emitted_pcr_90k),
            None => later_90k(self.max_emitted_pts_90k, self.max_emitted_pcr_90k),
        }
    }

    /// Run one packet through the splice path, appending what goes out.
    fn push(
        &mut self,
        packet: [u8; TS_PACKET],
        anchor_pcr_pid: Option<u16>,
        cont: &mut SpliceContinuity,
        out: &mut Vec<[u8; TS_PACKET]>,
    ) {
        // ── PAT/PMT inspection (audio PIDs for the splice anchor; the
        // video ES for the gate when the head did not show it) ──
        let pkt_pid = ((packet[1] as u16 & 0x1F) << 8) | packet[2] as u16;
        let pkt_pusi = (packet[1] & 0x40) != 0;
        // The tables in force: a PAT or PMT announcing the next one
        // (`current_next_indicator` 0) is not the program's.
        if pkt_pid == 0x0000 && pkt_pusi {
            let programs =
                crate::engine::ts_parse::pat_programs_in_force(&packet).unwrap_or_default();
            if !programs.is_empty() {
                self.pat_pmt_pids = programs.iter().map(|(_, p)| *p).collect();
                let pids = &self.pat_pmt_pids;
                self.pmt_asms.retain(|(p, _)| pids.contains(p));
                for p in pids {
                    if !self.pmt_asms.iter().any(|(q, _)| q == p) {
                        self.pmt_asms
                            .push((*p, crate::engine::ts_parse::SectionAssembler::new()));
                    }
                }
            }
        } else if let Some((_, asm)) = self.pmt_asms.iter_mut().find(|(p, _)| *p == pkt_pid) {
            // Every PMT that completes in this packet, reassembled across
            // packets and found among the other sections on its PID.
            let sections: Vec<Vec<u8>> = asm
                .push_packet(&packet)
                .filter(|sec| sec.first() == Some(&0x02))
                .filter(|sec| !crate::engine::ts_parse::announces_next(sec, 0))
                .map(<[u8]>::to_vec)
                .collect();
            for sec in &sections {
                if let Some(view) = crate::engine::ts_pmt_edit::parse_pmt(sec) {
                    self.learn_pmt(pkt_pid, &view, anchor_pcr_pid);
                }
            }
        }
        // Before the PSI is all known, any PID's head (see `EsHeadGate`).
        if !self.seen_pids[(pkt_pid & 0x1FFF) as usize]
            && pkt_pid > 0x1F
            && pkt_pid != 0x1FFF
            && Some(pkt_pid) != self.gate.pid
            && !self.pat_pmt_pids.contains(&pkt_pid)
            && !self.psi_learned()
        {
            self.es_gate.arm(pkt_pid, false);
        }
        let Some(packet) = self.es_gate.feed(packet) else {
            return;
        };
        self.seen_pids[(pkt_pid & 0x1FFF) as usize] = true;
        self.push_gated(packet, anchor_pcr_pid, cont, out);
    }

    /// What one PMT (on `pmt_pid`) tells the splice: the audio PIDs of the
    /// anchor PCR's program, every program's audio / video ES, and the video
    /// ES the gate opens on when the head did not show it.
    fn learn_pmt(
        &mut self,
        pmt_pid: u16,
        view: &crate::engine::ts_pmt_edit::PmtView<'_>,
        anchor_pcr_pid: Option<u16>,
    ) {
        let anchors = anchor_pcr_pid == Some(view.pcr_pid);
        let first = self.pat_pmt_pids.first() == Some(&pmt_pid);
        if anchors && !self.audio_from_anchor {
            // The first program's audio no longer counts.
            self.audio_from_anchor = true;
            self.max_emitted_audio_pts_90k = None;
        }
        if anchors || (first && !self.audio_from_anchor) {
            audio_pids_from_pmt_view(view, &mut self.audio_pids);
        }
        for (pid, video) in pmt_view_av_es(view) {
            if !self.es_kinds.iter().any(|(p, _)| *p == pid) {
                self.es_kinds.push((pid, video));
            }
        }

        for e in &view.es {
            if let Some(fmt) = au_format_of(e.stream_type, view.es_info(e))
                && !self.audio_fmt.iter().any(|(p, _)| *p == e.pid)
            {
                self.audio_fmt.push((e.pid, fmt));
            }
        }
        // The head did not show the video ES: gate it from here only if
        // none of it has gone out yet — gating a GOP already under way
        // would drop pictures and fix nothing. Only the anchor's
        // program's video (the only one on an SPTS).
        if (anchors || self.pat_pmt_pids.len() == 1)
            && let Some(e) = view.es.iter().find(|e| rap_gated_stream_type(e.stream_type))
            && !self.seen_pids[(e.pid & 0x1FFF) as usize]
        {
            self.gate.set_video(e.pid, e.stream_type);
        }
        // Every other ES the head did not show: its head is gated from here
        // only if nothing of it has gone out yet, as the video's.
        for e in &view.es {
            if !self.seen_pids[(e.pid & 0x1FFF) as usize] && Some(e.pid) != self.gate.pid {
                self.es_gate.arm(e.pid, true);
            }
        }
        if !self.learned_pmts.contains(&pmt_pid) {
            self.learned_pmts.push(pmt_pid);
        }
    }

    /// Whether every program the PAT names has shown its PMT.
    fn psi_learned(&self) -> bool {
        !self.pat_pmt_pids.is_empty() && self.pat_pmt_pids.iter().all(|p| self.learned_pmts.contains(p))
    }

    /// The gate and everything after it (see [`Self::push`]).
    fn push_gated(
        &mut self,
        mut packet: [u8; TS_PACKET],
        anchor_pcr_pid: Option<u16>,
        cont: &mut SpliceContinuity,
        out: &mut Vec<[u8; TS_PACKET]>,
    ) {
        let mut gated = std::mem::take(&mut self.gated);
        gated.clear();
        self.gate.feed(packet, &mut gated);
        for p in gated.iter_mut() {
            packet = *p;
            let pid = ((packet[1] as u16 & 0x1F) << 8) | packet[2] as u16;
            // ── Smooth-splice rewriters (in place, no allocation) ──
            rewrite_cc(&mut packet, cont);
            if let Some(off_27m) = self.splice_offset_27m {
                rewrite_pcr_in_place(&mut packet, off_27m);
                // MPTS guard: only track the PCR high-water mark on the
                // anchor PCR PID — other programs' clocks are not
                // comparable.
                if let Some(out_pcr_27m) = extract_pcr_27mhz(&packet) {
                    if anchor_pcr_pid == Some(pid) {
                        let out_pcr_90k = (out_pcr_27m / 300) & 0x1_FFFF_FFFF;
                        self.max_emitted_pcr_90k = later_90k(out_pcr_90k, self.max_emitted_pcr_90k);
                    } else {
                        match self.other_pcrs.iter_mut().find(|(p, _)| *p == pid) {
                            Some(e) => e.1 = out_pcr_27m,
                            None => self.other_pcrs.push((pid, out_pcr_27m)),
                        }
                    }
                }
                let off_90k = off_27m / 300;
                // Track the high-water-mark emitted PTS overall *and* on
                // audio PIDs separately. `close_file` prefers the audio
                // high-water mark — see `SpliceContinuity::close_file`.
                if let Some(new_pts) = rewrite_pes_timestamps_in_place(&mut packet, off_90k) {
                    // An audio PID's access-unit length, off its first PES
                    // whose payload opens on a frame header.
                    if let Some(&(_, fmt)) = self.audio_fmt.iter().find(|(p, _)| *p == pid)
                        && !self.audio_au.iter().any(|(p, _, _)| *p == pid)
                        && let Some(es) = crate::engine::ts_parse::pes_payload_offset(&packet)
                        && let crate::engine::audio_au::Head::Valid(h) =
                            crate::engine::audio_au::parse_header(fmt, &packet[es..])
                        && h.samples > 0
                        && h.sample_rate > 0
                    {
                        self.audio_au.push((pid, h.samples, h.sample_rate));
                    }
                    self.max_emitted_pts_90k = later_90k(new_pts, self.max_emitted_pts_90k);
                    if self.audio_pids.contains(&pid) {
                        self.max_emitted_audio_pts_90k = Some(
                            self.max_emitted_audio_pts_90k.map_or(new_pts, |m| later_90k(new_pts, m)),
                        );
                    }
                    if Some(pid) != self.gate.pid
                        && let Some(&(_, video)) = self.es_kinds.iter().find(|(p, _)| *p == pid)
                    {
                        let ts = if video {
                            crate::engine::ts_parse::extract_pes_dts(&packet).unwrap_or(new_pts)
                        } else {
                            new_pts
                        };
                        match self.es_last.iter_mut().find(|e| e.pid == pid) {
                            Some(e) => e.observe(ts),
                            None => self.es_last.push(EsLast::new(pid, video, ts)),
                        }
                    }
                    if Some(pid) == self.gate.pid {
                        let dts = crate::engine::ts_parse::extract_pes_dts(&packet).unwrap_or(new_pts);
                        if let Some(prev) = self.last_video_dts_90k {
                            let step = pts_diff_90k(dts, prev);
                            if (450..=9_000).contains(&step) {
                                self.video_dts_step_90k = Some(step as u64);
                            }
                        }
                        self.last_video_dts_90k = Some(dts);
                        if self.max_video_dts_90k.is_none_or(|m| pts_diff_90k(dts, m) > 0) {
                            self.max_video_dts_90k = Some(dts);
                        }
                    }
                }
            }
            if cont.pending_discontinuity && try_set_discontinuity_indicator(&mut packet) {
                cont.pending_discontinuity = false;
            }
            out.push(packet);
        }
        self.gated = gated;
    }
}

/// Every audio (`false`) and video (`true`) ES of a PMT.
fn pmt_view_av_es(view: &crate::engine::ts_pmt_edit::PmtView<'_>) -> Vec<(u16, bool)> {
    view.es
        .iter()
        .filter_map(|e| {
            if rap_gated_stream_type(e.stream_type) {
                Some((e.pid, true))
            } else if es_carries_audio(e.stream_type, view.es_info(e)) {
                Some((e.pid, false))
            } else {
                None
            }
        })
        .collect()
}

/// The audio PIDs of a PMT (see [`es_carries_audio`]), replacing `out`.
fn audio_pids_from_pmt_view(view: &crate::engine::ts_pmt_edit::PmtView<'_>, out: &mut HashSet<u16>) {
    out.clear();
    out.extend(
        view.es
            .iter()
            .filter(|e| es_carries_audio(e.stream_type, view.es_info(e)))
            .map(|e| e.pid),
    );
}

// ── TS file start at a video random-access point (defect 7b) ──────────────
//
// A broadcast capture starts mid-GOP (Sky: 27 B/P fields, then SPS + I at
// PES 27, open GOP). Played from byte 0 — at flow start, at every loop and
// at every transition — those fields decode against the previous loop's
// references (garbage in passthrough, out-of-order decoder output in a
// transcode) and the open-GOP leading pictures step the video DTS back.
// `VideoRapGate` drops them in-stream: every PES on the video PID until the
// first random-access point, then the leading pictures that follow it in
// decode order with a PTS before it. A dropped packet that carries a PCR or
// DI is kept adaptation-field-only (Sky carries 3 220 of its 3 362 PCRs in
// video payload packets); `rewrite_cc` gives it the previous payload CC.

/// Give up on finding a random-access point after this much video
/// (presentation time since the file's first video PES) and pass the rest.
const RAP_GATE_GIVE_UP_90K: u64 = 3 * 90_000;
/// …or after this many video PES, whichever comes first (a stream without
/// usable timestamps).
const RAP_GATE_GIVE_UP_PES: u32 = 400;
/// Packets a PES may occupy while its random-access status is undecided
/// (a long SEI ahead of the SPS) before it is judged not to be one.
const RAP_GATE_HOLD_MAX: usize = 16;

/// Video stream types the gate can classify: MPEG-1 / 2, H.264, HEVC.
fn rap_gated_stream_type(st: u8) -> bool {
    matches!(st, 0x01 | 0x02 | 0x1B | 0x24)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RapVerdict {
    Rap,
    NotRap,
    Undecided,
}

/// Whether the access unit starting at `es` (the ES bytes after a PES
/// header, possibly spanning packets) is a random-access point: an H.264
/// SPS or IDR slice, an HEVC VPS / SPS or IRAP slice, an MPEG-1/2 sequence
/// header. A coded slice / picture that comes first says it is not.
pub(super) fn classify_rap(stream_type: u8, es: &[u8]) -> RapVerdict {
    let mut i = 0;
    while i + 3 < es.len() {
        if es[i] != 0 || es[i + 1] != 0 || es[i + 2] != 1 {
            i += 1;
            continue;
        }
        let b = es[i + 3];
        let verdict = match stream_type {
            0x1B => match b & 0x1F {
                5 | 7 => Some(RapVerdict::Rap),
                1..=4 => Some(RapVerdict::NotRap),
                _ => None,
            },
            0x24 => match (b >> 1) & 0x3F {
                16..=21 | 32 | 33 => Some(RapVerdict::Rap),
                0..=15 => Some(RapVerdict::NotRap),
                _ => None,
            },
            0x01 | 0x02 => match b {
                0xB3 => Some(RapVerdict::Rap),
                0x00 => Some(RapVerdict::NotRap),
                _ => None,
            },
            _ => Some(RapVerdict::Rap),
        };
        if let Some(v) = verdict {
            return v;
        }
        i += 3;
    }
    RapVerdict::Undecided
}

/// `(pts, dts, es_offset, random_access_indicator)` of the PES starting in
/// `pkt` (90 kHz; `dts` = `pts` when the PES carries none).
fn pes_start_info(pkt: &[u8; TS_PACKET]) -> Option<(u64, u64, usize, bool)> {
    let pts = crate::engine::ts_parse::extract_pes_pts(pkt)?;
    let dts = crate::engine::ts_parse::extract_pes_dts(pkt).unwrap_or(pts);
    let es = crate::engine::ts_parse::pes_payload_offset(pkt).unwrap_or(TS_PACKET);
    let af = (pkt[3] >> 4) & 0x02 != 0 && pkt[4] > 0;
    let rai = af && pkt[5] & 0x40 != 0;
    Some((pts, dts, es, rai))
}

/// Signed `a − b` in the 33-bit PTS space.
fn pts_diff_90k(a: u64, b: u64) -> i64 {
    const M: u64 = 1 << 33;
    let d = (a % M + M - b % M) % M;
    if d > M / 2 { d as i64 - M as i64 } else { d as i64 }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RapGateState {
    /// Dropping video PES until a random-access point.
    Searching,
    /// After the RAP (PTS): dropping leading pictures presented before it.
    Leading(u64),
    /// Passing everything.
    Done,
}

/// The file-start video gate. See the section comment above.
pub(super) struct VideoRapGate {
    pid: Option<u16>,
    stream_type: u8,
    state: RapGateState,
    /// The current PES is being dropped.
    dropping: bool,
    /// The current PES is undecided; its packets wait in `hold`.
    holding: bool,
    hold: Vec<[u8; TS_PACKET]>,
    /// ES bytes of the undecided PES so far.
    scan: Vec<u8>,
    first_pts: Option<u64>,
    pes_seen: u32,
    /// DTS of the random-access point the gate opened on.
    pub(super) rap_dts_90k: Option<u64>,
    /// PES dropped (for the one log line when the gate opens).
    dropped_pes: u32,
    /// Log when the gate opens (not for the head scan's dry run).
    log: bool,
}

impl VideoRapGate {
    pub(super) fn new(video: Option<(u16, u8)>) -> Self {
        let mut g = Self {
            pid: None,
            stream_type: 0,
            state: RapGateState::Done,
            dropping: false,
            holding: false,
            hold: Vec::new(),
            scan: Vec::new(),
            first_pts: None,
            pes_seen: 0,
            rap_dts_90k: None,
            dropped_pes: 0,
            log: true,
        };
        if let Some((pid, st)) = video {
            g.set_video(pid, st);
        }
        g
    }

    /// Learn the video ES (from the in-stream PMT when the head had none).
    /// The search starts *dropping*: a file cut mid-PES opens with
    /// continuation packets, and passed on they would be appended to the
    /// previous file's truncated last PES at the splice.
    pub(super) fn set_video(&mut self, pid: u16, stream_type: u8) {
        if self.pid.is_some() || !rap_gated_stream_type(stream_type) {
            return;
        }
        self.pid = Some(pid);
        self.stream_type = stream_type;
        self.state = RapGateState::Searching;
        self.dropping = true;
    }

    /// Drop a packet — unless it carries a PCR or DI, which leaves
    /// adaptation-field-only.
    fn drop_packet(mut pkt: [u8; TS_PACKET], out: &mut Vec<[u8; TS_PACKET]>) {
        let keep = crate::engine::ts_parse::extract_pcr(&pkt).is_some()
            || crate::engine::ts_parse::ts_discontinuity_indicator(&pkt);
        if keep && crate::engine::ts_parse::strip_to_af_only(&mut pkt) {
            out.push(pkt);
        }
    }

    fn open_on(&mut self, pts: u64, dts: u64) {
        self.state = RapGateState::Leading(pts);
        self.rap_dts_90k = Some(dts);
        self.dropping = false;
        if self.dropped_pes > 0 && self.log {
            tracing::info!(
                "media-player: file starts at a video random-access point — dropped {} leading \
                 video PES (open GOP / mid-GOP start)",
                self.dropped_pes
            );
        }
    }

    /// Settle the undecided PES held so far.
    fn resolve(&mut self, rap: bool, out: &mut Vec<[u8; TS_PACKET]>) {
        self.holding = false;
        let held = std::mem::take(&mut self.hold);
        if rap {
            if let Some((pts, dts, _, _)) = held.first().and_then(pes_start_info) {
                self.open_on(pts, dts);
            }
            out.extend_from_slice(&held);
        } else {
            self.dropping = true;
            self.dropped_pes += 1;
            for p in held {
                Self::drop_packet(p, out);
            }
        }
    }

    /// Run one packet through the gate, appending what goes out to `out`.
    pub(super) fn feed(&mut self, pkt: [u8; TS_PACKET], out: &mut Vec<[u8; TS_PACKET]>) {
        let pid = ((pkt[1] as u16 & 0x1F) << 8) | pkt[2] as u16;
        if self.state == RapGateState::Done || Some(pid) != self.pid {
            out.push(pkt);
            return;
        }
        let pusi = pkt[1] & 0x40 != 0;
        if pusi && let Some((pts, dts, es, rai)) = pes_start_info(&pkt) {
            if self.holding {
                self.resolve(false, out);
            }
            let first = *self.first_pts.get_or_insert(pts);
            self.pes_seen += 1;
            match self.state {
                RapGateState::Searching => {
                    let span = pts_diff_90k(pts, first);
                    if span > RAP_GATE_GIVE_UP_90K as i64 || self.pes_seen > RAP_GATE_GIVE_UP_PES {
                        if self.log {
                            tracing::warn!(
                                "media-player: no video random-access point in the first {} video PES \
                                 — passing the file's video through from here",
                                self.pes_seen
                            );
                        }
                        self.state = RapGateState::Done;
                        out.push(pkt);
                        return;
                    }
                    let verdict = if rai {
                        RapVerdict::Rap
                    } else {
                        self.scan.clear();
                        self.scan.extend_from_slice(&pkt[es.min(TS_PACKET)..]);
                        classify_rap(self.stream_type, &self.scan)
                    };
                    match verdict {
                        RapVerdict::Rap => {
                            self.open_on(pts, dts);
                            out.push(pkt);
                        }
                        RapVerdict::NotRap => {
                            self.dropping = true;
                            self.dropped_pes += 1;
                            Self::drop_packet(pkt, out);
                        }
                        RapVerdict::Undecided => {
                            self.holding = true;
                            self.hold.push(pkt);
                        }
                    }
                }
                RapGateState::Leading(rap_pts) => {
                    if pts_diff_90k(dts, rap_pts) >= 0 {
                        // Decode time has reached the RAP's presentation:
                        // nothing after this can be a leading picture.
                        self.state = RapGateState::Done;
                        out.push(pkt);
                    } else if pts_diff_90k(pts, rap_pts) < 0 {
                        self.dropping = true;
                        Self::drop_packet(pkt, out);
                    } else {
                        self.dropping = false;
                        out.push(pkt);
                    }
                }
                RapGateState::Done => out.push(pkt),
            }
            return;
        }
        if self.holding {
            self.hold.push(pkt);
            let off = crate::engine::ts_parse::ts_payload_offset(&pkt).min(TS_PACKET);
            self.scan.extend_from_slice(&pkt[off..]);
            match classify_rap(self.stream_type, &self.scan) {
                RapVerdict::Rap => self.resolve(true, out),
                RapVerdict::NotRap => self.resolve(false, out),
                RapVerdict::Undecided if self.hold.len() >= RAP_GATE_HOLD_MAX => self.resolve(false, out),
                RapVerdict::Undecided => {}
            }
            return;
        }
        if self.dropping {
            Self::drop_packet(pkt, out);
        } else {
            out.push(pkt);
        }
    }
}

/// Most payload packets [`EsHeadGate`] drops on one PID before it takes
/// that PID for one that never starts a PES or section (none ever does
/// legally) and passes it from there.
const ES_HEAD_GATE_GIVE_UP_PACKETS: u32 = 1_024;

/// Drops the continuation packets a file cut mid-PES opens with on every ES
/// but the video (whose [`VideoRapGate`] does the same, and more): payload
/// packets of a PID before its first PES start (`PUSI`). Their PES header is
/// not in the file, so nothing can use them — and passed on at a loop or a
/// playlist splice they were appended to the previous file's truncated last
/// PES: the PES length it declared said bytes were still owed, the
/// continuity counter ran on (`rewrite_cc`), so every decoder took them for
/// that access unit's tail. A capture whose last E-AC-3 frame on a PID is
/// 349 of its 512 bytes, and whose first packets on it continue another
/// frame, decoded a 14 ms burst of up to full scale at every loop on every
/// output that re-encodes that track. Dropped here, the next file's first
/// PES starts with its own header inside the frame the truncated one
/// claims, which the shared framer (`audio_au::AuCutter`) takes as a frame
/// cut short upstream and discards. A packet carrying a PCR or a DI leaves
/// adaptation-field-only, as the video gate's do.
///
/// The PIDs gated are the ES the PMTs name — those the head scan saw from
/// byte 0, the rest as the in-stream PMTs name them if nothing of them has
/// gone out yet — and, until every program the PAT names has shown its PMT,
/// every other PID on its first packet (PSI and null aside): an MPTS whose
/// first PAT lies past the head scan (tnt-paris-uhf-24.ts, 1.5 MB in) had
/// every ES PID out before its PMT named it, so nothing was gated and the
/// leading continuation still joined the truncated frame at every loop.
#[derive(Debug, Default)]
struct EsHeadGate {
    /// PIDs still waiting for their first PES start, with the payload
    /// packets each has dropped and whether a PMT names it.
    waiting: Vec<(u16, u32, bool)>,
    /// PIDs whose head is settled for this file.
    settled: Vec<u16>,
}

impl EsHeadGate {
    /// Gate `pid`'s head, unless it is gated or settled already. `named`: a
    /// PMT names it as an ES.
    fn arm(&mut self, pid: u16, named: bool) {
        if self.settled.contains(&pid) {
            return;
        }
        match self.waiting.iter_mut().find(|(p, _, _)| *p == pid) {
            Some(w) => w.2 |= named,
            None => self.waiting.push((pid, 0, named)),
        }
    }

    /// Run one packet through the gate: `None` when it is dropped.
    fn feed(&mut self, mut pkt: [u8; TS_PACKET]) -> Option<[u8; TS_PACKET]> {
        if self.waiting.is_empty() {
            return Some(pkt);
        }
        let pid = ((pkt[1] as u16 & 0x1F) << 8) | pkt[2] as u16;
        let Some(i) = self.waiting.iter().position(|(p, _, _)| *p == pid) else {
            return Some(pkt);
        };
        if pkt[1] & 0x40 != 0 || !crate::engine::ts_parse::ts_has_payload(&pkt) {
            if pkt[1] & 0x40 != 0 {
                self.waiting.swap_remove(i);
                self.settled.push(pid);
            }
            return Some(pkt);
        }
        let (_, dropped, named) = &mut self.waiting[i];
        *dropped += 1;
        if *dropped > ES_HEAD_GATE_GIVE_UP_PACKETS {
            // A PID no PMT names that never starts a unit (a data-piping
            // stream) is no fault of the file's.
            if *named {
                tracing::warn!(
                    "media-player: PID 0x{pid:04X} started no PES in its first \
                     {ES_HEAD_GATE_GIVE_UP_PACKETS} packets — passing it through from here"
                );
            } else {
                tracing::debug!(
                    "media-player: PID 0x{pid:04X} started no unit in its first \
                     {ES_HEAD_GATE_GIVE_UP_PACKETS} packets — passing it through from here"
                );
            }
            self.waiting.swap_remove(i);
            self.settled.push(pid);
            return Some(pkt);
        }
        if *dropped == 1 {
            tracing::debug!("media-player: dropping the leading continuation packets of PID 0x{pid:04X}");
        }
        let keep = crate::engine::ts_parse::extract_pcr(&pkt).is_some()
            || crate::engine::ts_parse::ts_discontinuity_indicator(&pkt);
        (keep && crate::engine::ts_parse::strip_to_af_only(&mut pkt)).then_some(pkt)
    }
}

/// What the file head says before streaming starts: the video ES of the
/// anchor PCR's program, the first PCR (the anchor-PID rule: the first
/// PCR-bearing packet), the DTS of the random-access point the gate will
/// open on, and the first PCR of every PCR PID (an MPTS played whole: the
/// other programs' filler PCRs across a splice stop short of them).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct TsHeadInfo {
    pub(super) video: Option<(u16, u8)>,
    pub(super) first_pcr: Option<(u16, u64)>,
    pub(super) first_rap_dts_90k: Option<u64>,
    pub(super) first_pcrs: Vec<(u16, u64)>,
    /// First PES timestamp (DTS, else PTS) of every PID in the head.
    pub(super) first_es: Vec<(u16, u64)>,
    /// Every audio ES whose first access unit the head shows: its duration,
    /// `(PID, samples, sample rate)`.
    pub(super) audio_au: Vec<(u16, u32, u32)>,
    /// Every ES PID the head's PMTs name, for [`EsHeadGate`].
    pub(super) es_pids: Vec<u16>,
    /// Every audio ES the head's PMTs name, with its access-unit framing
    /// when the shared cutter frames it — what [`scan_ts_tail`] judges a
    /// file's end by when its tail carries no PMT.
    pub(super) audio_es: Vec<(u16, Option<crate::engine::audio_au::AuFormat>)>,
}

/// The access-unit framing of an audio ES (a DVB `0x06` one by its
/// descriptors), or `None`.
fn au_format_of(stream_type: u8, es_info: &[u8]) -> Option<crate::engine::audio_au::AuFormat> {
    use crate::engine::ts_parse::PrivateEsAudioKind;
    let st = match stream_type {
        0x06 => match crate::engine::ts_parse::descriptor_audio_kind(es_info)? {
            PrivateEsAudioKind::Ac3 => 0x81,
            PrivateEsAudioKind::Eac3 => 0x87,
            _ => return None,
        },
        st => st,
    };
    crate::engine::audio_au::AuFormat::for_stream_type(st)
}

/// How far to move a loop's splice target so each audio PID's step across
/// the splice — its last PES's PTS to the next file's first — is a whole
/// number of its access units, and so is the gap that leaves after the
/// last PES's frames: `gaps` are `(step, access-unit duration)` in 90 kHz
/// ticks (the duration may be fractional: 1024 samples at 44.1 kHz). The
/// move is the smallest that makes the most of them whole, always under one
/// access unit; `0` when none can be.
///
/// A gap that is not whole access units turns a re-encoder's frame grid
/// against the source's at every loop: each re-encoded frame leaves when
/// the source frame holding its last sample arrives, and that wait moves by
/// the gap's remainder. MP2 → MP2 on Spain (a 244 ms gap, 192 samples over
/// ten frames) stepped the output's arrival-minus-media by −18 to −22 ms at
/// each loop — Gate 2 4b; Sky AAC by −8 ms. A whole number of source frames
/// keeps the source's grid where it was, so nothing turns.
pub(super) fn whole_audio_frames(gaps: &[(i64, f64)]) -> u64 {
    let fits = |gap: f64, au: f64| {
        let r = gap.rem_euclid(au);
        r < 1.0 || au - r < 1.0
    };
    let mut best: (usize, u64) = (0, 0);
    for &(gap, au) in gaps {
        if au.is_nan() || au < 1.0 || gap < 0 {
            continue;
        }
        let r = (gap as f64).rem_euclid(au);
        let delta = if r < 1.0 || au - r < 1.0 { 0 } else { (au - r).ceil() as u64 };
        let n = gaps
            .iter()
            .filter(|&&(g, a)| g >= 0 && a >= 1.0 && fits((g as u64 + delta) as f64, a))
            .count();
        if n > best.0 || (n == best.0 && n > 0 && delta < best.1) {
            best = (n, delta);
        }
    }
    best.1
}

/// The move of a loop's splice `target` (90 kHz) that makes each audio PID's
/// step across it whole access units ([`whole_audio_frames`]): each PID's
/// last PES start in the previous file (`cont.ts_last_es`), its first in
/// this file's head (`head.first_es`, against the head's first PCR), and its
/// access-unit length — as the previous file played it
/// (`cont.ts_last_audio_au`), else off this file's head. The previous file
/// is the one that knows it: a broadcast MPTS's first PAT can lie past the
/// head (Spain's, 368 ms in, at 915 KB), and with no PMT the head knows no
/// audio at all.
pub(super) fn splice_whole_frames(cont: &SpliceContinuity, head: &TsHeadInfo, target: u64) -> u64 {
    let Some((_, first_pcr)) = head.first_pcr else {
        return 0;
    };
    let base = (first_pcr / 300) as i128;
    let gaps: Vec<(i64, f64)> = cont
        .ts_last_es
        .iter()
        .filter_map(|(pid, last, _)| {
            let &(_, samples, rate) =
                cont.ts_last_audio_au.iter().chain(head.audio_au.iter()).find(|(p, _, _)| p == pid)?;
            let first = head.first_es.iter().find(|(p, _)| p == pid)?.1;
            // Where the file's first PES would land right on the last
            // one's start: the step between the two must be whole frames.
            let on_last = (base + *last as i128 - first as i128).rem_euclid(1 << 33) as u64;
            let step = pts_diff_90k(target, on_last);
            (0..10 * 90_000).contains(&step).then_some((step, samples as f64 * 90_000.0 / rate as f64))
        })
        .collect();
    whole_audio_frames(&gaps)
}

/// Scan the (program-filtered) head for [`TsHeadInfo`]. Two passes: the
/// PMTs first, then the gate from byte 0, so it judges the same PES the
/// in-stream gate will. The video is the anchor PCR's program's — the PMT
/// whose PCR_PID carries the first PCR — else the PAT's first program's:
/// on an MPTS played whole those differ (770_H: 4010 first, 4070 anchor),
/// and a video term taken from another program's DTS against the anchor's
/// PCR is off by the programs' clock skew.
pub(super) fn scan_ts_head(head: &[u8], stride: usize, program: Option<u16>) -> TsHeadInfo {
    let packets = || {
        let mut filter = program.map(super::ts_program_filter::TsProgramFilter::new);
        let mut scratch = Vec::with_capacity(TS_PACKET);
        let mut pos = 0usize;
        std::iter::from_fn(move || {
            while pos + TS_PACKET <= head.len() {
                if head[pos] != SYNC_BYTE {
                    pos += 1;
                    continue;
                }
                let mut pkt = [0u8; TS_PACKET];
                pkt.copy_from_slice(&head[pos..pos + TS_PACKET]);
                pos += stride.max(TS_PACKET);
                if let Some(f) = filter.as_mut() {
                    scratch.clear();
                    f.filter_into(&pkt, &mut scratch);
                    if scratch.len() < TS_PACKET {
                        continue;
                    }
                    pkt.copy_from_slice(&scratch[..TS_PACKET]);
                }
                return Some(pkt);
            }
            None
        })
    };
    let mut info = TsHeadInfo::default();
    let mut pmt_pids: Vec<u16> = Vec::new();
    let mut asms: Vec<(u16, crate::engine::ts_parse::SectionAssembler)> = Vec::new();
    // (PMT PID, PCR_PID, video ES) of each program whose PMT parsed.
    let mut programs: Vec<(u16, u16, Option<(u16, u8)>)> = Vec::new();
    // Every program's audio ES whose access units can be cut.
    let mut audio: Vec<(u16, crate::engine::audio_au::AuFormat)> = Vec::new();
    for pkt in packets() {
        let pid = ((pkt[1] as u16 & 0x1F) << 8) | pkt[2] as u16;
        if let Some(pcr) = crate::engine::ts_parse::extract_pcr(&pkt) {
            if info.first_pcr.is_none() {
                info.first_pcr = Some((pid, pcr));
            }
            if !info.first_pcrs.iter().any(|(p, _)| *p == pid) {
                info.first_pcrs.push((pid, pcr));
            }
        }
        if pkt[1] & 0x40 != 0
            && !info.first_es.iter().any(|(p, _)| *p == pid)
            && let Some(ts) = crate::engine::ts_parse::extract_pes_dts(&pkt)
                .or_else(|| crate::engine::ts_parse::extract_pes_pts(&pkt))
        {
            info.first_es.push((pid, ts));
        }
        // The tables in force: a PAT or PMT announcing the next one
        // (`current_next_indicator` 0) is not the program's.
        if pid == 0 && pkt[1] & 0x40 != 0 {
            if pmt_pids.is_empty()
                && let Some(pat) = crate::engine::ts_parse::pat_programs_in_force(&pkt)
            {
                pmt_pids = pat.iter().map(|(_, p)| *p).collect();
                asms = pmt_pids
                    .iter()
                    .map(|p| (*p, crate::engine::ts_parse::SectionAssembler::new()))
                    .collect();
            }
        } else if let Some((_, asm)) = asms.iter_mut().find(|(p, _)| *p == pid)
            && !programs.iter().any(|(p, _, _)| *p == pid)
        {
            for sec in asm.push_packet(&pkt) {
                if crate::engine::ts_parse::announces_next(sec, 0) {
                    continue;
                }
                if let Some(v) = crate::engine::ts_pmt_edit::parse_pmt(sec) {
                    let video = v
                        .es
                        .iter()
                        .find(|e| rap_gated_stream_type(e.stream_type))
                        .map(|e| (e.pid, e.stream_type));
                    programs.push((pid, v.pcr_pid, video));
                    for e in &v.es {
                        if !info.es_pids.contains(&e.pid) {
                            info.es_pids.push(e.pid);
                        }
                        if let Some(fmt) = au_format_of(e.stream_type, v.es_info(e))
                            && !audio.iter().any(|(p, _)| *p == e.pid)
                        {
                            audio.push((e.pid, fmt));
                        }
                        if es_is_audio(e.stream_type, v.es_info(e))
                            && !info.audio_es.iter().any(|(p, _)| *p == e.pid)
                        {
                            info.audio_es.push((e.pid, au_format_of(e.stream_type, v.es_info(e))));
                        }
                    }
                }
            }
        }
    }
    // Each audio ES's first access unit: its duration.
    if !audio.is_empty() {
        for pkt in packets() {
            let pid = ((pkt[1] as u16 & 0x1F) << 8) | pkt[2] as u16;
            let Some(&(_, fmt)) = audio.iter().find(|(p, _)| *p == pid) else {
                continue;
            };
            if pkt[1] & 0x40 == 0 || info.audio_au.iter().any(|(p, _, _)| *p == pid) {
                continue;
            }
            let Some(es) = crate::engine::ts_parse::pes_payload_offset(&pkt) else {
                continue;
            };
            if let crate::engine::audio_au::Head::Valid(h) =
                crate::engine::audio_au::parse_header(fmt, &pkt[es..])
                && h.samples > 0
                && h.sample_rate > 0
            {
                info.audio_au.push((pid, h.samples, h.sample_rate));
            }
        }
    }
    info.video = info
        .first_pcr
        .and_then(|(anchor, _)| programs.iter().find(|(_, pcr, _)| *pcr == anchor))
        .or_else(|| {
            let first = pmt_pids.first()?;
            programs.iter().find(|(p, _, _)| p == first)
        })
        .and_then(|(_, _, video)| *video);
    if info.video.is_some() {
        let mut gate = VideoRapGate::new(info.video);
        gate.log = false;
        let mut sink = Vec::new();
        for pkt in packets() {
            sink.clear();
            gate.feed(pkt, &mut sink);
            if gate.rap_dts_90k.is_some() || gate.state == RapGateState::Done {
                break;
            }
        }
        info.first_rap_dts_90k = gate.rap_dts_90k;
    }
    info
}

/// Whether a PMT entry is audio: the stream types the splice counts as
/// audio, and a DVB `0x06` whose descriptors name an audio codec — AC-4 and
/// DTS included, which the shared cutter does not frame.
fn es_is_audio(stream_type: u8, es_info: &[u8]) -> bool {
    es_carries_audio(stream_type, es_info)
        || (stream_type == 0x06 && crate::engine::ts_parse::descriptor_audio_kind(es_info).is_some())
}

/// How much of a TS file's end [`scan_ts_tail`] reads at each open: 4 MB,
/// half a second of a 64 Mbit/s service — room for the last two PES of
/// every audio PID of anything the player paces short of that with PES up
/// to 250 ms. A PID whose stream the walk cannot pick up in that much goes
/// out as it is.
const TAIL_SCAN_BYTES: u64 = 4 * 1024 * 1024;

/// [`scan_ts_tail`] on `file`'s last [`TAIL_SCAN_BYTES`]. A file that cannot
/// be read there is not judged.
async fn read_tail_trims(file: &mut tokio::fs::File, stride: usize, head: &TsHeadInfo) -> Vec<TailTrim> {
    let read = async {
        let len = file.metadata().await?.len();
        let from = len.saturating_sub(TAIL_SCAN_BYTES);
        file.seek(std::io::SeekFrom::Start(from)).await?;
        let mut tail = Vec::with_capacity((len - from) as usize);
        file.take(TAIL_SCAN_BYTES).read_to_end(&mut tail).await?;
        std::io::Result::Ok((from, tail))
    };
    match read.await {
        Ok((from, tail)) => scan_ts_tail(&tail, from, stride, &head.audio_es),
        Err(e) => {
            tracing::debug!("media-player: tail of the file not read ({e}) — its end goes out as it is");
            Vec::new()
        }
    }
}

/// How one audio PID's packets end a file on a whole access unit
/// ([`scan_ts_tail`]): from the packet at file offset `cut_at` on, nothing
/// of the PID's payload goes out but the first `keep` payload bytes of that
/// packet — what is left of a packet carrying a PCR or a DI goes out
/// adaptation-field-only — and the PES the cut falls in, when it keeps
/// some of its bytes and declares its length, declares what it keeps
/// (`pes_len`: its header's packet's file offset, the new
/// PES_packet_length).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TailTrim {
    pub(super) pid: u16,
    pub(super) cut_at: u64,
    pub(super) keep: usize,
    pub(super) pes_len: Option<(u64, u16)>,
}

/// Where each audio PID of a TS file stops being whole access units, from
/// its last [`TAIL_SCAN_BYTES`] (`tail`, read from file offset
/// `tail_start`, packets `stride` apart).
///
/// A capture cut at an arbitrary byte ends each audio PID with a PES its
/// file does not finish, and its last access unit with it. Played once that
/// is harmless; at a loop or a playlist splice the next file's audio comes
/// right after it on the same PID, CC running on, and the shared framer
/// (`audio_au::AuCutter`) can tell the access unit was cut short only when
/// the next file's first PES opens with a frame header of its own. One that
/// does not — ADTS straddling its PES, as NHK's 1seg services carry it,
/// whose next file opens mid-frame — had the truncated frame (176 of its
/// 246 bytes) completed with the next file's first 70 bytes, a frame of
/// garbage that every passthrough output forwarded and every re-encode
/// decoded (fdk `0x4002`) once per loop. And while the next file's leading
/// continuation packets went out too (see [`EsHeadGate`]), a cut E-AC-3
/// frame (349 of 512 bytes) was completed with them: a burst of up to full
/// scale at every loop on the RTMP and HLS re-encodes, and, on a TS
/// output's replacer, a frame whose PES timestamp arrived after the clock
/// fill had covered the loop's hole, so the whole fill was taken back from
/// the next loop's programme (~0.3 s lost, 650 ms of silence for a 320 ms
/// hole).
///
/// So the end is judged before the file plays: each audio PID's ES is
/// rebuilt from its PES in the tail (each PES's bytes up to the length it
/// declares; a PES whose header leaves its first packet, or a CC break,
/// starts it afresh) and walked frame by frame from a header whose
/// successor vouches for it (ADTS, LOAS, MPEG audio, AC-3 / E-AC-3 —
/// `audio_au::parse_header`); where a frame runs past the end, or a header
/// does, the PID is cut, an E-AC-3 time slot whole (from its independent
/// frame). A PID the cutter does not frame (AC-4, DTS) is cut at its last
/// PES when that PES does not reach the length it declares. A cut further
/// back than the PID's second-to-last PES is not made — the walk lost its
/// way. Since the tail is read ahead, nothing is held back on the way out:
/// every packet leaves when it did, less what the cut takes.
pub(super) fn scan_ts_tail(
    tail: &[u8],
    tail_start: u64,
    stride: usize,
    head_audio: &[(u16, Option<crate::engine::audio_au::AuFormat>)],
) -> Vec<TailTrim> {
    let stride = stride.max(TS_PACKET);
    // The packets' alignment: the first offset from which eight packets in
    // a row (or all there are) open with a sync byte.
    let Some(align) = (0..stride.min(tail.len())).find(|&o| {
        let n = (tail.len().saturating_sub(o) / stride).min(8);
        n > 0 && (0..n).all(|k| tail[o + k * stride] == SYNC_BYTE)
    }) else {
        return Vec::new();
    };
    let packets: Vec<(u64, &[u8])> = (align..tail.len())
        .step_by(stride)
        .take_while(|&o| o + TS_PACKET <= tail.len())
        .filter(|&o| tail[o] == SYNC_BYTE)
        .map(|o| (tail_start + o as u64, &tail[o..o + TS_PACKET]))
        .collect();
    let pid_of = |p: &[u8]| ((p[1] as u16 & 0x1F) << 8) | p[2] as u16;
    // The audio ES: the tail's own PMTs, then the head's.
    let mut audio: Vec<(u16, Option<crate::engine::audio_au::AuFormat>)> = Vec::new();
    let mut asms: Vec<(u16, crate::engine::ts_parse::SectionAssembler)> = Vec::new();
    for &(_, pkt) in &packets {
        let pid = pid_of(pkt);
        // The tables in force: a PAT or PMT announcing the next one
        // (`current_next_indicator` 0) is not the program's.
        if pid == 0 && pkt[1] & 0x40 != 0 && asms.is_empty() {
            if let Some(programs) = crate::engine::ts_parse::pat_programs_in_force(pkt) {
                asms = programs
                    .iter()
                    .map(|(_, p)| (*p, crate::engine::ts_parse::SectionAssembler::new()))
                    .collect();
            }
        } else if let Some((_, asm)) = asms.iter_mut().find(|(p, _)| *p == pid) {
            for sec in asm.push_packet(pkt) {
                let Some(v) = crate::engine::ts_pmt_edit::parse_pmt(sec)
                    .filter(|_| !crate::engine::ts_parse::announces_next(sec, 0))
                else {
                    continue;
                };
                for e in &v.es {
                    if es_is_audio(e.stream_type, v.es_info(e)) && !audio.iter().any(|(p, _)| *p == e.pid) {
                        audio.push((e.pid, au_format_of(e.stream_type, v.es_info(e))));
                    }
                }
            }
        }
    }
    for &(pid, fmt) in head_audio {
        if !audio.iter().any(|(p, _)| *p == pid) {
            audio.push((pid, fmt));
        }
    }
    audio
        .into_iter()
        .filter_map(|(pid, fmt)| {
            let pid_packets = packets.iter().filter(|(_, p)| pid_of(p) == pid).copied();
            tail_trim(pid, fmt, pid_packets)
        })
        .collect()
}

/// [`scan_ts_tail`] for one audio PID, from its packets in the tail.
fn tail_trim<'a>(
    pid: u16,
    fmt: Option<crate::engine::audio_au::AuFormat>,
    packets: impl Iterator<Item = (u64, &'a [u8])>,
) -> Option<TailTrim> {
    use crate::engine::audio_au::{AuFormat, Head, parse_header};
    use crate::engine::ts_parse::{ts_cc, ts_has_payload, ts_payload_offset, ts_pusi};
    struct Pes {
        header_at: u64,
        declared: usize,
        header_data: usize,
        es_from: usize,
    }
    /// ES bytes `es_from..es_from + len`, from the packet at `at`, starting
    /// `payload_from` bytes into its payload.
    struct Chunk {
        at: u64,
        es_from: usize,
        len: usize,
        payload_from: usize,
    }
    let mut pes: Vec<Pes> = Vec::new();
    let mut chunks: Vec<Chunk> = Vec::new();
    let mut es: Vec<u8> = Vec::new();
    // ES bytes the open PES still declares (`None`: no length), and
    // whether one is open.
    let mut left: Option<usize> = None;
    let mut open = false;
    let mut last: Option<(u8, &[u8])> = None;
    // Every PES start of the PID in the tail, whatever the walk keeps: no
    // cut reaches back past the second-to-last.
    let mut starts: Vec<u64> = Vec::new();
    for (at, pkt) in packets {
        if !ts_has_payload(pkt) {
            continue;
        }
        let off = ts_payload_offset(pkt);
        if off >= TS_PACKET {
            continue;
        }
        let payload = &pkt[off..];
        let cc = ts_cc(pkt);
        if last.is_some_and(|(c, p)| c == cc && p == payload) {
            // A duplicate (ISO/IEC 13818-1 §2.4.3.3) brings nothing.
            continue;
        }
        let broken = last.is_some_and(|(c, _)| cc != (c + 1) & 0x0F);
        last = Some((cc, payload));
        if ts_pusi(pkt) {
            starts.push(at);
        }
        let start_afresh = |pes: &mut Vec<Pes>, chunks: &mut Vec<Chunk>, es: &mut Vec<u8>| {
            pes.clear();
            chunks.clear();
            es.clear();
        };
        let from = if ts_pusi(pkt) {
            if payload.len() < 9 || payload[..3] != [0, 0, 1] || 9 + payload[8] as usize > payload.len() {
                start_afresh(&mut pes, &mut chunks, &mut es);
                open = false;
                continue;
            }
            if broken {
                start_afresh(&mut pes, &mut chunks, &mut es);
            }
            let header_data = payload[8] as usize;
            let declared = u16::from_be_bytes([payload[4], payload[5]]) as usize;
            left = (declared > 0).then(|| declared.saturating_sub(3 + header_data));
            pes.push(Pes { header_at: at, declared, header_data, es_from: es.len() });
            open = true;
            9 + header_data
        } else if open && !broken {
            0
        } else {
            start_afresh(&mut pes, &mut chunks, &mut es);
            open = false;
            continue;
        };
        let mut n = payload.len() - from;
        if let Some(l) = left.as_mut() {
            n = n.min(*l);
            *l -= n;
        }
        if n > 0 {
            chunks.push(Chunk { at, es_from: es.len(), len: n, payload_from: from });
            es.extend_from_slice(&payload[from..from + n]);
        }
    }
    let last = pes.last()?;
    let total = es.len();
    let cut = match fmt {
        None => {
            // No framing to walk: the last PES alone, by its length.
            let want = last.declared.checked_sub(3 + last.header_data).filter(|_| last.declared > 0)?;
            if total - last.es_from >= want {
                return None;
            }
            last.es_from
        }
        Some(fmt) => {
            let is_pes_start = |q: usize| pes.iter().any(|p| p.es_from == q);
            // A header the walk may start (or resume) at: one whose
            // successor is a header of its stream, or — at a PES start —
            // one whose frame runs past the end (the frame the walk is
            // looking for).
            let vouched = |q: usize| match parse_header(fmt, &es[q..]) {
                Head::Valid(h) => match es.get(q + h.len..).map(|b| parse_header(fmt, b)) {
                    Some(Head::Valid(n)) => n.key == h.key,
                    None => is_pes_start(q),
                    _ => false,
                },
                _ => false,
            };
            let mut p = (pes[0].es_from..total).find(|&q| vouched(q))?;
            // The time slot's independent frame (AC-3 / E-AC-3).
            let mut slot = p;
            loop {
                if p >= total {
                    return None;
                }
                match parse_header(fmt, &es[p..]) {
                    Head::Valid(h) if p + h.len <= total => {
                        if fmt != AuFormat::Ac3 || h.samples != 0 {
                            slot = p;
                        }
                        p += h.len;
                    }
                    Head::Valid(h) => break if fmt == AuFormat::Ac3 && h.samples == 0 { slot } else { p },
                    Head::NeedMore => break p,
                    Head::Invalid => p = (p + 1..total).find(|&q| vouched(q))?,
                }
            }
        }
    };
    // Not further back than the PID's second-to-last PES.
    if cut < pes[pes.len().saturating_sub(2)].es_from {
        return None;
    }
    let j = pes.iter().rposition(|p| p.es_from <= cut)?;
    if pes[j].header_at < starts[starts.len().saturating_sub(2)] {
        return None;
    }
    if cut == pes[j].es_from {
        // The whole PES goes, its header with it.
        return Some(TailTrim { pid, cut_at: pes[j].header_at, keep: 0, pes_len: None });
    }
    let c = chunks.iter().find(|c| c.es_from <= cut && cut < c.es_from + c.len)?;
    let pes_len = (pes[j].declared > 0)
        .then(|| (pes[j].header_at, (3 + pes[j].header_data + cut - pes[j].es_from) as u16));
    Some(TailTrim { pid, cut_at: c.at, keep: c.payload_from + cut - c.es_from, pes_len })
}

/// Run one packet, read at file offset `at`, through the file's
/// [`TailTrim`]s: `false` when nothing of it goes out.
fn apply_tail_trims(pkt: &mut [u8; TS_PACKET], at: u64, trims: &[TailTrim]) -> bool {
    use crate::engine::ts_parse::{extract_pcr, strip_to_af_only, ts_discontinuity_indicator, ts_has_payload, ts_payload_offset, ts_pusi};
    let pid = ((pkt[1] as u16 & 0x1F) << 8) | pkt[2] as u16;
    let Some(t) = trims.iter().find(|t| t.pid == pid) else {
        return true;
    };
    if let Some((header_at, len)) = t.pes_len
        && header_at == at
        && ts_pusi(pkt)
    {
        let off = ts_payload_offset(pkt);
        if off + 6 <= TS_PACKET && pkt[off..off + 3] == [0, 0, 1] {
            pkt[off + 4..off + 6].copy_from_slice(&len.to_be_bytes());
        }
    }
    if at < t.cut_at || !ts_has_payload(pkt) {
        return true;
    }
    if at == t.cut_at && t.keep > 0 {
        keep_payload_head(pkt, t.keep);
        return true;
    }
    let carrier = extract_pcr(pkt).is_some() || ts_discontinuity_indicator(pkt);
    carrier && strip_to_af_only(pkt)
}

/// Shorten `pkt`'s payload to its first `keep` bytes, the adaptation field
/// grown with stuffing in front of them (its fields kept).
fn keep_payload_head(pkt: &mut [u8; TS_PACKET], keep: usize) {
    let off = crate::engine::ts_parse::ts_payload_offset(pkt);
    if off >= TS_PACKET || keep >= TS_PACKET - off {
        return;
    }
    let mut out = [0xFFu8; TS_PACKET];
    out[..4].copy_from_slice(&pkt[..4]);
    out[3] |= 0x30;
    // The adaptation field, its length byte included, fills all but the
    // header and the payload kept.
    let af = TS_PACKET - 4 - keep;
    out[4] = (af - 1) as u8;
    let old = if pkt[3] & 0x20 != 0 { pkt[4] as usize } else { 0 };
    if af > 1 {
        if old > 0 {
            out[5..5 + old].copy_from_slice(&pkt[5..5 + old]);
        } else {
            out[5] = 0x00;
        }
    }
    out[TS_PACKET - keep..].copy_from_slice(&pkt[off..off + keep]);
    *pkt = out;
}

/// 3d: where the first anchor PCR of a TS file that follows another lands
/// on the wall clock, so the wall gap across the splice equals the PCR gap —
/// and the PCRs that keep TR 101 290's 40 ms repetition across it.
///
/// `carried_*` describe the previous file's last anchor-PID PCR (its pacing
/// deadline and its output value); `first_out_pcr_27m` is this file's first
/// output PCR. Returns `None` (cold start) when the gap is not a forward
/// step under 2 s, else `(epoch_ns, fillers)`: `epoch_ns` is clamped to
/// `now_ns` (a slow file open), and every filler is `(output PCR, deadline)`
/// interpolated at most 35 ms apart. Fillers already due go out at `now_ns`
/// rather than not at all — every one of them when the open overran the
/// whole gap: the previous file's pacer drains its queue before the next
/// file opens, and the data after its last PCR usually outlasts the first
/// slot. Skipped, a due slot left a ~53 ms PCR step at every loop, and an
/// overrun the whole gap (TR 101 290 PCR_RR is 40 ms); sent together they
/// keep the PCR values continuous, early on the wall by what the open cost.
pub(super) fn ts_loop_carry(
    carried_deadline_ns: u64,
    carried_out_pcr_27m: u64,
    first_out_pcr_27m: u64,
    now_ns: u64,
) -> Option<(u64, Vec<(u64, u64)>)> {
    const SPACING_27M: u64 = 35 * 27_000;
    let gap = crate::engine::ts_parse::pcr_diff_27mhz(first_out_pcr_27m, carried_out_pcr_27m);
    if carried_deadline_ns == 0 || gap <= 0 || gap > 2 * 27_000_000 {
        return None;
    }
    let gap = gap as u64;
    let to_ns = |t27: u64| t27 * 1_000 / 27;
    let epoch = carried_deadline_ns.saturating_add(to_ns(gap)).max(now_ns);
    let steps = gap.div_ceil(SPACING_27M);
    let mut fillers = Vec::new();
    for k in 1..steps {
        let dv = gap * k / steps;
        let deadline = carried_deadline_ns + to_ns(dv);
        fillers.push((
            (carried_out_pcr_27m + dv) % crate::engine::ts_parse::PCR_MODULUS_27MHZ,
            deadline.max(now_ns),
        ));
    }
    Some((epoch, fillers))
}

/// 3d on an MPTS played whole: the filler PCRs of every PCR PID across a
/// splice, grouped by pacing deadline in deadline order.
///
/// `anchor_fillers` are [`ts_loop_carry`]'s `(output PCR, deadline)` for the
/// anchor PID; the anchor's gap runs `gap_ns` of wall time from
/// `deadline_ns`, its last PCR's. Each other PCR PID `(pid, last output PCR,
/// first output PCR in the next file)` gets its own gap cut into equal steps
/// of at most 35 ms, spread over the same wall time. The splice offset is one
/// flat shift, so every program keeps its clock's relation to the anchor's;
/// a program whose own gap differs from the anchor's by the file's structure
/// (770_H program 4030: +29 ms) has it spread over the gap rather than left
/// as one step past TR 101 290's 40 ms. A program that steps back, or more
/// than 2 s forward, gets none. Fillers already due go out at `now_ns`, like
/// the anchor's.
pub(super) fn splice_fillers(
    anchor_pid: u16,
    anchor_fillers: &[(u64, u64)],
    deadline_ns: u64,
    gap_ns: u64,
    others: &[(u16, u64, u64)],
    now_ns: u64,
) -> Vec<(u64, Vec<(u16, u64)>)> {
    const SPACING_27M: i64 = 35 * 27_000;
    let mut all: Vec<(u64, u16, u64)> =
        anchor_fillers.iter().map(|(v, at)| (*at, anchor_pid, *v)).collect();
    for (pid, last, first) in others {
        let gap = crate::engine::ts_parse::pcr_diff_27mhz(*first, *last);
        if gap <= 0 || gap > 2 * 27_000_000 {
            continue;
        }
        let n = (gap as u64).div_ceil(SPACING_27M as u64);
        for j in 1..n {
            let v = (*last + gap as u64 * j / n) % crate::engine::ts_parse::PCR_MODULUS_27MHZ;
            let at = deadline_ns + (gap_ns as u128 * j as u128 / n as u128) as u64;
            all.push((at.max(now_ns), *pid, v));
        }
    }
    all.sort_by_key(|(at, pid, _)| (*at, *pid != anchor_pid));
    let mut out: Vec<(u64, Vec<(u16, u64)>)> = Vec::new();
    for (at, pid, v) in all {
        match out.last_mut() {
            Some((t, g)) if *t == at => g.push((pid, v)),
            _ => out.push((at, vec![(pid, v)])),
        }
    }
    out
}

/// Walk a PMT TS packet's program-element loop, returning the set of
/// PIDs carrying an audio elementary stream. Recognised stream_types:
/// MPEG-1 audio (0x03), MPEG-2 audio (0x04), AAC ADTS (0x0F), AAC LATM
/// (0x11), AC-3 (0x81), DTS (0x82), DTS-HD (0x88), E-AC-3 (0x87), and
/// stream_type 0x06 (private) *when* its ES descriptors include the
/// AC-3 (`0x6A`) / E-AC-3 (`0x7A`) descriptor or a `registration_descriptor`
/// with format_identifier `"AC-3"` / `"EAC3"` — DVB carries AC-3 via this
/// path (BSkyB Sky Witness HD captures use it on the 1080i25 testbed file).
///
/// `out` is cleared and repopulated each call so PMT-version bumps that
/// add or remove audio tracks are tracked. No allocations on the steady
/// state — `HashSet::clear` keeps the existing capacity.
pub(crate) fn refresh_audio_pids_from_pmt(pkt: &[u8; TS_PACKET], out: &mut HashSet<u16>) {
    // The PMT is found with the shared section walker: a PMT PID may carry
    // other tables ahead of the PMT (ATSC / DigiCipher 0xC0 sections), so
    // the pointer target is not necessarily the PMT. When no PMT starts in
    // this packet (a PMT-version bump shifted the section across packets
    // and the second packet arrived first), leave the audio set as-is and
    // re-discover on the next PUSI=1 PMT.
    let Some(offset) = crate::engine::ts_parse::pmt_section_offset(pkt, None) else {
        return;
    };
    if offset + 12 > TS_PACKET {
        return;
    }
    let section_length =
        (((pkt[offset + 1] & 0x0F) as usize) << 8) | (pkt[offset + 2] as usize);
    let program_info_length =
        (((pkt[offset + 10] & 0x0F) as usize) << 8) | (pkt[offset + 11] as usize);
    let mut pos = offset + 12 + program_info_length;
    let data_end = (offset + 3 + section_length)
        .min(TS_PACKET)
        .saturating_sub(4);

    out.clear();
    while pos + 5 <= data_end {
        let stream_type = pkt[pos];
        let es_pid = ((pkt[pos + 1] as u16 & 0x1F) << 8) | pkt[pos + 2] as u16;
        let es_info_len = (((pkt[pos + 3] & 0x0F) as usize) << 8) | (pkt[pos + 4] as usize);
        let info_end = (pos + 5 + es_info_len).min(data_end);
        if es_carries_audio(stream_type, &pkt[(pos + 5).min(info_end)..info_end]) {
            out.insert(es_pid);
        }
        pos += 5 + es_info_len;
    }
}

/// Whether a PMT ES entry carries audio, for the splice anchor's audio
/// high-water mark: MPEG-1 / 2 audio (0x03 / 0x04), AAC ADTS / LATM (0x0F /
/// 0x11), AC-3 (0x81), DTS (0x82), E-AC-3 (0x87), DTS-HD (0x88), and a
/// private 0x06 ES whose descriptors mark AC-3 / E-AC-3.
fn es_carries_audio(stream_type: u8, es_info: &[u8]) -> bool {
    match stream_type {
        0x03 | 0x04 | 0x0F | 0x11 | 0x81 | 0x82 | 0x87 | 0x88 => true,
        0x06 => private_es_descriptors_indicate_audio(es_info),
        _ => false,
    }
}

/// Inspect a `stream_type=0x06` ES's descriptor loop and decide whether
/// it carries audio. Returns `true` if any descriptor identifies it as
/// AC-3 / E-AC-3 (DVB tags `0x6A` / `0x7A`, or a `registration_descriptor`
/// 0x05 with format_identifier `"AC-3"` / `"EAC3"`). Returns `false` for
/// teletext / subtitle private streams which also use type 0x06.
fn private_es_descriptors_indicate_audio(desc: &[u8]) -> bool {
    let mut p = 0;
    while p + 2 <= desc.len() {
        let tag = desc[p];
        let len = desc[p + 1] as usize;
        if p + 2 + len > desc.len() {
            return false;
        }
        match tag {
            0x6A | 0x7A => return true,
            0x05 if len == 4 => {
                let fmt = &desc[p + 2..p + 6];
                if fmt == b"AC-3" || fmt == b"EAC3" {
                    return true;
                }
            }
            _ => {}
        }
        p += 2 + len;
    }
    false
}

/// Detect the on-disk MPEG-TS packet stride for the given head buffer.
/// Returns one of `188` (canonical), `192` (M2TS / AVCHD / Blu-ray BDAV —
/// 4-byte timestamp per packet), or `204` (DVB Reed-Solomon parity-suffixed
/// broadcast capture). Falls back to `188` for anything inconclusive — the
/// caller's existing 188-byte resync loop then handles malformed files.
///
/// Algorithm: for each candidate stride, scan every byte offset in the
/// buffer for a sync byte and walk forward in `stride` increments. The
/// first stride that yields `MIN_STRIDE_HITS` consecutive sync bytes wins.
/// 188 is tried first so canonical files take the cheapest detection path.
///
/// Pure function — unit-tested.
pub(super) fn detect_ts_packet_size_in_buf(buf: &[u8]) -> usize {
    /// Minimum consecutive sync hits at the candidate stride. Five gives
    /// effectively zero false positives — a random byte sequence of length
    /// `5 × 204` ≈ 1 KiB would hit 0x47 at five exact stride offsets with
    /// probability `(1/256)^4` ≈ 10⁻¹⁰, and real TS files lock in within
    /// the first PAT/PMT/PCR cycle (≈ first 1-2 KiB).
    const MIN_STRIDE_HITS: usize = 5;
    /// Order matters: 188 is canonical and the cheapest case to confirm,
    /// so it's tried first to short-circuit the probe on the dominant
    /// majority of files.
    const CANDIDATES: [usize; 3] = [TS_PACKET, 192, 204];

    for &stride in &CANDIDATES {
        let needed = (MIN_STRIDE_HITS - 1).saturating_mul(stride) + 1;
        if buf.len() < needed {
            continue;
        }
        let max_start = buf.len() - needed;
        for start in 0..=max_start {
            if buf[start] != SYNC_BYTE {
                continue;
            }
            let mut hits = 1usize;
            for i in 1..MIN_STRIDE_HITS {
                let pos = start + i * stride;
                if pos >= buf.len() || buf[pos] != SYNC_BYTE {
                    break;
                }
                hits += 1;
            }
            if hits >= MIN_STRIDE_HITS {
                return stride;
            }
        }
    }
    TS_PACKET
}

/// Find the next sync byte and align — read one byte at a time, when 0x47
/// shows up, treat it as the start of a new packet and read the remaining
/// 187 bytes. Bails after 1 MiB of slop.
/// `Some(n)` once aligned — the bytes skipped before the sync byte — and
/// `None` at the end of the file.
async fn resync_to_sync_byte<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    packet: &mut [u8; TS_PACKET],
) -> Result<Option<u64>> {
    let mut byte = [0u8; 1];
    for skipped in 0..(1u64 << 20) {
        match reader.read_exact(&mut byte).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(anyhow::Error::from(e).context("resync read")),
        }
        if byte[0] == SYNC_BYTE {
            packet[0] = SYNC_BYTE;
            reader
                .read_exact(&mut packet[1..])
                .await
                .map_err(|e| anyhow::Error::from(e).context("resync follow-on read"))?;
            return Ok(Some(skipped));
        }
    }
    Err(anyhow!(
        "TS file has no sync byte in 1 MiB of slop — file is not MPEG-TS or is severely corrupt"
    ))
}

/// Scan a file-head buffer for the first two PCR-bearing packets on the
/// same PID and compute the file's source bitrate from `(bytes_between)
/// × 8 / pcr_delta`. Returns `None` when the head doesn't carry two
/// PCRs (e.g. extremely low-bitrate streams, or a buffer too small to
/// reach the second PCR). Skips PCR pairs whose delta is implausible
/// (< 1 ms or > 2 s — guards against multi-program PCRs interleaving
/// or a malformed file).
///
/// Used to seed the OS-thread pacer's initial bitrate, eliminating the
/// per-loop slow-start transient that would otherwise leave each file
/// restart pacing below source rate for several seconds.
fn scan_head_bitrate(buf: &[u8], stride: usize) -> Option<u64> {
    if stride < TS_PACKET || buf.len() < stride {
        return None;
    }
    // Walk the buffer and record FIRST + LAST PCR on the first PCR-bearing
    // PID we see. Using first-to-last (rather than first-to-second-PCR)
    // averages over the entire head window so initial-mux idiosyncrasies
    // (PSI bursts, occasional NULL padding bursts, encoder warmup
    // jitter) don't bias the estimate by 10-15 %. Previous behaviour:
    // returned on the very first valid PCR pair. For a 512 KB head on
    // a 4 Mbps file (~ 1 s of source content), that meant a 35 ms sample
    // window — one bad inter-PCR delta could shift the estimate ±15 %
    // and the OS pacer would carry the wrong initial rate for the first
    // second of every file loop (= cumulative drift on short loops).
    let mut first: Option<(u16, u64, usize)> = None;
    let mut last_same_pid: Option<(u64, usize)> = None;
    let mut pos = 0usize;
    while pos + TS_PACKET <= buf.len() {
        if buf[pos] != SYNC_BYTE {
            // Try resyncing on the next byte; misaligned files are
            // already handled by the main loop's `resync_to_sync_byte`,
            // but for a head scan we just walk forward.
            pos += 1;
            continue;
        }
        let mut pkt = [0u8; TS_PACKET];
        pkt.copy_from_slice(&buf[pos..pos + TS_PACKET]);
        if let Some(pcr) = extract_pcr_27mhz(&pkt) {
            let pid = ((pkt[1] as u16 & 0x1F) << 8) | pkt[2] as u16;
            match first {
                None => first = Some((pid, pcr, pos)),
                Some((first_pid, _, _)) if first_pid == pid => {
                    last_same_pid = Some((pcr, pos));
                }
                _ => {
                    // Different PID — keep the original anchor (the
                    // first PID's cadence is what `play_ts_file` will
                    // ultimately pace from after the program filter).
                }
            }
        }
        pos += stride;
    }
    let (_pid, first_pcr, first_pos) = first?;
    let (last_pcr, last_pos) = last_same_pid?;
    // Modular: a head that spans the PCR's wrap measures a rate too.
    let pcr_delta = crate::engine::ts_parse::pcr_fwd_27mhz(last_pcr, first_pcr);
    let pcr_us = pcr_delta / 27;
    // Sanity: total head span must be ≥ 100 ms; covers > 3 inter-PCR
    // periods at a typical 40 ms cadence so the average is meaningful.
    if !(100_000..=10_000_000).contains(&pcr_us) {
        return None;
    }
    let bytes_delta = (last_pos.saturating_sub(first_pos)) as u64;
    if bytes_delta == 0 {
        return None;
    }
    let observed_bps = bytes_delta.saturating_mul(8 * 1_000_000) / pcr_us;
    if (100_000..=10_000_000_000).contains(&observed_bps) {
        Some(observed_bps)
    } else {
        None
    }
}

/// Parse the 27 MHz PCR out of the adaptation field, if this packet
/// carries one. PCR layout per ISO/IEC 13818-1:
/// `byte 3 bit 0x20`        → adaptation_field_control bit
/// `byte 4`                 → adaptation_field_length (0 means no AF body)
/// `byte 5 bit 0x10`        → PCR_flag
/// `bytes 6..12`            → 33 bit base @ 90 kHz | 6 bits reserved | 9 bit ext @ 27 MHz
fn extract_pcr_27mhz(pkt: &[u8; TS_PACKET]) -> Option<u64> {
    let af_ctrl = (pkt[3] >> 4) & 0b11;
    if af_ctrl != 0b10 && af_ctrl != 0b11 {
        return None;
    }
    let af_len = pkt[4] as usize;
    if af_len == 0 || 5 + af_len > TS_PACKET {
        return None;
    }
    let flags = pkt[5];
    if flags & 0x10 == 0 {
        return None;
    }
    if af_len < 7 {
        return None;
    }
    let p = &pkt[6..12];
    let base = ((p[0] as u64) << 25)
        | ((p[1] as u64) << 17)
        | ((p[2] as u64) << 9)
        | ((p[3] as u64) << 1)
        | ((p[4] as u64) >> 7);
    let ext = (((p[4] as u64) & 0x01) << 8) | (p[5] as u64);
    Some(base * 300 + ext)
}

// ── In-place TS-packet rewriters (smooth-splice helpers) ────────────────
//
// All rewriters operate on a `&mut [u8; TS_PACKET]` and never allocate.
// The only allocator activity introduced by the smooth-splice path is the
// first-seen-PID insert into `SpliceContinuity::last_cc`, which is bounded
// to the handful of PIDs the playlist will ever touch (PAT, PMT, video,
// audio, optional PCR, null) — see `feedback_performance_data_path` for
// the no-allocation-on-data-path constraint this protects.

/// Rewrite a TS packet's continuity counter so the on-wire CC sequence
/// stays continuous across loops and playlist transitions. Returns the
/// CC value written, or `None` if the packet was skipped (null PID).
///
/// Per ISO/IEC 13818-1: payload-bearing packets advance CC by 1, AF-only
/// packets (afc=10, no payload) keep CC == previous payload's CC, and
/// the null PID 0x1FFF is fully exempt.
///
/// The earlier "skip AF-only packets" shortcut left the source's
/// original CC in place on AF-only frames — but the source CC and the
/// rewritten payload CC sequence drift apart over time. Receivers then
/// see e.g. payload CC=3, AF-only CC=5 (from source), payload CC=4 and
/// report "missing packets" on the video PID — visible as periodic
/// pixelation on PID 0x0203 (Sky Witness HD). The fix below pins every
/// AF-only packet's CC to the most-recent payload CC on the same PID.
#[inline]
pub(super) fn rewrite_cc(
    pkt: &mut [u8; TS_PACKET],
    cont: &mut SpliceContinuity,
) -> Option<u8> {
    if pkt[0] != SYNC_BYTE {
        return None;
    }
    let pid = (((pkt[1] & 0x1F) as u16) << 8) | pkt[2] as u16;
    if pid == 0x1FFF {
        return None;
    }
    let afc = (pkt[3] >> 4) & 0b11;
    let has_payload = afc == 0b01 || afc == 0b11;
    if !has_payload {
        // AF-only packet: CC must equal the previous payload's CC on
        // this PID. Before any payload on the PID the first AF-only
        // packet's own CC starts the sequence: every AF-only packet after
        // it repeats it and the first payload packet follows it. Left
        // alone instead, the file-start video gate's PCR carriers (the
        // video PES it drops, stripped to their adaptation field) went out
        // with their source CCs — 8, 12, 13, 1, … on Sky's video PID, 12
        // continuity errors in the first half second of every flow start.
        let cc = *cont.last_cc.entry(pid).or_insert(pkt[3] & 0x0F);
        pkt[3] = (pkt[3] & 0xF0) | cc;
        return Some(cc);
    }
    let next = match cont.last_cc.get(&pid).copied() {
        Some(prev) => (prev + 1) & 0x0F,
        None => 0,
    };
    cont.last_cc.insert(pid, next);
    pkt[3] = (pkt[3] & 0xF0) | next;
    Some(next)
}

/// Add a signed 27 MHz offset to the PCR field of a TS packet, modulo the
/// full PCR field range (`2^33 × 300`). Returns true if the packet had a
/// PCR and was rewritten; false otherwise.
///
/// Bit layout per ISO/IEC 13818-1 §2.4.3.5:
/// `byte 4` upper bit = base[0]; middle 6 bits = reserved (`'1'`); low bit
/// = ext[8]. `byte 5` = ext[7..0].
#[inline]
pub(super) fn rewrite_pcr_in_place(
    pkt: &mut [u8; TS_PACKET],
    offset_27m: i64,
) -> bool {
    let af_ctrl = (pkt[3] >> 4) & 0b11;
    if af_ctrl != 0b10 && af_ctrl != 0b11 {
        return false;
    }
    let af_len = pkt[4] as usize;
    if af_len == 0 || 5 + af_len > TS_PACKET {
        return false;
    }
    let flags = pkt[5];
    if flags & 0x10 == 0 || af_len < 7 {
        return false;
    }
    let p = 6;
    let base = ((pkt[p] as u64) << 25)
        | ((pkt[p + 1] as u64) << 17)
        | ((pkt[p + 2] as u64) << 9)
        | ((pkt[p + 3] as u64) << 1)
        | ((pkt[p + 4] as u64) >> 7);
    let ext = (((pkt[p + 4] as u64) & 0x01) << 8) | (pkt[p + 5] as u64);
    let pcr_27m = base * 300 + ext;

    const PCR_RANGE: i128 = (1i128 << 33) * 300;
    let adjusted = (pcr_27m as i128 + offset_27m as i128).rem_euclid(PCR_RANGE) as u64;
    let new_base = adjusted / 300;
    let new_ext = adjusted % 300;

    pkt[p] = (new_base >> 25) as u8;
    pkt[p + 1] = (new_base >> 17) as u8;
    pkt[p + 2] = (new_base >> 9) as u8;
    pkt[p + 3] = (new_base >> 1) as u8;
    // base[0] | reserved (6 bits, all '1' = 0x7E) | ext[8]
    pkt[p + 4] = (((new_base & 0x01) as u8) << 7)
        | 0x7E
        | ((new_ext >> 8) as u8 & 0x01);
    pkt[p + 5] = (new_ext & 0xFF) as u8;
    true
}

/// Add a signed 90 kHz offset to the PTS (and DTS, if present) inside any
/// PES header that begins inside this TS packet's payload. Returns the
/// adjusted PTS if rewriting occurred, or `None` if the packet doesn't
/// carry a PES start (`PUSI=0`, non-PTS-bearing stream_id, etc.).
///
/// Mirrors the bit interleave from `engine::rtmp::ts_mux::write_timestamp`
/// — get the layout wrong and every player chokes. Round-tripped via
/// unit test on a synthetic 33-bit-wraparound input below.
#[inline]
pub(super) fn rewrite_pes_timestamps_in_place(
    pkt: &mut [u8; TS_PACKET],
    offset_90k: i64,
) -> Option<u64> {
    if pkt[0] != SYNC_BYTE {
        return None;
    }
    let pusi = (pkt[1] & 0x40) != 0;
    if !pusi {
        return None;
    }
    let afc = (pkt[3] >> 4) & 0b11;
    let payload_start = match afc {
        0b01 => 4,
        0b11 => 4usize + 1 + pkt[4] as usize,
        _ => return None,
    };
    // Need at least the 9 bytes of fixed PES header that precede the PTS.
    if payload_start + 14 > TS_PACKET {
        return None;
    }
    if pkt[payload_start] != 0x00
        || pkt[payload_start + 1] != 0x00
        || pkt[payload_start + 2] != 0x01
    {
        return None;
    }
    let stream_id = pkt[payload_start + 3];
    // PTS-bearing stream_ids: 0xC0..=0xDF audio, 0xE0..=0xEF video,
    // 0xBD private_stream_1, 0xFD extended-stream-id. Padding (0xBE),
    // program_stream_map (0xBC), private_stream_2 (0xBF), and the
    // 0xF0..=0xF8 / 0xFF reserved IDs never carry PTS.
    let pts_eligible = matches!(stream_id, 0xBD | 0xC0..=0xEF | 0xFD);
    if !pts_eligible {
        return None;
    }
    let flags2 = pkt[payload_start + 7];
    let pts_dts_flags = (flags2 >> 6) & 0b11;
    if pts_dts_flags != 0b10 && pts_dts_flags != 0b11 {
        return None;
    }
    let pts_off = payload_start + 9;
    if pts_off + 5 > TS_PACKET {
        return None;
    }
    let pts = read_pes_ts(&pkt[pts_off..pts_off + 5]);
    let new_pts = ((pts as i128 + offset_90k as i128).rem_euclid(1i128 << 33)) as u64;
    write_pes_ts_in_place(&mut pkt[pts_off..pts_off + 5], new_pts);

    if pts_dts_flags == 0b11 {
        let dts_off = pts_off + 5;
        if dts_off + 5 <= TS_PACKET {
            let dts = read_pes_ts(&pkt[dts_off..dts_off + 5]);
            let new_dts = ((dts as i128 + offset_90k as i128).rem_euclid(1i128 << 33)) as u64;
            write_pes_ts_in_place(&mut pkt[dts_off..dts_off + 5], new_dts);
        }
    }
    Some(new_pts)
}

#[inline]
fn read_pes_ts(b: &[u8]) -> u64 {
    let b0 = b[0] as u64;
    let b1 = b[1] as u64;
    let b2 = b[2] as u64;
    let b3 = b[3] as u64;
    let b4 = b[4] as u64;
    (((b0 >> 1) & 0x07) << 30)
        | (b1 << 22)
        | (((b2 >> 1) & 0x7F) << 15)
        | (b3 << 7)
        | ((b4 >> 1) & 0x7F)
}

#[inline]
fn write_pes_ts_in_place(out: &mut [u8], ts: u64) {
    let ts = ts & 0x1_FFFF_FFFF;
    // Preserve the original 4-bit marker prefix (0x02 PTS-only, 0x03 PTS
    // when DTS is present, 0x01 DTS).
    let marker_bits = out[0] >> 4;
    out[0] = (marker_bits << 4) | (((ts >> 29) & 0x0E) as u8) | 0x01;
    out[1] = (ts >> 22) as u8;
    out[2] = (((ts >> 14) & 0xFE) as u8) | 0x01;
    out[3] = (ts >> 7) as u8;
    out[4] = (((ts << 1) & 0xFE) as u8) | 0x01;
}

/// Set `discontinuity_indicator=1` in the adaptation-field flags byte.
/// Returns true if the flag landed (the packet must already have an AF
/// with at least one flags byte). Packets without an AF are skipped —
/// we cannot grow the packet without losing payload data, and the
/// discontinuity flag is a hint for receivers, not a hard requirement
/// once CC + PTS are continuous on the wire.
#[inline]
pub(super) fn try_set_discontinuity_indicator(pkt: &mut [u8; TS_PACKET]) -> bool {
    let af_ctrl = (pkt[3] >> 4) & 0b11;
    if af_ctrl != 0b10 && af_ctrl != 0b11 {
        return false;
    }
    let af_len = pkt[4] as usize;
    if af_len == 0 || 5 + af_len > TS_PACKET {
        return false;
    }
    pkt[5] |= 0x80;
    true
}

// ── MP4 + Image dispatch (Phase 3 / 4) ──────────────────────────────────

#[cfg(all(feature = "media-codecs", feature = "fdk-aac"))]
async fn play_mp4(
    path: &Path,
    paced_bitrate_bps: Option<u64>,
    session: &mut PlayerSession<'_>,
) -> Result<()> {
    mp4_demux::play_mp4_file(path, paced_bitrate_bps, session).await
}

#[cfg(not(all(feature = "media-codecs", feature = "fdk-aac")))]
async fn play_mp4(
    _path: &Path,
    _paced_bitrate_bps: Option<u64>,
    _session: &mut PlayerSession<'_>,
) -> Result<()> {
    Err(anyhow!(
        "media-player MP4 source requires the 'media-codecs' and 'fdk-aac' features — rebuild the edge with those enabled, or use a pre-encoded .ts file instead"
    ))
}

#[cfg(all(feature = "media-codecs", feature = "fdk-aac"))]
async fn play_image(
    path: &Path,
    fps: u8,
    bitrate_kbps: u32,
    audio_silence: bool,
    duration_secs: Option<u32>,
    session: &mut PlayerSession<'_>,
) -> Result<()> {
    session.media_stats.reader_mode.store(
        crate::stats::collector::media_player_reader_mode::IMAGE,
        Ordering::Relaxed,
    );
    // A still has a fixed duration only when the operator sets one; otherwise
    // it renders indefinitely (slate/fallback), so the progress head has no
    // total — leave it unknown (indeterminate bar).
    if let Some(d) = duration_secs {
        session
            .media_stats
            .current_source_duration_ms
            .store((d as u64).saturating_mul(1000), Ordering::Relaxed);
    }
    image_slate::play_image_file(path, fps, bitrate_kbps, audio_silence, duration_secs, session).await
}

#[cfg(not(all(feature = "media-codecs", feature = "fdk-aac")))]
async fn play_image(
    _path: &Path,
    _fps: u8,
    _bitrate_kbps: u32,
    _audio_silence: bool,
    _duration_secs: Option<u32>,
    _session: &mut PlayerSession<'_>,
) -> Result<()> {
    Err(anyhow!(
        "media-player image source requires the 'media-codecs' and 'fdk-aac' features — rebuild the edge with those enabled, or upload the slate as a pre-encoded .ts file"
    ))
}

// ── Bundle helpers ───────────────────────────────────────────────────────

/// Drain `bundle` (one or more 188 B TS packets concatenated) and publish
/// it onto the per-input broadcast as a single `RtpPacket { is_raw_ts: true }`.
/// Mirrors the bundling pattern in `input_test_pattern.rs` — publishing
/// each 188 B packet individually saturates the 2048-slot broadcast and
/// starves the analyser/thumbnail subscribers.
pub(super) fn emit_bundle(
    bundle: &mut BytesMut,
    session: &mut PlayerSession<'_>,
    rtp_ts: u32,
) {
    if bundle.is_empty() {
        return;
    }
    let total_len = bundle.len();
    let data: Bytes = std::mem::replace(bundle, BytesMut::with_capacity(session.bundle_size)).freeze();
    let pkt = RtpPacket {
        data,
        sequence_number: *session.seq_num,
        rtp_timestamp: rtp_ts,
        recv_time_us: crate::util::time::now_us(),
        is_raw_ts: true,
        upstream_seq: None,
        upstream_leg_id: None,
        sender_timestamp_us: None,
    };
    *session.seq_num = session.seq_num.wrapping_add(1);
    session
        .stats
        .input_packets
        .fetch_add(1, Ordering::Relaxed);
    session
        .stats
        .input_bytes
        .fetch_add(total_len as u64, Ordering::Relaxed);
    // Route through the optional ingress transcoder. None ⇒ passthrough
    // (single broadcast send). Some ⇒ block_in_place re-encode then send.
    crate::engine::input_transcode::publish_input_packet_with_post(
        session.transcoder,
        session.post,
        session.per_input_tx,
        pkt,
    );
}

/// Fabricate an RTP timestamp from wall-clock 90 kHz. The TS file's actual
/// PTS / PCR is preserved inside the 188 B packets; the outer RTP timestamp
/// is informational for downstream stats only.
fn fake_rtp_ts(_session: &PlayerSession<'_>) -> u32 {
    let now_us = crate::util::time::now_us();
    ((now_us / 1_000) * 90).rem_euclid(0x1_0000_0000) as u32
}

/// Wrap a ready TS `data` bundle into an `RtpPacket`, run the optional input
/// transcoder + post-processor under `block_in_place`, and push the result to
/// the OS-thread pacer for absolute-deadline emission. Returns `true` on
/// success and `false` if the OS thread has shut down (channel
/// disconnected) — the async loop should bail when that happens.
///
/// Channel backpressure is exposed via `try_send`: when the pacer
/// queue is full the producer yields back to tokio (so the worker can
/// run other tasks) and retries. Producer-side blocking is forbidden by
/// the data-path performance rules — no `block_in_place` around a
/// `send()` that could stall a worker for tens of ms when a slow
/// downstream broadcast subscriber back-pressures the OS thread.
/// Absolute emission deadline for one TS bundle, anchored on the source's
/// own PCR timeline.
///
/// `base` is the wall-clock instant the most recent PCR maps to (computed
/// in [`play_ts_file`] by [`pcr_deadline_ns`]);
/// `bytes_since_pcr` is the content emitted since that PCR. The estimated
/// rate therefore only interpolates *within* one PCR interval, so a rate
/// overestimate can run ahead by at most one interval instead of
/// compounding across the file and across loops.
///
/// Returns `None` before the first PCR — and for TS that carries no PCR at
/// all — which leaves the pacer in its legacy byte-rate mode.
///
/// Step between consecutive PCRs beyond which the source's clock is taken
/// to have jumped rather than advanced. 500 ms, mirroring
/// [`crate::engine::wire_emit`]'s `PCR_DISCONTINUITY_27MHZ`; MPEG-TS
/// mandates a PCR at least every 100 ms, so a legitimate step is an order
/// of magnitude below this.
const PCR_STEP_DISCONTINUITY_27MHZ: i64 = 13_500_000;

/// The pacing deadline (ns) of an anchor-PID PCR `pcr` of a TS file, the
/// previous one having been `last`: the epoch's deadline (`epoch_ns`, set to
/// `now_ns` by the first PCR unless a splice carry set it before) plus the
/// PCR time since the epoch (`span_27mhz`, the sum of the steps).
///
/// Discontinuity is a property of the *step* between consecutive PCRs, not
/// of the distance from the epoch. Testing the epoch span instead conflates
/// two unrelated things: it calls a perfectly continuous PCR a discontinuity
/// once an asset has simply played for long enough, and — far worse — it
/// accepts a genuine forward splice of up to the span bound as a real
/// deadline, so the pacer sleeps out the whole jump and playout freezes for
/// its duration. Byte-rate mode could not do that. MPEG-TS requires a PCR at
/// least every 100 ms, so a step back, or on past
/// [`PCR_STEP_DISCONTINUITY_27MHZ`], is never the source's own clock
/// advancing: it starts a new epoch at `now_ns`.
///
/// The step is modular, and the span a sum of steps, so the PCR's own wrap
/// (every 26.5 h, 2^33 × 300 ticks) paces straight on. Both were plain u64
/// differences — from the epoch PCR — which read the wrap as a backward
/// splice and re-epoched the pacer at it.
fn pcr_deadline_ns(
    pcr: u64,
    last: Option<u64>,
    span_27mhz: &mut u64,
    epoch_ns: &mut Option<u64>,
    now_ns: u64,
) -> u64 {
    let step = last.map(|prev| crate::engine::ts_parse::pcr_diff_27mhz(pcr, prev));
    match step {
        None => {
            *span_27mhz = 0;
            *epoch_ns.get_or_insert(now_ns)
        }
        Some(s) if (0..=PCR_STEP_DISCONTINUITY_27MHZ).contains(&s) => {
            *span_27mhz += s as u64;
            let e_ns = *epoch_ns.get_or_insert(now_ns);
            e_ns.saturating_add((*span_27mhz / 27) * 1_000)
        }
        Some(_) => {
            *span_27mhz = 0;
            *epoch_ns = Some(now_ns);
            now_ns
        }
    }
}

fn ts_bundle_deadline(
    base: Option<u64>,
    bytes_since_pcr: u64,
    bitrate_bps: u64,
) -> Option<u64> {
    let base = base?;
    // Clamp the divisor to the estimator's own lower sanity bound so a
    // zero/absurd rate can never produce a division trap or a deadline
    // decades away.
    let rate = bitrate_bps.max(100_000) as u128;
    let ns = (bytes_since_pcr as u128).saturating_mul(8 * 1_000_000_000u128) / rate;
    Some(base.saturating_add(ns.min(u64::MAX as u128) as u64))
}

async fn emit_to_pacer(
    data: Bytes,
    session: &mut PlayerSession<'_>,
    pacer_tx: &std::sync::mpsc::SyncSender<PacerMsg>,
    bitrate_bps: u64,
    // Source bytes consumed by transcoder calls that buffered (returned
    // nothing). Carried across calls so the next message that DOES emit is
    // credited with the full source-content it represents — see `PacerMsg`.
    pending_src_bytes: &mut u64,
    // Explicit absolute emission deadline (MP4 sample-anchored path). `None`
    // ⇒ byte-rate mode (TS passthrough). See [`PacerMsg::target_ns`].
    target_ns: Option<u64>,
) -> bool {
    if data.is_empty() {
        return true;
    }
    let total_len = data.len();
    // `recv_time_us` is filled in by the OS-thread pacer right before
    // the broadcast send so the downstream `output_latency` metric
    // measures only wire_emit's queue + pacer time, not the extra
    // queueing introduced by the OS-thread channel. Matches the
    // semantics of the previous in-task `emit_bundle` path.
    let pkt = RtpPacket {
        data,
        sequence_number: *session.seq_num,
        rtp_timestamp: fake_rtp_ts(session),
        recv_time_us: 0,
        is_raw_ts: true,
        upstream_seq: None,
        upstream_leg_id: None,
        sender_timestamp_us: None,
    };
    *session.seq_num = session.seq_num.wrapping_add(1);
    session.stats.input_packets.fetch_add(1, Ordering::Relaxed);
    session.stats.input_bytes.fetch_add(total_len as u64, Ordering::Relaxed);

    // Run the optional transcoder + post-processor on the async side
    // (they need a tokio runtime for `block_in_place`). `None` means
    // the stage buffered without producing output — silently skip.
    let processed = match crate::engine::input_transcode::process_input_packet_with_post(
        session.transcoder,
        session.post,
        pkt,
    ) {
        Some(p) => p,
        None => {
            // Transcoder buffered this bundle without emitting. Remember its
            // source bytes so the next emitted message is paced for the full
            // content it carries; emitting nothing now keeps the pacer's
            // content clock conserved rather than dropping this slice's time.
            *pending_src_bytes = pending_src_bytes.saturating_add(total_len as u64);
            return true;
        }
    };

    // This message carries its own source bundle plus any buffered ones.
    let content_src_bytes = pending_src_bytes.saturating_add(total_len as u64);
    *pending_src_bytes = 0;

    // Hand off to the OS-thread pacer. On `Full`, park briefly and retry
    // — the pacer drains at file-bitrate (~2.1 ms per bundle at 5 Mbps),
    // so the producer typically waits at most one bundle period.
    let mut to_send = PacerMsg {
        pkt: processed,
        target_ns,
        bitrate_bps,
        content_src_bytes,
    };
    loop {
        if session.cancel.is_cancelled() {
            return false;
        }
        match pacer_tx.try_send(to_send) {
            Ok(()) => {
                session.media_stats.pacer_queue_depth.fetch_add(1, Ordering::Relaxed);
                // First successful hand-off means playout is genuinely
                // under way. Without this the state only ever reached
                // PLAYING via the lateness-latch RECOVERY branch, so a
                // healthy input that never lagged reported "starting"
                // for its entire life — making the documented state
                // machine wrong and any manager UI keyed on "playing"
                // permanently dark. Compare-exchange keeps this a
                // one-shot: it must not stomp a later STALLED.
                let _ = session.media_stats.state.compare_exchange(
                    media_player_state::STARTING,
                    media_player_state::PLAYING,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                poll_pacer_lateness_latch(session);
                return true;
            }
            Err(std::sync::mpsc::TrySendError::Full(msg)) => {
                to_send = msg;
                // Park, don't spin. `tokio::task::yield_now()` here
                // reschedules immediately rather than sleeping, so the
                // producer burned a full tokio worker at ~100 % of a
                // core for the ENTIRE duration of every MP4 played —
                // the queue sits at capacity in steady state (the
                // producer demuxes far faster than realtime), so this
                // branch is the common path, not an edge case. On a
                // 4-core SBC that is a quarter of the box spent
                // spinning, stealing cycles from codec and wire-emit
                // work. Constraint 1: never block the data path — and
                // never starve it either.
                //
                // A short sleep is correct here rather than a precise
                // one: the pacer thread owns emission timing, this is
                // only backpressure. Selecting on the cancel token at
                // the same time also restores prompt shutdown — the
                // spin previously only noticed cancellation between
                // retries.
                tokio::select! {
                    biased;
                    _ = session.cancel.cancelled() => return false,
                    _ = tokio::time::sleep(PACER_FULL_BACKOFF) => {}
                }
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

/// How long the producer parks when the pacer queue is full before
/// retrying the hand-off.
///
/// Sized at roughly one bundle period for a high-bitrate file (1316 B at
/// 50 Mbps ≈ 210 µs) so the retry lands about when a slot frees. The
/// queue is 16 deep, so even a several-fold overshoot only drains slack
/// rather than starving the pacer — and the pacer, not this producer,
/// owns emission timing, so this value has no bearing on output pacing
/// accuracy. It exists purely to stop the producer spinning.
const PACER_FULL_BACKOFF: std::time::Duration = std::time::Duration::from_micros(200);

/// Minimum wall-clock spacing the MP4 deadline pacer will place between
/// two consecutive bundles when it has fallen behind schedule.
///
/// Only ever applies to a backlog — when the pacer is meeting its
/// deadlines the computed target is already beyond this floor and the
/// clamp is a no-op. It bounds the drain rate of a backlog to roughly
/// 1316 B / 25 µs ≈ 420 Mbps, far above any real file bitrate but far
/// below the memcpy-rate flood an unclamped past-deadline run produces.
/// The point is to keep a recovery bounded, not to pace normally.
const MIN_BUNDLE_SPACING_NS: u64 = 25_000;

/// How far behind this thread's clock an explicit deadline schedule may
/// fall before it is re-based onto the present rather than drained at
/// [`MIN_BUNDLE_SPACING_NS`].
///
/// Legitimate lateness is bounded by the producer's lead, itself bounded by
/// [`PACER_QUEUE_CAP`] (16) messages of content — tens of milliseconds at
/// any real rate. Half a second is therefore unambiguous evidence of a
/// clock step or a producer stall, not of ordinary scheduling jitter.
const MAX_DEADLINE_LATENESS_NS: u64 = 500_000_000;

/// Ceiling on how fast a behind-schedule deadline stream may drain, as a
/// multiple of the content's own rate.
///
/// The point of a floor here is not to stop the pacer catching up — it must
/// be able to, or lateness is permanent — but to stop it catching up at
/// memcpy rate. 2× clears a per-PCR-interval snap-back inside the next
/// interval while keeping the peak within a receiver's jitter budget.
const MAX_CATCHUP_FACTOR: u64 = 2;

/// The mirror bound: how far into the future an explicit deadline may sit
/// before it is treated as a source discontinuity rather than a schedule.
///
/// Without it the pacer sleeps out the whole jump and playout freezes for
/// its duration, invisibly — `late_ms` is a saturating subtract, so running
/// early reports 0 and `media_player_pacer_lagging` never latches.
/// Generous relative to the ~16-message producer lead because
/// `play_ts_file` now re-epochs on a PCR step of 500 ms, which is the
/// precise guard; this is the backstop for everything that misses.
const MAX_DEADLINE_LOOKAHEAD_NS: u64 = 1_000_000_000;

/// Apply [`run_paced_emitter`]'s accumulated re-base offset to one deadline.
///
/// Saturating in both directions and floored at 0 — the offset is a signed
/// nanosecond correction against a `CLOCK_TAI` absolute, and a large
/// negative shift on an early deadline must not wrap.
fn shift_deadline(deadline_ns: u64, shift_ns: i64) -> u64 {
    (deadline_ns as i64).saturating_add(shift_ns).max(0) as u64
}

/// Pacer falls behind its own computed wall-clock schedule by at least this
/// much before we latch `media_player_pacer_lagging`. `run_paced_emitter`
/// (SCHED_FIFO / CLOCK_TAI) normally tracks its target within microseconds —
/// hundreds of ms of accumulated lateness means the producer is handing the
/// pacer content faster than the paced bitrate can drain it, i.e. a burst.
const PACER_LATE_WARN_MS: u64 = 250;
/// Hysteresis: lateness must fall back to at most this before the latch
/// clears and `media_player_pacer_recovered` fires. Prevents flapping while
/// lateness oscillates around the warn threshold.
const PACER_LATE_CLEAR_MS: u64 = 100;

/// Check the pacer-lateness latch and fire `media_player_pacer_lagging` /
/// `media_player_pacer_recovered` on a transition. Cheap (a few atomic
/// loads) — safe to call from the hot emit path; the event send itself is
/// edge-triggered so it only does real work on a state change.
fn poll_pacer_lateness_latch(session: &PlayerSession<'_>) {
    let late_ms = session.media_stats.pacer_lateness_current_ms.load(Ordering::Relaxed);
    let was_lagging = session.media_stats.pacer_lagging.load(Ordering::Relaxed);
    if !was_lagging && late_ms >= PACER_LATE_WARN_MS {
        session.media_stats.pacer_lagging.store(true, Ordering::Relaxed);
        session
            .media_stats
            .state
            .store(media_player_state::STALLED, Ordering::Relaxed);
        session.events.emit_flow_with_details(
            EventSeverity::Warning,
            category::FLOW,
            format!(
                "Media-player input '{}': output pacer falling behind schedule ({late_ms} ms late) — \
                 likely a large/bursty compressed sample outpacing the paced bitrate",
                session.input_id
            ),
            session.flow_id,
            serde_json::json!({
                "error_code": "media_player_pacer_lagging",
                "flow_id": session.flow_id,
                "input_id": session.input_id,
                "pacer_lateness_ms": late_ms,
                "pacer_queue_depth": session.media_stats.pacer_queue_depth.load(Ordering::Relaxed),
                "largest_video_sample_bytes": session
                    .media_stats
                    .largest_video_sample_bytes
                    .load(Ordering::Relaxed),
            }),
        );
    } else if was_lagging && late_ms <= PACER_LATE_CLEAR_MS {
        session.media_stats.pacer_lagging.store(false, Ordering::Relaxed);
        session
            .media_stats
            .state
            .store(media_player_state::PLAYING, Ordering::Relaxed);
        session.events.emit_flow_with_details(
            EventSeverity::Info,
            category::FLOW,
            format!(
                "Media-player input '{}': output pacer caught back up to schedule",
                session.input_id
            ),
            session.flow_id,
            serde_json::json!({
                "error_code": "media_player_pacer_recovered",
                "flow_id": session.flow_id,
                "input_id": session.input_id,
                "pacer_lateness_ms": late_ms,
            }),
        );
    }
}

/// OS-thread pacer body. Sleeps on absolute CLOCK_TAI deadlines via
/// `clock_nanosleep(TIMER_ABSTIME)` and emits each bundle onto
/// `broadcast_tx`. Single anchor for the file's lifetime — drift is
/// determined by `bitrate_bps` accuracy, not by per-sleep slip, because
/// each target is computed independently from `iter_start_wall +
/// bytes_emitted * 8 / bitrate_bps`. Bitrate updates re-anchor
/// `iter_start_wall` against the current wallclock so the next bundle's
/// target lands sensibly close to "now" rather than bursting forward or
/// backward.
fn run_paced_emitter(
    thread_name: String,
    rx: std::sync::mpsc::Receiver<PacerMsg>,
    broadcast_tx: tokio::sync::broadcast::Sender<RtpPacket>,
    initial_bitrate_bps: u64,
    cancel: tokio_util::sync::CancellationToken,
    stats: Arc<MediaPlayerStats>,
) {
    let sched_fifo = crate::util::runtime_diag::apply_sched_fifo(&thread_name, 50);
    let mut bitrate_bps: u64 = initial_bitrate_bps.max(1);
    let mut bytes_emitted: u64 = 0;
    // Incremental target tracking — each bundle's target is the previous
    // target plus `bundle_size * 8 / bitrate_bps`. No global `iter_start`
    // anchor; bitrate changes affect *future* inter-bundle spacing
    // without retroactively shifting the entire schedule. That avoids
    // two failure modes a global-anchor design suffers from:
    //   - re-anchoring on every PCR-noise step propagates `clock_gettime`
    //     slip into each anchor → sustained -1700 ppm drift on SCHED_OTHER
    //     (the user's 2026-05-11 testbed)
    //   - re-anchoring only on > 5 % changes leaves smaller (1-4 %)
    //     refinements to shift targets retroactively, producing a
    //     mini-burst on every refinement as queued bundles' targets
    //     land slightly in the past
    let initial_now = crate::engine::wire_emit::monotonic_now_ns();
    // Preroll 50 ms so the first bundle has a brief warm-up before
    // emission — matches `wire_emit::PREROLL_NS`. Mostly cosmetic for
    // a media-player flow but keeps the first-bundle wallclock in the
    // future at startup so `clock_nanosleep` waits properly.
    let mut next_target_wall: u64 = initial_now.saturating_add(50_000_000);
    // Last deadline actually emitted at, in MP4 sample-anchored mode.
    // Floors each subsequent deadline so a clock step or a producer
    // stall cannot collapse a backlog into a zero-spacing burst — see
    // the clamp in the deadline branch below. Seeded so the very first
    // bundle is never held back.
    let mut last_emitted_ns: u64 = initial_now;
    // Signed correction applied to every explicit deadline, so a schedule
    // that has drifted grossly from this thread's clock is re-based **once**
    // and keeps its relative spacing thereafter. Zero in the common case.
    let mut explicit_shift_ns: i64 = 0;
    tracing::info!(
        "media-pacer '{}': starting (bitrate_initial={} bps, sched_fifo={})",
        thread_name,
        bitrate_bps,
        sched_fifo
    );

    loop {
        if cancel.is_cancelled() {
            break;
        }
        let msg = match rx.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(m) => m,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // Mirror the producer-side increment in `emit_to_pacer` — this
        // message just left the hand-off queue.
        stats.pacer_queue_depth.fetch_sub(1, Ordering::Relaxed);

        // Two timing modes, selected per-message. A TS thread sees BOTH in
        // sequence — byte-rate until the first PCR, deadlines after — so
        // nothing may assume one mode per thread.
        //
        // The rate is refreshed for both, because the deadline branch needs
        // it too: its emission floor is derived from the content's own rate,
        // not from a fixed spacing.
        if msg.bitrate_bps != 0 {
            bitrate_bps = msg.bitrate_bps;
        }
        let content_bytes = if msg.content_src_bytes != 0 {
            msg.content_src_bytes
        } else {
            BUNDLE_SIZE as u64
        };
        // How long this message's content actually lasts on the wire. The
        // floor below never lets the pacer emit faster than this, so a
        // backlog drains at the source's own rate instead of at whatever
        // `MIN_BUNDLE_SPACING_NS` happens to allow.
        let content_period_ns = content_bytes
            .saturating_mul(8_000_000_000)
            / bitrate_bps.max(1);
        let target_ns = if let Some(explicit) = msg.target_ns {
            // ── MP4 sample-anchored mode ──────────────────────────────────
            // The producer computed this deadline from the sample
            // presentation timeline against a fixed `epoch_ns`.
            //
            // Clamp it forward against the last emission, for the same
            // reason the byte-rate branch below clamps against `now`:
            // without this, ANY event that puts a run of deadlines in
            // the past makes the pacer emit them back-to-back with zero
            // sleep — dumping content at memcpy rate. Two realistic
            // triggers:
            //
            //   * `monotonic_now_ns()` reads CLOCK_TAI, which despite
            //     the name is steppable (chrony `makestep` after a DHCP
            //     settle, or phc2sys stepping the system clock — both
            //     documented on these edges). A forward step of X
            //     instantly retires every deadline up to `epoch + X`.
            //   * producer stalls — a slow transcode or post-process in
            //     `emit_to_pacer`, or a preroll too short for the first
            //     IDR's mux — leave a backlog of past deadlines that all
            //     fire at once when the producer catches up.
            //
            // Bursting the remainder of a file at memcpy rate is exactly
            // the overflow this pacer exists to prevent (issue #67), so
            // an unguarded deadline branch reintroduces the bug it fixes.
            //
            // The clamp preserves the schedule whenever it is being met
            // (the common case: `explicit` is already >= the floor, so
            // this is a no-op) and degrades to nominal spacing when it
            // is not, instead of collapsing to zero spacing.
            //
            // ── The floor alone does NOT deliver what the paragraph above
            // claims. `MIN_BUNDLE_SPACING_NS` bounds the spacing between
            // consecutive bundles, not the schedule's lateness against the
            // clock, and 25 µs per 1316-byte bundle is ~421 Mbps — two
            // orders of magnitude above any content rate. So a backlog
            // still drains as a burst, just a floor-rated one: a forward
            // CLOCK_TAI step of X retires X worth of deadlines and dumps
            // them in X/42 000 of the time. On a PTP edge that is not even
            // a fault — the kernel's `tai_offset` starts at 0 and jumps
            // ~37 s the moment chrony or ptp4l sets it, which would dump
            // ~47 MB in under a second into the very decoder queue whose
            // overrun this pacer exists to prevent.
            //
            // The byte-rate branch below never had this problem because it
            // re-anchors on `now` every message (`t.max(now)`). The
            // deadline branch has no `now` term at all, so add the missing
            // one: when the schedule has drifted grossly in either
            // direction, re-base it onto the present and carry that shift
            // forward, so relative spacing is preserved and the drift is
            // paid once rather than per bundle. Within tolerance the shift
            // stays 0 and the schedule is exactly as the producer computed
            // it.
            let now = crate::engine::wire_emit::monotonic_now_ns();
            let shifted = shift_deadline(explicit, explicit_shift_ns);
            let rebased = if now.saturating_sub(shifted) > MAX_DEADLINE_LATENESS_NS
                || shifted.saturating_sub(now) > MAX_DEADLINE_LOOKAHEAD_NS
            {
                explicit_shift_ns = (now as i64).saturating_sub(explicit as i64);
                tracing::warn!(
                    "media-player pacer: deadline schedule re-based onto now \
                     (was {} ms {}) — clock step, producer stall or source discontinuity",
                    now.abs_diff(shifted) / 1_000_000,
                    if shifted < now { "late" } else { "ahead" },
                );
                now
            } else {
                shifted
            };
            // Floor at the content's own duration, not at a flat 25 µs.
            // `MIN_BUNDLE_SPACING_NS` is ~421 Mbps for a 1316-byte bundle,
            // three orders above any real rate, so it bounds nothing that
            // matters: measured on a VBR asset it let 18 % of datagrams
            // leave back-to-back in runs of up to 19, peaking at 40 Mbps in
            // a 10 ms window against a 3.5 Mbps nominal. The cause is
            // structural, not exceptional — the rate estimate is a 2 s
            // window applied to a ~40 ms interpolation, so within every PCR
            // interval the deadline drifts and then snaps back at the
            // re-anchor, and each snap leaves a backlog. Draining at the
            // content rate absorbs it smoothly; the re-base above is what
            // stops a genuinely large debt from being carried forever.
            // Halved, so the pacer may run at up to `MAX_CATCHUP_FACTOR` ×
            // nominal while it is behind. Flooring at exactly nominal is the
            // obvious thing and is wrong: lateness then becomes permanent —
            // measured, the schedule accreted ~500 ms every ~10 s on a VBR
            // asset (the rate estimate is a trailing window, so the floor
            // spaces slightly wider than the source's true instantaneous
            // rate) and could only ever shed it by re-basing, which means
            // playout runs slow between re-bases. A bounded catch-up absorbs
            // both that and the per-interval snap-back without ever
            // approaching the memcpy rate the flat floor allowed.
            let floor = last_emitted_ns.saturating_add(
                (content_period_ns / MAX_CATCHUP_FACTOR).max(MIN_BUNDLE_SPACING_NS),
            );
            let clamped = rebased.max(floor);
            last_emitted_ns = clamped;
            clamped
        } else {
            // ── Byte-rate mode (TS passthrough) ───────────────────────────
            // Bitrate refinement piggybacks on every bundle so the OS thread
            // tracks the producer's view of the file rate even when the
            // bundle channel is steady-state full (hoisted above, since the
            // deadline branch derives its floor from the same rate). Updates
            // affect FUTURE inter-bundle spacing only; the next target is the
            // previous target plus the new bundle period. No retroactive
            // shift of queued targets, so a rate refinement never bursts.
            //
            // `content_period_ns` — also hoisted — is this message's own
            // duration, paced by the SOURCE content it represents rather than
            // a fixed `BUNDLE_SIZE`. In passthrough `content_src_bytes ==
            // BUNDLE_SIZE` (1 message per source bundle) so behaviour is
            // unchanged; with an input transcoder the count carries any
            // buffered-then-merged source bundles, so the file plays at true
            // 1.0x instead of ~2 % fast.
            bytes_emitted = bytes_emitted.saturating_add(content_bytes);
            let bundle_period_ns = content_period_ns;
            let t = next_target_wall;
            // Advance the running target for the next bundle. If the actual
            // fire wallclock catches up to (or passes) `next_target_wall`
            // — e.g. the channel has been silent for a while and the OS
            // thread had nothing to send — anchor forward from "now" so the
            // pacer doesn't burst through a backlog of past targets when a
            // bundle eventually lands.
            let now = crate::engine::wire_emit::monotonic_now_ns();
            next_target_wall = t.max(now).saturating_add(bundle_period_ns);
            t
        };
        #[cfg(test)]
        pacer_trace::record(&thread_name, target_ns, &msg.pkt.data);
        // How far the pacer has already fallen behind this bundle's own
        // deadline, in ms. `0` when on schedule or running ahead. The
        // closest signal the media player has to "am I keeping up with the
        // file's own timeline" — see `MediaPlayerStats` doc comment.
        let now_check = crate::engine::wire_emit::monotonic_now_ns();
        let late_ms = now_check.saturating_sub(target_ns) / 1_000_000;
        stats.record_pacer_lateness_ms(late_ms);
        crate::engine::wire_emit::sleep_until_monotonic_ns(target_ns);
        // `broadcast.send` is non-blocking — slow subscribers count
        // against their own `packets_dropped`, never the producer.
        // Failure means no subscribers; not fatal, continue draining
        // the queue so backpressure stays released for the async
        // producer.
        //
        // Stamp `recv_time_us` here (not in the async producer) so the
        // downstream `output_latency_us` metric measures the wire_emit-
        // side wait only — i.e. the same thing it measured before the
        // OS-thread pacer landed. Without this, the OS-thread queue
        // depth shows up as a ~20 ms latency increase even though
        // wire-side timing is unchanged.
        let mut out_pkt = msg.pkt;
        out_pkt.recv_time_us = crate::util::time::now_us();
        let _ = broadcast_tx.send(out_pkt);
    }
    // Zero the hand-off gauge on the way out. The loop can break on
    // cancellation with messages still queued, and each of those was
    // counted by the producer's `fetch_add` but never reaches the
    // matching `fetch_sub` above. `MediaPlayerStats` outlives any single
    // pacer thread (it spans the whole input, while a thread is spawned
    // per source), so a playlist cycling sources under repeated
    // cancellation would otherwise accumulate phantom depth until the
    // reported value stopped meaning anything.
    stats.pacer_queue_depth.store(0, Ordering::Relaxed);
    tracing::info!("media-pacer '{}': exited", thread_name);
}

/// Re-permute the play order when a commit wraps the playlist back to its
/// first slot.
///
/// The legacy sequential loop rebuilds and re-shuffles `order` on every pass,
/// which is what `MediaPlayerInputConfig::shuffle` documents ("randomise the
/// playback order each time the playlist starts") and what the manager's own
/// help text and AI knowledge base promise. The controller path drew its
/// permutation once before its loop, so a shuffled playlist repeated one fixed
/// rotation for the life of the flow — and because `operator_control` defaults
/// on, every existing `shuffle: true` config inherited that on upgrade with no
/// config change and no event.
///
/// `new_index == 0` identifies the wrap unambiguously: from any other slot the
/// natural successor and an operator `Next` both move forward, so index 0 is
/// only ever reached by wrapping off the end.
fn reshuffle_on_wrap(
    config: &MediaPlayerInputConfig,
    order: &mut [usize],
    cr: &transition::CommitResult,
) {
    if config.shuffle && order.len() > 1 && cr.new_index == 0 {
        shuffle_indices(order);
    }
}

// ── Order-shuffle helper ────────────────────────────────────────────────

fn shuffle_indices(order: &mut [usize]) {
    use rand::seq::SliceRandom;
    let mut rng = rand::rng();
    order.shuffle(&mut rng);
}

/// Test-only record of the deadline the OS-thread pacer sleeps to for each
/// message, per pacer thread (`media-pacer-<file name>`), for the threads a
/// test asked to watch. Lets a test assert the schedule itself instead of
/// receive-time wall stamps, which carry whatever scheduling stall a
/// loaded test run adds.
#[cfg(test)]
pub(super) mod pacer_trace {
    use std::collections::HashMap;
    use std::sync::Mutex;

    type Trace = Vec<(u64, bytes::Bytes)>;
    static TRACES: Mutex<Option<HashMap<String, Trace>>> = Mutex::new(None);

    /// Start recording the pacer thread named `thread`.
    pub fn watch(thread: &str) {
        let mut t = TRACES.lock().unwrap();
        t.get_or_insert_with(HashMap::new).insert(thread.to_string(), Vec::new());
    }

    pub(super) fn record(thread: &str, target_ns: u64, data: &bytes::Bytes) {
        let mut t = TRACES.lock().unwrap();
        if let Some(v) = t.as_mut().and_then(|m| m.get_mut(thread)) {
            v.push((target_ns, data.clone()));
        }
    }

    /// `(deadline ns, message bytes)` in emission order; stops recording.
    pub fn take(thread: &str) -> Trace {
        let mut t = TRACES.lock().unwrap();
        t.as_mut().and_then(|m| m.remove(thread)).unwrap_or_default()
    }
}

#[cfg(test)]
mod ts_pacing_tests {
    //! The PCR-anchored TS pacing scheme reduces to three pure decisions —
    //! what deadline a bundle gets, whether a PCR step is the source's own
    //! clock or a discontinuity, and how a drifted schedule is re-based.
    //! All three decide when bytes hit the wire, so they are pinned here
    //! rather than left to a hardware soak to notice.
    use super::{
        pcr_deadline_ns, shift_deadline, ts_bundle_deadline, MAX_DEADLINE_LATENESS_NS,
        MAX_DEADLINE_LOOKAHEAD_NS, PCR_STEP_DISCONTINUITY_27MHZ,
    };

    /// No PCR seen yet, or a TS that carries none at all: the pacer must
    /// stay in byte-rate mode rather than be handed a bogus absolute.
    #[test]
    fn no_anchor_means_no_deadline() {
        assert_eq!(ts_bundle_deadline(None, 0, 4_000_000), None);
        assert_eq!(ts_bundle_deadline(None, 999_999, 4_000_000), None);
    }

    /// Within one PCR interval the deadline is linear in bytes emitted.
    /// 1316 B at 4 Mbps is 2.632 ms of content.
    #[test]
    fn deadline_interpolates_linearly_within_the_interval() {
        let base = 1_000_000_000;
        assert_eq!(ts_bundle_deadline(Some(base), 0, 4_000_000), Some(base));
        assert_eq!(
            ts_bundle_deadline(Some(base), 1316, 4_000_000),
            Some(base + 2_632_000),
        );
        assert_eq!(
            ts_bundle_deadline(Some(base), 2632, 4_000_000),
            Some(base + 5_264_000),
        );
    }

    /// A zero or absurd rate must not divide by zero or throw the deadline
    /// decades out; the clamp is the estimator's own lower sanity bound.
    #[test]
    fn an_absurd_rate_is_clamped_not_trusted() {
        let base = 1_000_000_000;
        assert_eq!(
            ts_bundle_deadline(Some(base), 1316, 0),
            ts_bundle_deadline(Some(base), 1316, 100_000),
            "a zero rate must clamp to the same floor as the minimum sane rate",
        );
        // 1316 B at the 100 kbps floor = 105.28 ms — large, but bounded.
        assert_eq!(
            ts_bundle_deadline(Some(base), 1316, 1),
            Some(base + 105_280_000),
        );
    }

    /// The re-base offset is applied saturating and floored at zero — it is
    /// a signed correction against a CLOCK_TAI absolute and must never wrap
    /// a small deadline into the far future.
    #[test]
    fn shifting_a_deadline_saturates_instead_of_wrapping() {
        assert_eq!(shift_deadline(1_000, 500), 1_500);
        assert_eq!(shift_deadline(1_000, -500), 500);
        assert_eq!(shift_deadline(1_000, -5_000), 0, "must floor, not wrap");
        // A real CLOCK_TAI absolute is ~1.78e18 ns, with ample i64 headroom.
        // The largest realistic shift is the kernel's `tai_offset` settling
        // from 0 to ~37 s, in either direction.
        let tai_now = 1_780_000_000_000_000_000u64;
        assert_eq!(
            shift_deadline(tai_now, 37_000_000_000),
            tai_now + 37_000_000_000,
        );
        assert_eq!(
            shift_deadline(tai_now, -37_000_000_000),
            tai_now - 37_000_000_000,
        );
    }

    /// The bounds must sit above any legitimate producer lead
    /// (`PACER_QUEUE_CAP` = 16 messages, tens of ms) and far below the
    /// multi-second jumps they exist to catch — otherwise they either trip
    /// constantly or never.
    #[test]
    fn rebase_bounds_bracket_the_legitimate_producer_lead() {
        let generous_lead_ns = 16 * 10_000_000u64; // 16 bundles @ 10 ms
        assert!(MAX_DEADLINE_LATENESS_NS > generous_lead_ns);
        assert!(MAX_DEADLINE_LOOKAHEAD_NS > generous_lead_ns);
        const { assert!(MAX_DEADLINE_LOOKAHEAD_NS < 2_000_000_000) };
    }

    /// A PCR step is judged against the previous PCR, not the epoch: the
    /// boundary is what separates "the source's clock advanced" from "the
    /// source spliced". `true` when `pcr` after `prev` paces on from the
    /// epoch rather than starting a new one at "now" (7 s).
    fn continuous(prev: u64, pcr: u64) -> bool {
        let (mut span, mut epoch) = (0u64, Some(1_000));
        let _ = pcr_deadline_ns(prev, None, &mut span, &mut epoch, 1_000);
        pcr_deadline_ns(pcr, Some(prev), &mut span, &mut epoch, 7_000_000_000) != 7_000_000_000
    }

    #[test]
    fn an_ordinary_pcr_advance_is_continuous() {
        // MPEG-TS mandates a PCR at least every 100 ms; 40 ms is typical.
        assert!(continuous(27_000_000, 27_000_000 + 27_000 * 40));
        assert!(continuous(27_000_000, 27_000_000 + 27_000 * 100));
        // Exactly at the bound is still accepted.
        assert!(continuous(
            27_000_000,
            27_000_000 + PCR_STEP_DISCONTINUITY_27MHZ as u64
        ));
    }

    /// The case that made a forward splice freeze playout for its whole
    /// duration: a jump must re-epoch, never become a deadline.
    #[test]
    fn a_forward_splice_is_a_discontinuity() {
        assert!(!continuous(27_000_000, 27_000_000 + 27_000_000 * 2));
        assert!(!continuous(27_000_000, 27_000_000 + 27_000_000 * 1200));
    }

    #[test]
    fn a_backward_step_is_a_discontinuity() {
        assert!(!continuous(27_000_000 * 10, 27_000_000));
        assert!(!continuous(27_000_000 * 10, 27_000_000 * 10 - 27_000));
    }

    /// The PCR's own wrap (every 26.5 h, 2^33 × 300 ticks) paces straight
    /// on: the deadline after it is the one before plus the step. The step
    /// and the span from the epoch were plain u64 differences, so the wrap
    /// read as a backward splice and the pacer re-epoched at "now" — a burst
    /// or a pause of up to the producer's lead once a day.
    #[test]
    fn the_pcr_wrap_paces_straight_on() {
        let m = crate::engine::ts_parse::PCR_MODULUS_27MHZ;
        assert!(continuous(m - 27_000 * 20, 27_000 * 20));
        let (mut span, mut epoch) = (0u64, None);
        let first = m - 27_000 * 70;
        assert_eq!(pcr_deadline_ns(first, None, &mut span, &mut epoch, 5_000), 5_000);
        let mut last = first;
        for k in 1..=5u64 {
            let pcr = (first + k * 40 * 27_000) % m;
            let at = pcr_deadline_ns(pcr, Some(last), &mut span, &mut epoch, 99_000_000_000);
            assert_eq!(at, 5_000 + k * 40_000_000, "PCR {k}, the wrap between 1 and 2");
            last = pcr;
        }
    }

    /// The head scan's rate is measured across the PCR's wrap too: a plain
    /// u64 difference read the span as ~2^64 and gave no rate at all.
    #[test]
    fn the_head_bitrate_is_measured_across_the_pcr_wrap() {
        let m = crate::engine::ts_parse::PCR_MODULUS_27MHZ;
        let mut head = Vec::new();
        // A PCR every 40 ms, 99 payload packets between: 18 612 B / 40 ms.
        for k in 0..10u64 {
            let pcr = (m - 27_000 * 200 + k * 40 * 27_000) % m;
            head.extend_from_slice(&crate::engine::ts_parse::pcr_only_packet(0x100, 0, pcr, false));
            for _ in 0..99 {
                head.extend_from_slice(&super::TS_NULL_PACKET);
            }
        }
        assert_eq!(super::scan_head_bitrate(&head, 188), Some(100 * 188 * 8 * 25));
    }

    /// A long asset must NOT be called discontinuous merely for having
    /// played a while — the defect in judging span-from-epoch instead of
    /// step-from-previous.
    #[test]
    fn a_multi_hour_asset_stays_continuous() {
        let two_hours = 27_000_000u64 * 3600 * 2;
        assert!(continuous(two_hours, two_hours + 27_000 * 40));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal `PlayerSession` for exercising free functions that only
    /// touch `media_stats` / `events` / `flow_id` / `input_id` — doesn't
    /// need a real file, transcoder, or broadcast receiver.
    type SessionHarnessParts = (
        broadcast::Sender<RtpPacket>,
        Arc<FlowStatsAccumulator>,
        CancellationToken,
        SpliceContinuity,
        Option<crate::engine::input_transcode::InputTranscoder>,
        EventSender,
        tokio::sync::mpsc::Receiver<crate::manager::events::Event>,
        Arc<MediaPlayerStats>,
    );

    fn test_session_harness() -> SessionHarnessParts {
        let (tx, _rx) = broadcast::channel::<RtpPacket>(16);
        let stats = Arc::new(FlowStatsAccumulator::new(
            "test-flow".into(),
            "test-flow-name".into(),
            "media_player".into(),
        ));
        let cancel = CancellationToken::new();
        let cont = SpliceContinuity::default();
        let transcoder = None;
        let (events, events_rx) = crate::manager::events::event_channel();
        let media_stats = Arc::new(MediaPlayerStats::default());
        (tx, stats, cancel, cont, transcoder, events, events_rx, media_stats)
    }

    #[test]
    fn pacer_lateness_latch_fires_lagging_then_recovered() {
        let (tx, stats, cancel, mut cont, mut transcoder, events, mut events_rx, media_stats) =
            test_session_harness();
        let mut seq_num: u16 = 0;
        let mut post = None;
        let mut demux_cache = DemuxCacheField::default();
        let session = PlayerSession {
            seq_num: &mut seq_num,
            per_input_tx: &tx,
            stats: &stats,
            cancel: &cancel,
            cont: &mut cont,
            transcoder: &mut transcoder,
            pid_overrides: None,
            post: &mut post,
            bundle_size: BUNDLE_SIZE,
            pcr_deadlines: true,
            media_stats: &media_stats,
            events: &events,
            flow_id: "test-flow",
            input_id: "test-input",
            demux_cache: &mut demux_cache,
        };

        // Below the warn threshold: no transition, no event.
        media_stats.pacer_lateness_current_ms.store(50, Ordering::Relaxed);
        poll_pacer_lateness_latch(&session);
        assert!(!media_stats.pacer_lagging.load(Ordering::Relaxed));
        assert!(events_rx.try_recv().is_err(), "must not fire below the warn threshold");

        // Crosses the warn threshold: latches lagging, fires Warning with
        // the stable error_code.
        media_stats.pacer_lateness_current_ms.store(300, Ordering::Relaxed);
        poll_pacer_lateness_latch(&session);
        assert!(media_stats.pacer_lagging.load(Ordering::Relaxed));
        assert_eq!(
            media_stats.state.load(Ordering::Relaxed),
            media_player_state::STALLED
        );
        let ev = events_rx.try_recv().expect("must fire on warn-threshold crossing");
        assert_eq!(ev.severity, EventSeverity::Warning);
        assert_eq!(
            ev.details.as_ref().and_then(|d| d["error_code"].as_str()),
            Some("media_player_pacer_lagging")
        );

        // Still lagging (between clear and warn thresholds): latch holds,
        // no duplicate event.
        media_stats.pacer_lateness_current_ms.store(150, Ordering::Relaxed);
        poll_pacer_lateness_latch(&session);
        assert!(media_stats.pacer_lagging.load(Ordering::Relaxed));
        assert!(events_rx.try_recv().is_err(), "latch must not re-fire while still lagging");

        // Drops at/below the clear threshold: latch clears, fires Info
        // recovered event.
        media_stats.pacer_lateness_current_ms.store(0, Ordering::Relaxed);
        poll_pacer_lateness_latch(&session);
        assert!(!media_stats.pacer_lagging.load(Ordering::Relaxed));
        assert_eq!(
            media_stats.state.load(Ordering::Relaxed),
            media_player_state::PLAYING
        );
        let ev = events_rx.try_recv().expect("must fire on recovery");
        assert_eq!(ev.severity, EventSeverity::Info);
        assert_eq!(
            ev.details.as_ref().and_then(|d| d["error_code"].as_str()),
            Some("media_player_pacer_recovered")
        );
    }

    #[test]
    fn pcr_parser_decodes_known_packet() {
        // Adaptation field with PCR base = 1, ext = 0 → 27 MHz value 300.
        let mut pkt = [0u8; TS_PACKET];
        pkt[0] = SYNC_BYTE;
        pkt[3] = 0b00100000; // adaptation_field_control = 10
        pkt[4] = 7; // af_len
        pkt[5] = 0x10; // PCR flag
        // base = 1 → byte 9 = 0x80 (low bit of base shifts into bit 7)
        pkt[6] = 0;
        pkt[7] = 0;
        pkt[8] = 0;
        pkt[9] = 0;
        pkt[10] = 0x80;
        pkt[11] = 0;
        let pcr = extract_pcr_27mhz(&pkt).expect("must parse PCR");
        assert_eq!(pcr, 300, "base=1, ext=0 → 1*300+0 = 300");
    }

    #[test]
    fn pcr_parser_skips_packets_without_pcr() {
        let mut pkt = [0u8; TS_PACKET];
        pkt[0] = SYNC_BYTE;
        pkt[3] = 0b00010000; // payload only
        assert!(extract_pcr_27mhz(&pkt).is_none());
    }

    #[test]
    fn shuffle_preserves_indices() {
        let mut a = vec![0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9];
        shuffle_indices(&mut a);
        a.sort();
        assert_eq!(a, (0..10).collect::<Vec<_>>());
    }

    #[test]
    fn resolve_media_path_rejects_traversal() {
        assert!(resolve_media_path("../etc/passwd").is_err());
        assert!(resolve_media_path("foo/bar").is_err());
        assert!(resolve_media_path("foo\\bar").is_err());
        assert!(resolve_media_path("good-name.ts").is_ok());
    }

    #[test]
    fn classify_io_not_found_is_missing() {
        let io = std::io::Error::from(std::io::ErrorKind::NotFound);
        let err = anyhow::Error::from(io).context("open /tmp/nope.ts");
        assert_eq!(classify_playback_error(&err), "media_player_source_missing");
    }

    #[test]
    fn classify_io_permission_denied_is_missing() {
        let io = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let err = anyhow::Error::from(io).context("open /root/locked.ts");
        assert_eq!(classify_playback_error(&err), "media_player_source_missing");
    }

    #[test]
    fn classify_io_invalid_data_is_unsupported() {
        let io = std::io::Error::from(std::io::ErrorKind::InvalidData);
        let err = anyhow::Error::from(io).context("read foo.mp4");
        assert_eq!(classify_playback_error(&err), "media_player_source_unsupported");
    }

    #[test]
    fn classify_other_io_is_render_failed() {
        let io = std::io::Error::from(std::io::ErrorKind::TimedOut);
        let err = anyhow::Error::from(io).context("read foo.ts");
        assert_eq!(classify_playback_error(&err), "media_player_source_render_failed");
    }

    #[test]
    fn classify_no_sync_byte_is_unsupported() {
        let err = anyhow!(
            "TS file has no sync byte in 1 MiB of slop — file is not MPEG-TS or is severely corrupt"
        );
        assert_eq!(classify_playback_error(&err), "media_player_source_unsupported");
    }

    #[test]
    fn classify_fragmented_mp4_is_unsupported() {
        let err = anyhow!(
            "fragmented MP4 (fMP4 / moof) is not supported by the media player: /media/clip.mp4 \
             stores its coded frames in movie-fragment boxes the demuxer cannot address"
        );
        assert_eq!(classify_playback_error(&err), "media_player_source_unsupported");
    }

    #[test]
    fn classify_feature_gate_is_codec_unsupported() {
        let err = anyhow!(
            "media-player MP4 source requires the 'media-codecs' and 'fdk-aac' features — rebuild the edge with those enabled, or use a pre-encoded .ts file instead"
        );
        assert_eq!(
            classify_playback_error(&err),
            "media_player_source_codec_unsupported"
        );
    }

    #[test]
    fn classify_unrecognised_falls_back_to_generic() {
        let err = anyhow!("something we did not anticipate");
        assert_eq!(classify_playback_error(&err), "media_player_source_failed");
    }

    // ── Smooth-splice helpers ───────────────────────────────────────────

    /// Build a minimal 188-byte TS packet with PID + payload-flag set so
    /// `rewrite_cc` can be tested in isolation.
    fn ts_payload_pkt(pid: u16) -> [u8; TS_PACKET] {
        let mut pkt = [0u8; TS_PACKET];
        pkt[0] = SYNC_BYTE;
        pkt[1] = ((pid >> 8) as u8) & 0x1F;
        pkt[2] = pid as u8;
        // afc = 01 (payload only), CC starts at 0xF (so wrap is observable)
        pkt[3] = 0x10 | 0x0F;
        pkt
    }

    #[test]
    fn rewrite_cc_advances_per_pid_independently() {
        let mut cont = SpliceContinuity::default();
        // Two different PIDs: each gets its own running CC.
        let mut a = ts_payload_pkt(0x100);
        let mut b = ts_payload_pkt(0x101);
        let mut a2 = ts_payload_pkt(0x100);

        rewrite_cc(&mut a, &mut cont).expect("video pid first emit");
        rewrite_cc(&mut b, &mut cont).expect("audio pid first emit");
        rewrite_cc(&mut a2, &mut cont).expect("video pid second emit");

        assert_eq!(a[3] & 0x0F, 0x0, "first emit on a new PID is CC=0");
        assert_eq!(b[3] & 0x0F, 0x0, "first emit on a new PID is CC=0");
        assert_eq!(a2[3] & 0x0F, 0x1, "second emit on a known PID is CC=prev+1");
    }

    #[test]
    fn rewrite_cc_skips_null_pid_and_payloadless_packets() {
        let mut cont = SpliceContinuity::default();

        // Null PID: skipped regardless of payload flag.
        let mut null_pkt = ts_payload_pkt(0x1FFF);
        assert!(rewrite_cc(&mut null_pkt, &mut cont).is_none());

        // afc = 10 (adaptation only, no payload): CC must NOT advance. The
        // first one on a PID starts the sequence with its own CC.
        let mut af_only = ts_payload_pkt(0x100);
        af_only[3] = 0x20 | 0x0F; // afc=10, original CC=15
        assert_eq!(rewrite_cc(&mut af_only, &mut cont), Some(0x0F));
        assert_eq!(af_only[3] & 0x0F, 0x0F, "low nibble untouched");
    }

    /// The file-start video gate strips the video PES it drops to their PCR
    /// carriers before any payload on the PID has gone out. Each carrier
    /// must repeat the first one's CC and the first payload packet follow
    /// it: with their source CCs they gave 12 continuity errors in the
    /// first half second of every flow start on Sky's video PID.
    #[test]
    fn af_only_carriers_before_any_payload_keep_one_cc() {
        let mut cont = SpliceContinuity::default();
        let mut ccs = Vec::new();
        for src in [8u8, 12, 13, 1, 1, 4] {
            let mut af = ts_payload_pkt(0x65);
            af[3] = 0x20 | src;
            rewrite_cc(&mut af, &mut cont);
            ccs.push(af[3] & 0x0F);
        }
        assert_eq!(ccs, vec![8; 6], "every carrier repeats the first CC");
        let mut payload = ts_payload_pkt(0x65);
        payload[3] = 0x10 | 7;
        assert_eq!(rewrite_cc(&mut payload, &mut cont), Some(9), "the payload follows it");
    }

    #[test]
    fn rewrite_cc_continues_across_pseudo_file_boundary() {
        // Simulate two consecutive `play_*_file` calls sharing the same
        // continuity state — the wire CC must be continuous across the
        // implicit boundary, even though each "file" emits packets
        // starting from the same PID with arbitrary internal CCs.
        let mut cont = SpliceContinuity::default();

        for _ in 0..18 {
            let mut p = ts_payload_pkt(0x100);
            rewrite_cc(&mut p, &mut cont);
        }
        // After 18 emits, last CC on the wire must be (18 - 1) mod 16 = 1.
        assert_eq!(*cont.last_cc.get(&0x100).unwrap(), 1);

        // "New file" — the source's internal CC happens to be 8, but
        // we keep going from 2 on the wire.
        let mut next = ts_payload_pkt(0x100);
        next[3] = 0x10 | 0x08;
        let cc = rewrite_cc(&mut next, &mut cont).unwrap();
        assert_eq!(cc, 2);
        assert_eq!(next[3] & 0x0F, 2);
    }

    #[test]
    fn rewrite_pcr_round_trip_with_zero_offset_is_a_noop() {
        let mut pkt = [0u8; TS_PACKET];
        pkt[0] = SYNC_BYTE;
        pkt[3] = 0b00100000; // afc=10 (adaptation only)
        pkt[4] = 7;
        pkt[5] = 0x10; // PCR flag
        // base = 12_345_678, ext = 234
        let base: u64 = 12_345_678;
        let ext: u64 = 234;
        pkt[6] = (base >> 25) as u8;
        pkt[7] = (base >> 17) as u8;
        pkt[8] = (base >> 9) as u8;
        pkt[9] = (base >> 1) as u8;
        pkt[10] = (((base & 1) as u8) << 7) | 0x7E | ((ext >> 8) as u8 & 1);
        pkt[11] = ext as u8;

        let pcr_before = extract_pcr_27mhz(&pkt).unwrap();
        let touched = rewrite_pcr_in_place(&mut pkt, 0);
        let pcr_after = extract_pcr_27mhz(&pkt).unwrap();

        assert!(touched);
        assert_eq!(pcr_before, pcr_after);
        assert_eq!(pcr_after, base * 300 + ext);
    }

    #[test]
    fn rewrite_pcr_applies_signed_offset_with_wrap() {
        let mut pkt = [0u8; TS_PACKET];
        pkt[0] = SYNC_BYTE;
        pkt[3] = 0b00110000; // afc=11 (adaptation + payload)
        pkt[4] = 7;
        pkt[5] = 0x10;
        // start at PCR_27m = 100
        pkt[6] = 0;
        pkt[7] = 0;
        pkt[8] = 0;
        pkt[9] = 0;
        pkt[10] = 0x7E; // base bit 0 = 0, ext bit 8 = 0
        pkt[11] = 100;
        // forward by 500 → 600
        rewrite_pcr_in_place(&mut pkt, 500);
        assert_eq!(extract_pcr_27mhz(&pkt).unwrap(), 600);
        // backward by 700 → wraps to PCR_RANGE - 100 (still positive)
        rewrite_pcr_in_place(&mut pkt, -700);
        const PCR_RANGE: u64 = (1u64 << 33) * 300;
        assert_eq!(extract_pcr_27mhz(&pkt).unwrap(), PCR_RANGE - 100);
    }

    #[test]
    fn rewrite_pes_timestamps_round_trips_signed_offset_through_wrap() {
        // Build a PUSI=1 video TS packet with a synthetic PES header.
        let mut pkt = [0u8; TS_PACKET];
        pkt[0] = SYNC_BYTE;
        pkt[1] = 0x40; // PUSI=1, PID=0
        pkt[2] = 0x00;
        pkt[3] = 0x10; // afc=01 (payload only)
        // PES header at byte 4
        pkt[4] = 0x00;
        pkt[5] = 0x00;
        pkt[6] = 0x01;
        pkt[7] = 0xE0; // stream_id = video
        pkt[8] = 0x00;
        pkt[9] = 0x10; // PES_packet_length (low byte; high stays 0)
        pkt[10] = 0x80; // flags1
        pkt[11] = 0xC0; // flags2: PTS+DTS present
        pkt[12] = 0x0A; // PES_header_data_length
        let pts: u64 = 90_000;
        let dts: u64 = 89_100;
        write_pes_ts_in_place(&mut pkt[13..18], pts);
        // Cheat: marker_bits not yet set on writeback; force them.
        pkt[13] = (0x03 << 4) | (pkt[13] & 0x0F);
        write_pes_ts_in_place(&mut pkt[18..23], dts);
        pkt[18] = (0x01 << 4) | (pkt[18] & 0x0F);

        // Apply +5_000_000 offset.
        let new_pts = rewrite_pes_timestamps_in_place(&mut pkt, 5_000_000).unwrap();
        assert_eq!(new_pts, pts + 5_000_000);
        assert_eq!(read_pes_ts(&pkt[13..18]), pts + 5_000_000);
        assert_eq!(read_pes_ts(&pkt[18..23]), dts + 5_000_000);

        // Wrap test: PTS near the top of the 33-bit space, plus a forward
        // offset, must wrap back into the field.
        let big_pts: u64 = (1 << 33) - 100;
        write_pes_ts_in_place(&mut pkt[13..18], big_pts);
        pkt[13] = (0x03 << 4) | (pkt[13] & 0x0F);
        write_pes_ts_in_place(&mut pkt[18..23], big_pts);
        pkt[18] = (0x01 << 4) | (pkt[18] & 0x0F);
        rewrite_pes_timestamps_in_place(&mut pkt, 200);
        // big_pts + 200 mod 2^33 = 100
        assert_eq!(read_pes_ts(&pkt[13..18]), 100);
        assert_eq!(read_pes_ts(&pkt[18..23]), 100);
    }

    #[test]
    fn rewrite_pes_timestamps_skips_non_pusi_and_padding_streams() {
        let mut cont = SpliceContinuity::default();
        let _ = &mut cont; // silence unused warning if test is reordered

        // PUSI=0: must skip.
        let mut pkt = [0u8; TS_PACKET];
        pkt[0] = SYNC_BYTE;
        pkt[1] = 0x01; // no PUSI, PID high
        pkt[3] = 0x10;
        assert!(rewrite_pes_timestamps_in_place(&mut pkt, 99).is_none());

        // PUSI=1 but stream_id=0xBE (padding): must skip.
        let mut pkt = [0u8; TS_PACKET];
        pkt[0] = SYNC_BYTE;
        pkt[1] = 0x40;
        pkt[3] = 0x10;
        pkt[4] = 0x00;
        pkt[5] = 0x00;
        pkt[6] = 0x01;
        pkt[7] = 0xBE; // padding stream
        assert!(rewrite_pes_timestamps_in_place(&mut pkt, 99).is_none());
    }

    #[test]
    fn try_set_discontinuity_indicator_lights_existing_af_flag() {
        let mut pkt = [0u8; TS_PACKET];
        pkt[0] = SYNC_BYTE;
        pkt[3] = 0b00110000; // afc=11 (adaptation + payload)
        pkt[4] = 7;
        pkt[5] = 0x10; // PCR flag set, disc-indicator clear
        assert!(try_set_discontinuity_indicator(&mut pkt));
        assert_eq!(pkt[5] & 0x80, 0x80, "disc-indicator now set");
        assert_eq!(pkt[5] & 0x10, 0x10, "PCR flag preserved");
    }

    #[test]
    fn try_set_discontinuity_indicator_skips_payload_only_packets() {
        // afc=01 packets carry no AF — flag has nowhere to go. Must
        // return false (the caller picks a later packet).
        let mut pkt = [0u8; TS_PACKET];
        pkt[0] = SYNC_BYTE;
        pkt[3] = 0x10;
        assert!(!try_set_discontinuity_indicator(&mut pkt));
    }

    /// `detect_ts_packet_size_in_buf` recognises 188-byte canonical TS,
    /// 192-byte M2TS (4-byte timestamp prefix), and 204-byte DVB
    /// (16-byte Reed-Solomon parity suffix). Anything inconclusive
    /// falls through to 188 so the resync loop handles malformed input
    /// the same way as before.
    #[test]
    fn detect_stride_188() {
        let mut buf = vec![0xAAu8; 188 * 8];
        for i in 0..8 {
            buf[i * 188] = SYNC_BYTE;
        }
        assert_eq!(detect_ts_packet_size_in_buf(&buf), 188);
    }

    #[test]
    fn detect_stride_192_m2ts() {
        let mut buf = vec![0xAAu8; 192 * 8];
        for i in 0..8 {
            // M2TS layout: 4-byte timestamp, then sync, then 187 body bytes.
            buf[i * 192 + 4] = SYNC_BYTE;
        }
        assert_eq!(detect_ts_packet_size_in_buf(&buf), 192);
    }

    #[test]
    fn detect_stride_204_dvb() {
        let mut buf = vec![0xAAu8; 204 * 8];
        for i in 0..8 {
            // DVB layout: sync + 187 body, then 16 parity bytes (suffix).
            buf[i * 204] = SYNC_BYTE;
        }
        assert_eq!(detect_ts_packet_size_in_buf(&buf), 204);
    }

    #[test]
    fn detect_stride_falls_back_to_188_on_garbage() {
        let buf = vec![0xAAu8; 1024];
        assert_eq!(detect_ts_packet_size_in_buf(&buf), 188);
    }

    #[test]
    fn detect_stride_rejects_lone_sync_byte() {
        // A single 0x47 in random data must not be misclassified as 188.
        let mut buf = vec![0xAAu8; 1024];
        buf[10] = SYNC_BYTE;
        assert_eq!(detect_ts_packet_size_in_buf(&buf), 188);
    }

    /// End-to-end test for 204-byte (DVB) TS playback. Builds a fixture
    /// that mirrors a professional DVB capture — every 188-byte TS packet
    /// is followed by 16 bytes of (synthetic) Reed-Solomon parity — and
    /// asserts the player drains it without losing packets and CC stays
    /// continuous (i.e. the trailer skip is correctly aligned, not just
    /// "every other packet" via the resync fallback).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn play_ts_file_handles_204_byte_dvb_packets() {
        use crate::engine::rtmp::ts_mux::TsMuxer;
        use std::collections::HashMap;
        use std::io::Write;

        // Build a 188-byte TS source first.
        let mut mux = TsMuxer::new();
        mux.set_has_video(true);
        mux.set_video_stream_type(0x1B);
        let mut ts188: Vec<u8> = Vec::new();
        for i in 0..30u64 {
            let pts = (i + 1) * 3_000;
            let dts = pts;
            let is_keyframe = i == 0;
            let nal_type: u8 = if is_keyframe { 0x65 } else { 0x41 };
            let annex_b = vec![0x00, 0x00, 0x00, 0x01, nal_type, 0xAB, 0xCD];
            for pkt in mux.mux_video(&annex_b, pts, dts, is_keyframe) {
                ts188.extend_from_slice(&pkt);
            }
        }
        assert!(ts188.len().is_multiple_of(TS_PACKET));

        // Wrap into 204-byte packets: TS188 + 16 bytes of synthetic parity.
        let mut ts204: Vec<u8> = Vec::with_capacity(ts188.len() / 188 * 204);
        for chunk in ts188.chunks(TS_PACKET) {
            ts204.extend_from_slice(chunk);
            ts204.extend_from_slice(&[0xDEu8; 16]); // any non-0x47 parity
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dvb-fixture.ts");
        std::fs::File::create(&path).unwrap().write_all(&ts204).unwrap();

        let (tx, mut rx) = broadcast::channel::<RtpPacket>(2048);
        let stats = std::sync::Arc::new(FlowStatsAccumulator::new(
            "test-flow".into(),
            "test-flow-name".into(),
            "media_player".into(),
        ));
        let cancel = CancellationToken::new();
        let mut seq_num: u16 = 0;
        let mut cont = SpliceContinuity::default();
        let (events, _events_rx) = crate::manager::events::event_channel();
        let media_stats = std::sync::Arc::new(MediaPlayerStats::default());

        cont.open_file("dvb-fixture.ts");
        let mut transcoder: Option<crate::engine::input_transcode::InputTranscoder> = None;
        let mut demux_cache = DemuxCacheField::default();
        {
            let mut session = PlayerSession {
                seq_num: &mut seq_num,
                per_input_tx: &tx,
                stats: &stats,
                cancel: &cancel,
                cont: &mut cont,
                transcoder: &mut transcoder,
                pid_overrides: None,
                post: &mut None,
                bundle_size: BUNDLE_SIZE,
                pcr_deadlines: true,
                media_stats: &media_stats,
                events: &events,
                flow_id: "test-flow",
                input_id: "test-input",
                demux_cache: &mut demux_cache,
            };
            play_ts_file(&path, None, None, &mut session).await.unwrap();
        }

        drop(tx);
        let mut bundles: Vec<RtpPacket> = Vec::new();
        while let Ok(p) = rx.try_recv() {
            bundles.push(p);
        }
        assert!(!bundles.is_empty(), "must emit at least one bundle");

        // Walk the wire and assert CC continuity on every PID. If the
        // 204→188 stride handling were broken (e.g. losing every other
        // packet via the resync fallback), CC would skip every other
        // value and trip the assertion.
        let mut last_cc: HashMap<u16, u8> = HashMap::new();
        let mut total_packets = 0usize;
        for bundle in &bundles {
            for ts_pkt in bundle.data.chunks(TS_PACKET) {
                if ts_pkt.len() != TS_PACKET || ts_pkt[0] != SYNC_BYTE {
                    continue;
                }
                total_packets += 1;
                let pid = (((ts_pkt[1] & 0x1F) as u16) << 8) | ts_pkt[2] as u16;
                let afc = (ts_pkt[3] >> 4) & 0b11;
                let has_payload = afc == 0b01 || afc == 0b11;
                if has_payload && pid != 0x1FFF {
                    let cc = ts_pkt[3] & 0x0F;
                    if let Some(&prev) = last_cc.get(&pid) {
                        let expected = (prev + 1) & 0x0F;
                        assert_eq!(
                            cc, expected,
                            "CC discontinuity on PID 0x{pid:04X} — \
                             204→188 stride handling lost a packet"
                        );
                    }
                    last_cc.insert(pid, cc);
                }
            }
        }
        // Every TS packet from the source should reach the wire. Some
        // bundles may include a partial flush so we expect ≥ source.
        let source_packet_count = ts188.len() / TS_PACKET;
        assert!(
            total_packets >= source_packet_count,
            "expected ≥ {source_packet_count} packets through the wire, got {total_packets} \
             — 204-byte stride handling is dropping packets"
        );
    }

    #[test]
    fn open_close_round_trip_advances_target_by_guard() {
        let mut cont = SpliceContinuity::default();
        cont.open_file("a.ts");
        // Cold start: no flag — there's no preceding stream to be
        // discontinuous from.
        assert!(!cont.pending_discontinuity);

        cont.close_file(100_000);
        assert_eq!(cont.last_emitted_output_pts_90k, 100_000);
        assert_eq!(
            cont.next_target_output_pts_90k,
            100_000 + SPLICE_GUARD_TICKS_90K
        );
        assert!(cont.has_played_at_least_one_file);

        // Self-loop on the same source: no flag (CC + PTS rewriting is
        // sufficient — the max-PTS anchor keeps the wire-PCR timeline
        // monotonic across loops without needing DI=1).
        cont.open_file("a.ts");
        assert!(!cont.pending_discontinuity);

        cont.close_file(200_000);

        // Real transition: flag must arm.
        cont.open_file("b.mp4");
        assert!(cont.pending_discontinuity);
    }

    /// Regression for issue #68: a playlist transition to a different
    /// source must not inherit the previous source's converged pacer
    /// bitrate. `SpliceContinuity` persists for the whole playlist, so a
    /// bare (unscoped) read of `last_converged_bitrate_bps` would leak
    /// `a.mp4`'s rate into `b.mp4`'s pacer startup, starting the new file
    /// at the wrong rate right at the boundary.
    #[test]
    fn carried_bitrate_is_scoped_to_the_source_that_produced_it() {
        let mut cont = SpliceContinuity::default();

        // No source has ever converged — nothing carries.
        assert_eq!(cont.carried_bitrate_for("a.mp4"), None);

        cont.set_converged_bitrate("a.mp4", 4_800_000);
        // Same source, e.g. a loop: carries.
        assert_eq!(cont.carried_bitrate_for("a.mp4"), Some(4_800_000));
        // Different source, e.g. a playlist transition: must NOT carry,
        // even though `last_converged_bitrate_bps` is still populated.
        assert_eq!(cont.carried_bitrate_for("b.mp4"), None);
        assert_eq!(cont.last_converged_bitrate_bps, Some(4_800_000));

        // After b.mp4 converges, a.mp4 no longer carries either — the
        // scope always tracks the single most recent source, not a set.
        cont.set_converged_bitrate("b.mp4", 7_200_000);
        assert_eq!(cont.carried_bitrate_for("b.mp4"), Some(7_200_000));
        assert_eq!(cont.carried_bitrate_for("a.mp4"), None);
    }

    #[test]
    fn update_layout_bumps_pmt_version_only_on_real_change() {
        let mut cont = SpliceContinuity::default();
        let l1 = StreamLayout {
            video_pid: Some(0x100),
            video_stream_type: Some(0x1B),
            audio_pid: Some(0x101),
            audio_stream_type: Some(0x0F),
        };
        assert!(cont.update_layout(l1.clone()), "first call is always 'changed'");
        assert_eq!(cont.pmt_version, 1);

        // No change: version stays at 1.
        assert!(!cont.update_layout(l1.clone()));
        assert_eq!(cont.pmt_version, 1);

        // Real change (audio drop): version bumps.
        let l2 = StreamLayout {
            audio_pid: None,
            audio_stream_type: None,
            ..l1
        };
        assert!(cont.update_layout(l2));
        assert_eq!(cont.pmt_version, 2);
    }

    #[test]
    fn update_layout_wraps_pmt_version_at_5_bits() {
        let mut cont = SpliceContinuity {
            pmt_version: 31,
            ..Default::default()
        };
        let l1 = StreamLayout {
            video_pid: Some(0x100),
            video_stream_type: Some(0x1B),
            audio_pid: None,
            audio_stream_type: None,
        };
        cont.update_layout(l1);
        assert_eq!(cont.pmt_version, 0, "wrap mod 32");
    }

    /// End-to-end smoke for the smooth-splice path: build a synthetic
    /// MPEG-TS stream via the project's own `TsMuxer`, write it to a
    /// tempfile, then drive it through `play_ts_file` *twice* with a
    /// shared `SpliceContinuity` (the way `run()` does on a loop).
    /// Capture every emitted bundle and assert that:
    ///
    ///   - On-wire continuity counters advance by exactly 1 (mod 16) per
    ///     PID, with **no reset** at the loop boundary — this is the
    ///     load-bearing guarantee the user asked us to deliver.
    ///   - On-wire video PTS values are **strictly monotonic** across
    ///     the loop boundary — no jump backward.
    ///
    /// This catches regressions where `rewrite_cc` / `rewrite_pcr` /
    /// `rewrite_pes_timestamps_in_place` get unwired, or where
    /// `SpliceContinuity::close_file` / `open_file` lose state.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn play_ts_file_loop_keeps_cc_and_pts_continuous() {
        use crate::engine::rtmp::ts_mux::TsMuxer;
        use std::collections::HashMap;
        use std::io::Write;

        // ── Build a tiny TS source: 30 video frames, 1 IDR every 30 ───
        // Tiny 7-byte H.264 NAL — bytes don't have to be valid, the
        // muxer doesn't decode, just packetises them. The TS structure
        // (PAT / PMT / PCR / PES + PTS) is what we care about.
        let mut mux = TsMuxer::new();
        mux.set_has_video(true);
        mux.set_video_stream_type(0x1B);
        let mut bytes: Vec<u8> = Vec::new();
        for i in 0..30u64 {
            let pts = (i + 1) * 3_000;
            let dts = pts;
            let is_keyframe = i == 0;
            let nal_type: u8 = if is_keyframe { 0x65 } else { 0x41 };
            let annex_b = vec![0x00, 0x00, 0x00, 0x01, nal_type, 0xAB, 0xCD];
            for pkt in mux.mux_video(&annex_b, pts, dts, is_keyframe) {
                bytes.extend_from_slice(&pkt);
            }
        }
        assert!(bytes.len().is_multiple_of(TS_PACKET), "fixture must be 188-aligned");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("loop-fixture.ts");
        std::fs::File::create(&path).unwrap().write_all(&bytes).unwrap();

        // ── Set up minimal player session ─────────────────────────────
        let (tx, mut rx) = broadcast::channel::<RtpPacket>(2048);
        let stats = std::sync::Arc::new(FlowStatsAccumulator::new(
            "test-flow".into(),
            "test-flow-name".into(),
            "media_player".into(),
        ));
        let cancel = CancellationToken::new();
        let mut seq_num: u16 = 0;
        let mut cont = SpliceContinuity::default();
        let mut transcoder: Option<crate::engine::input_transcode::InputTranscoder> = None;
        let (events, _events_rx) = crate::manager::events::event_channel();
        let media_stats = std::sync::Arc::new(MediaPlayerStats::default());
        let mut demux_cache = DemuxCacheField::default();

        // Iteration 1 — cold start.
        cont.open_file("loop-fixture.ts");
        {
            let mut session = PlayerSession {
                seq_num: &mut seq_num,
                per_input_tx: &tx,
                stats: &stats,
                cancel: &cancel,
                cont: &mut cont,
                transcoder: &mut transcoder,
                pid_overrides: None,
                post: &mut None,
                bundle_size: BUNDLE_SIZE,
                pcr_deadlines: true,
                media_stats: &media_stats,
                events: &events,
                flow_id: "test-flow",
                input_id: "test-input",
                demux_cache: &mut demux_cache,
            };
            play_ts_file(&path, None, None, &mut session).await.unwrap();
        }

        // Iteration 2 — same file, simulating a loop.
        cont.open_file("loop-fixture.ts");
        {
            let mut session = PlayerSession {
                seq_num: &mut seq_num,
                per_input_tx: &tx,
                stats: &stats,
                cancel: &cancel,
                cont: &mut cont,
                transcoder: &mut transcoder,
                pid_overrides: None,
                post: &mut None,
                bundle_size: BUNDLE_SIZE,
                pcr_deadlines: true,
                media_stats: &media_stats,
                events: &events,
                flow_id: "test-flow",
                input_id: "test-input",
                demux_cache: &mut demux_cache,
            };
            play_ts_file(&path, None, None, &mut session).await.unwrap();
        }

        // ── Drain bundles and validate on-wire structure ──────────────
        drop(tx); // close so try_recv eventually returns Closed
        let mut bundles: Vec<RtpPacket> = Vec::new();
        while let Ok(pkt) = rx.try_recv() {
            bundles.push(pkt);
        }
        assert!(
            !bundles.is_empty(),
            "the player must have emitted at least one bundle"
        );

        let mut last_cc: HashMap<u16, u8> = HashMap::new();
        let mut last_video_pts: Option<u64> = None;
        let mut total_ts_packets: usize = 0;

        for bundle in &bundles {
            for ts_pkt in bundle.data.chunks(TS_PACKET) {
                if ts_pkt.len() != TS_PACKET || ts_pkt[0] != SYNC_BYTE {
                    continue;
                }
                total_ts_packets += 1;
                let pid =
                    (((ts_pkt[1] & 0x1F) as u16) << 8) | ts_pkt[2] as u16;
                let afc = (ts_pkt[3] >> 4) & 0b11;
                let has_payload = afc == 0b01 || afc == 0b11;

                // CC continuity check (skipping null PID and AF-only packets).
                if has_payload && pid != 0x1FFF {
                    let cc = ts_pkt[3] & 0x0F;
                    if let Some(&prev) = last_cc.get(&pid) {
                        let expected = (prev + 1) & 0x0F;
                        assert_eq!(
                            cc, expected,
                            "CC discontinuity across loop on PID 0x{pid:04X}: prev={prev} cur={cc}"
                        );
                    }
                    last_cc.insert(pid, cc);
                }

                // PTS monotonicity check on the video PID. Looking for
                // PUSI=1 packets that start a PES with PTS_DTS_flags set.
                let pusi = (ts_pkt[1] & 0x40) != 0;
                if !pusi || pid != 0x0100 {
                    continue;
                }
                let payload_start = match afc {
                    0b01 => 4,
                    0b11 => 4 + 1 + ts_pkt[4] as usize,
                    _ => continue,
                };
                if payload_start + 14 > TS_PACKET {
                    continue;
                }
                if ts_pkt[payload_start] != 0
                    || ts_pkt[payload_start + 1] != 0
                    || ts_pkt[payload_start + 2] != 1
                {
                    continue;
                }
                let flags2 = ts_pkt[payload_start + 7];
                if (flags2 >> 6) & 0b11 == 0 {
                    continue;
                }
                let pts_off = payload_start + 9;
                let pts = read_pes_ts(&ts_pkt[pts_off..pts_off + 5]);
                if let Some(prev) = last_video_pts {
                    assert!(
                        pts > prev,
                        "video PTS regression across loop: prev={prev} cur={pts}"
                    );
                }
                last_video_pts = Some(pts);
            }
        }

        assert!(
            total_ts_packets > 0,
            "must have walked at least one TS packet"
        );
        assert!(
            last_video_pts.is_some(),
            "must have observed at least one video PES with PTS"
        );
        // The continuity state should have observed both files cleanly.
        assert!(cont.has_played_at_least_one_file);
    }

    /// Synthesise a single-packet PMT carrying one video + one audio ES and
    /// confirm that the audio PID is added to the set.
    fn synth_pmt(pmt_pid: u16, program_no: u16, entries: &[(u8, u16, &[u8])]) -> [u8; TS_PACKET] {
        let mut pkt = [0xFFu8; TS_PACKET];
        pkt[0] = SYNC_BYTE;
        pkt[1] = 0x40 | ((pmt_pid >> 8) as u8 & 0x1F); // PUSI=1
        pkt[2] = pmt_pid as u8;
        pkt[3] = 0x10; // afc=01, CC=0
        pkt[4] = 0; // pointer_field
        let body_start = 5;
        pkt[body_start] = 0x02; // table_id
        let mut es_loop_bytes = Vec::new();
        for (st, pid, desc) in entries {
            es_loop_bytes.push(*st);
            es_loop_bytes.push(0xE0 | ((pid >> 8) as u8 & 0x1F));
            es_loop_bytes.push(*pid as u8);
            let dl = desc.len();
            es_loop_bytes.push(0xF0 | ((dl >> 8) as u8 & 0x0F));
            es_loop_bytes.push(dl as u8);
            es_loop_bytes.extend_from_slice(desc);
        }
        let section_len = 9 + es_loop_bytes.len() + 4; // header(9) + es loop + CRC(4)
        pkt[body_start + 1] = 0xB0 | ((section_len >> 8) as u8 & 0x0F);
        pkt[body_start + 2] = section_len as u8;
        pkt[body_start + 3] = (program_no >> 8) as u8;
        pkt[body_start + 4] = program_no as u8;
        pkt[body_start + 5] = 0xC1; // version=0, current_next=1
        pkt[body_start + 6] = 0; // section_number
        pkt[body_start + 7] = 0; // last_section_number
        pkt[body_start + 8] = 0xE0; // PCR_PID high (we use video PID)
        pkt[body_start + 9] = 0x00;
        pkt[body_start + 10] = 0xF0; // program_info_length = 0
        pkt[body_start + 11] = 0x00;
        let es_start = body_start + 12;
        pkt[es_start..es_start + es_loop_bytes.len()].copy_from_slice(&es_loop_bytes);
        // Don't bother with real CRC — refresh_audio_pids_from_pmt doesn't
        // verify it. Fill the 4 CRC bytes with zero.
        let crc_start = es_start + es_loop_bytes.len();
        for i in 0..4 {
            pkt[crc_start + i] = 0;
        }
        pkt
    }

    #[test]
    fn pmt_audio_pid_discovery_picks_up_mp2_and_ac3() {
        // BSkyB Sky Witness HD shape: MP2 (0x04) + AC-3 carried as private
        // (0x06) with AC-3 descriptor 0x6A. Video PID 0x0203 (H.264 0x1B).
        let entries: &[(u8, u16, &[u8])] = &[
            (0x1B, 0x0203, &[]),           // H.264 video — not audio
            (0x04, 0x0283, &[]),           // MPEG-2 audio
            (0x06, 0x0297, &[0x6A, 0x01, 0x00]), // AC-3 via DVB descriptor
            (0x06, 0x0241, &[0x56, 0x01, 0x00]), // teletext via DVB 0x56 — not audio
        ];
        let pkt = synth_pmt(0x0106, 3928, entries);
        let mut out: HashSet<u16> = HashSet::new();
        refresh_audio_pids_from_pmt(&pkt, &mut out);
        assert!(out.contains(&0x0283), "MP2 PID should be detected as audio");
        assert!(out.contains(&0x0297), "AC-3-via-0x06+0x6A should be detected as audio");
        assert!(!out.contains(&0x0203), "video PID must not be flagged as audio");
        assert!(!out.contains(&0x0241), "teletext PID must not be flagged as audio");
    }

    #[test]
    fn pmt_audio_pid_discovery_handles_aac_and_eac3() {
        // AAC-LATM (0x11) + E-AC-3 via DVB (0x06 + 0x7A descriptor).
        let entries: &[(u8, u16, &[u8])] = &[
            (0x11, 0x0100, &[]),
            (0x06, 0x0101, &[0x7A, 0x01, 0x00]),
        ];
        let pkt = synth_pmt(0x1000, 1, entries);
        let mut out: HashSet<u16> = HashSet::new();
        refresh_audio_pids_from_pmt(&pkt, &mut out);
        assert!(out.contains(&0x0100));
        assert!(out.contains(&0x0101));
    }

    #[test]
    fn pmt_audio_pid_discovery_clears_stale_pids_across_calls() {
        // A second PMT carrying only one of the audio PIDs replaces the
        // set wholesale — stale audio PIDs from prior PMT versions don't
        // accumulate.
        let mut out: HashSet<u16> = HashSet::new();

        let pkt1 = synth_pmt(0x1000, 1, &[(0x04, 0x0100, &[]), (0x81, 0x0101, &[])]);
        refresh_audio_pids_from_pmt(&pkt1, &mut out);
        assert!(out.contains(&0x0100));
        assert!(out.contains(&0x0101));

        let pkt2 = synth_pmt(0x1000, 1, &[(0x04, 0x0100, &[])]);
        refresh_audio_pids_from_pmt(&pkt2, &mut out);
        assert!(out.contains(&0x0100));
        assert!(!out.contains(&0x0101), "removed audio PID must not linger");
    }

    /// VH1.ts: the PMT sits behind a 0xC0 section in the same packet.
    #[test]
    fn pmt_audio_pid_discovery_finds_a_pmt_behind_a_private_section() {
        let pkt = crate::engine::ts_test_fixtures::vh1_pmt_packet();
        let mut out: HashSet<u16> = HashSet::new();
        refresh_audio_pids_from_pmt(&pkt, &mut out);
        assert_eq!(out, HashSet::from([0x0E10]));
    }

    // ── File-start video gate (7b), head scan, loop carry (3d), held
    //    pre-PCR packets (7a) ──

    /// A video PES start on `pid`: PES header with PTS (+ DTS) followed by
    /// `es` (NAL units), CC `cc`.
    fn video_pes(pid: u16, cc: u8, pts: u64, dts: Option<u64>, es: &[u8]) -> [u8; TS_PACKET] {
        let mut p = crate::engine::ts_test_fixtures::pes_start_packet(pid, cc, 0xE0, pts, dts);
        let off = crate::engine::ts_parse::pes_payload_offset(&p).unwrap();
        p[off..off + es.len()].copy_from_slice(es);
        p
    }

    fn with_pcr(mut p: [u8; TS_PACKET], pcr: u64) -> [u8; TS_PACKET] {
        // Rebuild as AF(flags + PCR) + the tail of the original payload.
        let payload: Vec<u8> = p[4..].to_vec();
        p[3] = (p[3] & 0x0F) | 0x30;
        p[4] = 7;
        p[5] = 0x10;
        p[12..].copy_from_slice(&payload[..TS_PACKET - 12]);
        crate::engine::ts_parse::write_pcr(&mut p, pcr);
        p
    }

    const SPS: &[u8] = &[0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xCE, 0, 0, 1, 0x65, 0x88];
    const P_SLICE: &[u8] = &[0, 0, 0, 1, 0x09, 0x30, 0, 0, 1, 0x41, 0x9A];
    const AUD_SEI: &[u8] = &[0, 0, 0, 1, 0x09, 0x10, 0, 0, 1, 0x06, 0x05, 0x10];

    #[test]
    fn classify_rap_reads_h264_hevc_and_mpeg2() {
        assert_eq!(classify_rap(0x1B, SPS), RapVerdict::Rap);
        assert_eq!(classify_rap(0x1B, &[0, 0, 1, 0x65]), RapVerdict::Rap, "IDR slice");
        assert_eq!(classify_rap(0x1B, P_SLICE), RapVerdict::NotRap);
        assert_eq!(classify_rap(0x1B, AUD_SEI), RapVerdict::Undecided);
        // HEVC: VPS (32), CRA (21), TRAIL_R (1) — type in bits 6..1.
        assert_eq!(classify_rap(0x24, &[0, 0, 1, 32 << 1, 1]), RapVerdict::Rap);
        assert_eq!(classify_rap(0x24, &[0, 0, 1, 21 << 1, 1]), RapVerdict::Rap);
        assert_eq!(classify_rap(0x24, &[0, 0, 1, 1 << 1, 1]), RapVerdict::NotRap);
        assert_eq!(classify_rap(0x24, &[0, 0, 1, 35 << 1, 1]), RapVerdict::Undecided, "AUD");
        // MPEG-2: sequence header vs picture start.
        assert_eq!(classify_rap(0x02, &[0, 0, 1, 0xB3, 0x2D]), RapVerdict::Rap);
        assert_eq!(classify_rap(0x02, &[0, 0, 1, 0x00, 0x2D]), RapVerdict::NotRap);
    }

    #[test]
    fn the_gate_opens_on_the_first_rap_and_keeps_every_pcr() {
        use crate::engine::ts_parse::{extract_pcr, extract_pes_pts, ts_adaptation_field_control};
        let mut g = VideoRapGate::new(Some((0x100, 0x1B)));
        let mut out = Vec::new();
        let cont = |cc| crate::engine::ts_test_fixtures::payload_packet(0x100, cc);
        let audio = crate::engine::ts_test_fixtures::pes_start_packet(0x101, 0, 0xC0, 90_000, None);
        // A P picture the file starts on, its second packet carrying a PCR.
        g.feed(video_pes(0x100, 0, 90_000, Some(86_400), P_SLICE), &mut out);
        g.feed(with_pcr(cont(1), 27_000_000), &mut out);
        g.feed(audio, &mut out);
        // An I picture whose SPS only comes in its second packet.
        g.feed(video_pes(0x100, 2, 100_800, Some(90_000), AUD_SEI), &mut out);
        let mut sps = cont(3);
        sps[4..4 + SPS.len()].copy_from_slice(SPS);
        g.feed(sps, &mut out);
        // An open-GOP leading B (PTS before the I), then a trailing P.
        g.feed(video_pes(0x100, 4, 93_600, None, P_SLICE), &mut out);
        g.feed(cont(5), &mut out);
        g.feed(video_pes(0x100, 6, 111_600, Some(97_200), P_SLICE), &mut out);
        // Decode time past the I's presentation: the gate is done.
        g.feed(video_pes(0x100, 7, 97_200, Some(100_800), P_SLICE), &mut out);
        let kept: Vec<(u16, Option<u64>, Option<u64>)> = out
            .iter()
            .map(|p| {
                let pid = ((p[1] as u16 & 0x1F) << 8) | p[2] as u16;
                let pts = if p[1] & 0x40 != 0 { extract_pes_pts(p) } else { None };
                (pid, extract_pcr(p), pts)
            })
            .collect();
        assert_eq!(
            kept,
            vec![
                (0x100, Some(27_000_000), None), // the PCR, stripped
                (0x101, None, Some(90_000)),     // audio untouched
                (0x100, None, Some(100_800)),    // the I picture …
                (0x100, None, None),             // … both packets
                (0x100, None, Some(111_600)),    // trailing P
                (0x100, None, Some(97_200)),     // gate done
            ]
        );
        assert_eq!(ts_adaptation_field_control(&out[0]), 0b10, "PCR carrier is AF-only");
        assert_eq!(g.rap_dts_90k, Some(90_000));
    }

    #[test]
    fn an_in_stream_pmt_starts_the_gate_only_on_an_unseen_video_pid() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[])]);
        let pmt = packetize_sections(0x1000, &[&pmt], 0)[0];
        let pat = pat_packet(&[(1, 0x1000)], 0, 0);
        let p_frame = video_pes(0x100, 0, 90_000, None, P_SLICE);
        let run = |order: &[[u8; TS_PACKET]]| {
            let mut sp = TsFileSplice::new(0, None);
            let mut cont = SpliceContinuity::default();
            let mut out = Vec::new();
            for p in order {
                sp.push(*p, None, &mut cont, &mut out);
            }
            out.iter().filter(|p| ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == 0x100).count()
        };
        // Video already went out before the PMT: no gate, the P frame passes.
        assert_eq!(run(&[pat, p_frame, pmt, p_frame]), 2);
        // PMT first: the gate starts and drops the non-RAP frame.
        assert_eq!(run(&[pat, pmt, p_frame]), 0);
    }

    #[test]
    fn the_gate_gives_up_after_three_seconds_of_video() {
        let mut g = VideoRapGate::new(Some((0x100, 0x1B)));
        let mut out = Vec::new();
        for k in 0..100u64 {
            g.feed(video_pes(0x100, k as u8, 90_000 + k * 3_600, None, P_SLICE), &mut out);
        }
        // 3 s = 75 frames at 25 fps: frame 76 onwards passes.
        assert_eq!(out.len(), 100 - 76);
        assert_eq!(g.state, RapGateState::Done);
    }

    /// A file cut mid-PES opens with continuation packets of a PES whose
    /// start is not in the file. The search drops them — kept, they would
    /// be appended to the previous file's truncated last PES at the splice
    /// — except a PCR one carries, which leaves adaptation-field-only.
    #[test]
    fn a_file_cut_mid_pes_drops_its_leading_continuation_packets() {
        use crate::engine::ts_parse::{extract_pcr, extract_pes_pts, ts_adaptation_field_control};
        let mut g = VideoRapGate::new(Some((0x100, 0x1B)));
        let mut out = Vec::new();
        let cont = |cc| crate::engine::ts_test_fixtures::payload_packet(0x100, cc);
        g.feed(cont(5), &mut out);
        g.feed(with_pcr(cont(6), 27_000_000), &mut out);
        g.feed(video_pes(0x100, 7, 90_000, None, SPS), &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(extract_pcr(&out[0]), Some(27_000_000));
        assert_eq!(ts_adaptation_field_control(&out[0]), 0b10, "the PCR survives AF-only");
        assert_eq!(extract_pes_pts(&out[1]), Some(90_000), "then the RAP");
    }

    /// Play `bytes` (a TS file named `name`) once, byte-rate paced at 1 Gbps
    /// from a cold start, and return every TS packet it sent.
    async fn play_ts_once(name: &str, bytes: &[u8]) -> Vec<Vec<u8>> {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::File::create(&path).unwrap().write_all(bytes).unwrap();
        let (tx, mut rx) = broadcast::channel::<RtpPacket>(8192);
        let receiver = tokio::spawn(async move {
            let mut got = Vec::new();
            while let Ok(b) = rx.recv().await {
                got.push(b);
            }
            got
        });
        let stats = std::sync::Arc::new(FlowStatsAccumulator::new(
            "f".into(),
            "f".into(),
            "media_player".into(),
        ));
        let cancel = CancellationToken::new();
        let mut seq_num: u16 = 0;
        let mut cont = SpliceContinuity::default();
        let mut transcoder: Option<crate::engine::input_transcode::InputTranscoder> = None;
        let (events, _events_rx) = crate::manager::events::event_channel();
        let media_stats = std::sync::Arc::new(MediaPlayerStats::default());
        let mut demux_cache = DemuxCacheField::default();
        cont.open_file(name);
        let mut session = PlayerSession {
            seq_num: &mut seq_num,
            per_input_tx: &tx,
            stats: &stats,
            cancel: &cancel,
            cont: &mut cont,
            transcoder: &mut transcoder,
            pid_overrides: None,
            post: &mut None,
            bundle_size: BUNDLE_SIZE,
            pcr_deadlines: false,
            media_stats: &media_stats,
            events: &events,
            flow_id: "f",
            input_id: "i",
            demux_cache: &mut demux_cache,
        };
        play_ts_file(&path, Some(1_000_000_000), None, &mut session).await.unwrap();
        drop(tx);
        let got = receiver.await.unwrap();
        assert!(got.iter().all(|b| b.data.len() <= BUNDLE_SIZE), "datagrams stay 7 packets");
        got.iter().flat_map(|b| b.data.chunks(TS_PACKET).map(<[u8]>::to_vec).collect::<Vec<_>>()).collect()
    }

    /// Every PES timestamp on `pid` among `packets`, in order.
    fn pes_pts_on(packets: &[Vec<u8>], pid: u16) -> Vec<u64> {
        packets
            .iter()
            .filter(|p| ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == pid)
            .filter_map(|p| crate::engine::ts_parse::extract_pes_pts(p))
            .collect()
    }

    /// A file whose first audio PES goes ahead of its first PCR, stamped
    /// 70 ms before it — `vh1_h264_2997i.ts` opens that way, as ffmpeg's
    /// mpegts muxer writes. On its first play the offset maps that PCR to 0
    /// (the cold-start target), so the held audio lands just below 2^33.
    /// A plain `>` took that for the file's highest audio timestamp: the
    /// next loop's target came out ~40 ms before 0, and the video / ES terms
    /// raise a target by under 10 s only, so every loop of a longer file
    /// restarted the timeline near 0 — on the rig the ingress rewriter
    /// bridged each restart with a DI, and the next loop's own leading
    /// audio, held ahead of its first PCR, went out on the stale anchor
    /// 60 s back, then 59 s forward. The loop anchor is the latest of them
    /// modularly: here the last PCR.
    #[test]
    fn leading_audio_stamped_below_the_wrap_does_not_set_the_loop_anchor() {
        use crate::engine::ts_parse::pcr_only_packet;
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pes_start_packet, pmt_section};
        const T0: u64 = 1_000; // ms: the file's first PCR
        let mut cont = SpliceContinuity::default();
        let mut splice = TsFileSplice::new(0, None);
        let mut out = Vec::new();
        let anchor = Some(0x100);
        splice.push(pat_packet(&[(1, 0x1000)], 0, 0), anchor, &mut cont, &mut out);
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x0F, 0x101, &[])]);
        splice.push(packetize_sections(0x1000, &[&pmt], 0)[0], anchor, &mut cont, &mut out);
        // The first PCR fixed the offset onto the cold-start target 0; the
        // held audio goes out first.
        splice.splice_offset_27m = Some(-((T0 * 27_000) as i64));
        for k in 0..300u64 {
            let t = T0 + k * 40;
            splice.push(pes_start_packet(0x101, k as u8, 0xC0, (t - 70) * 90, None), anchor, &mut cont, &mut out);
            splice.push(pcr_only_packet(0x100, 0, t * 27_000, false), anchor, &mut cont, &mut out);
        }
        assert_eq!(crate::engine::ts_parse::extract_pes_pts(&out[2]), Some((1 << 33) - 6_300));
        assert_eq!(splice.max_emitted_audio_pts_90k, Some((299 * 40 - 70) * 90));
        assert_eq!(splice.loop_anchor_pts_90k(), 299 * 40 * 90, "the last PCR");
    }

    /// A file whose first PCR lies past a second of its own PES time (87 s
    /// here — a file that carries no PCR, as far as anyone can tell): the
    /// hold ends at that second, whatever its size — the held ES are
    /// dropped and what follows streams raw until that PCR, which still
    /// fixes the splice offset for the rest of the file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_first_pcr_past_the_hold_still_sets_the_splice_offset() {
        use crate::engine::ts_parse::pcr_only_packet;
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pes_start_packet, pmt_section};
        const N: u64 = 4_200;
        let pts0 = 1_000_000u64;
        let mut bytes = pat_packet(&[(1, 0x1000)], 0, 0).to_vec();
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x0F, 0x101, &[])]);
        bytes.extend_from_slice(&packetize_sections(0x1000, &[&pmt], 0)[0]);
        for k in 0..N {
            bytes.extend_from_slice(&pes_start_packet(0x101, k as u8, 0xC0, pts0 + k * 1_920, None));
        }
        // The first PCR, 100 ms ahead of the next audio frame.
        let pcr = (pts0 + N * 1_920 - 9_000) * 300;
        bytes.extend_from_slice(&pcr_only_packet(0x100, 0, pcr, false));
        for k in N..N + 10 {
            bytes.extend_from_slice(&pes_start_packet(0x101, k as u8, 0xC0, pts0 + k * 1_920, None));
        }
        let audio = pes_pts_on(&play_ts_once("late-pcr.ts", &bytes).await, 0x101);
        // Held: PAT, PMT and the 47 audio PES that run a second (47 x 1920
        // ticks is past 90 000) — the ES dropped. Then the rest of the
        // stretch raw, then the offset: the cold-start target (0) − the
        // first PCR, so the frame 100 ms past it lands at 100 ms.
        assert_eq!(audio.len() as u64, N - 47 + 10);
        assert_eq!(audio[0], pts0 + 47 * 1_920, "raw until the PCR");
        let after: Vec<u64> = audio[audio.len() - 10..].to_vec();
        let want: Vec<u64> = (0..10).map(|k| 9_000 + k * 1_920).collect();
        assert_eq!(after, want, "offset from the first PCR on");
    }

    /// A 62 Mbps UHD file with 100 ms PCR spacing opens 4200 packets (99 ms)
    /// ahead of its first PCR, its opening IDR first. The hold covers 100 ms
    /// at 200 Mbps, so all of it is replayed on the output timeline and the
    /// video starts at that IDR. At 4096 packets the hold overflowed, the ES
    /// up to the PCR was dropped — the IDR with it — and the gate waited a
    /// GOP for the next random-access point at every loop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_opening_idr_ahead_of_the_first_pcr_is_held_not_dropped() {
        use crate::engine::ts_parse::pcr_only_packet;
        use crate::engine::ts_test_fixtures::{
            packetize_sections, pat_packet, payload_packet, pes_start_packet, pmt_section,
        };
        const N: u64 = 4_200;
        let pts0 = 1_000_000u64;
        let mut bytes = pat_packet(&[(1, 0x1000)], 0, 0).to_vec();
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[]), (0x0F, 0x101, &[])]);
        bytes.extend_from_slice(&packetize_sections(0x1000, &[&pmt], 0)[0]);
        // The IDR (SPS first) and its continuation, with an audio PES every
        // 100 packets (21.3 ms apart: 42 of them, 875 ms of PES time).
        let audio_at = |k: u64| pts0 + k / 100 * 1_920;
        for k in 0..N {
            let p = if k == 0 {
                video_pes(0x100, 0, pts0 + 3_600, Some(pts0), SPS)
            } else if k % 100 == 50 {
                pes_start_packet(0x101, (k / 100) as u8, 0xC0, audio_at(k), None)
            } else {
                payload_packet(0x100, k as u8)
            };
            bytes.extend_from_slice(&p);
        }
        // The first PCR, 100 ms behind the IDR's DTS; then a P picture.
        bytes.extend_from_slice(&pcr_only_packet(0x100, 0, (pts0 - 9_000) * 300, false));
        bytes.extend_from_slice(&video_pes(0x100, 0, pts0 + 7_200, Some(pts0 + 3_600), P_SLICE));
        let packets = play_ts_once("uhd-late-pcr.ts", &bytes).await;
        let video = pes_pts_on(&packets, 0x100);
        assert_eq!(video, vec![12_600, 16_200], "the IDR, then the P picture, on the output timeline");
        let audio = pes_pts_on(&packets, 0x101);
        let want: Vec<u64> = (0..42).map(|k| 9_000 + k * 1_920).collect();
        assert_eq!(audio, want, "every held audio PES, shifted");
        let continuation = packets
            .iter()
            .filter(|p| ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == 0x100 && p[1] & 0x40 == 0)
            .filter(|p| p[4..].iter().all(|b| *b == 0xAA))
            .count();
        assert_eq!(continuation as u64, N - 1 - 42, "the IDR's continuation packets");
    }

    /// A file whose first PCR lies past the hold (100 ms at 200 Mbps) but
    /// well inside its first second of PES time: the ES between the hold and
    /// the PCR is dropped like the held ES, so no PES leaves with the file's
    /// own timestamps — it used to stream raw until the PCR, at every loop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_es_past_the_hold_waits_for_the_first_pcr() {
        use crate::engine::ts_parse::pcr_only_packet;
        use crate::engine::ts_test_fixtures::{
            packetize_sections, pat_packet, payload_packet, pes_start_packet, pmt_section,
        };
        // 14 000 audio packets, a PES every 400 (35 PES, 20 ms of PTS apart:
        // 700 ms in all — two of them past the 13 298-packet hold), then the
        // first PCR, then ten more PES.
        const N: u64 = 14_000;
        let pts0 = 1_000_000u64;
        let mut bytes = pat_packet(&[(1, 0x1000)], 0, 0).to_vec();
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x0F, 0x101, &[])]);
        bytes.extend_from_slice(&packetize_sections(0x1000, &[&pmt], 0)[0]);
        let pes_at = |k: u64| pts0 + k / 400 * 1_800;
        for k in 0..N {
            let p = if k % 400 == 0 {
                pes_start_packet(0x101, k as u8, 0xC0, pes_at(k), None)
            } else {
                payload_packet(0x101, k as u8)
            };
            bytes.extend_from_slice(&p);
        }
        let next = pes_at(N);
        bytes.extend_from_slice(&pcr_only_packet(0x100, 0, (next - 9_000) * 300, false));
        for k in 0..10u64 {
            bytes.extend_from_slice(&pes_start_packet(0x101, k as u8, 0xC0, next + k * 1_800, None));
        }
        let packets = play_ts_once("late-pcr-fast.ts", &bytes).await;
        let want: Vec<u64> = (0..10).map(|k| 9_000 + k * 1_800).collect();
        assert_eq!(pes_pts_on(&packets, 0x101), want, "only the PES after the PCR, on the output timeline");
        // The PSI still went out ahead of it.
        let first_pmt = packets.iter().position(|p| ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == 0x1000);
        assert_eq!(first_pmt, Some(1), "PAT, PMT first");
    }

    #[test]
    fn ts_loop_carry_matches_the_wall_gap_to_the_pcr_gap() {
        const MS: u64 = 27_000;
        let dl = 5_000_000_000u64;
        let out_pcr = 1_000 * MS;
        // 87 ms PCR gap, file opened 5 ms after the last PCR's deadline.
        let (epoch, fillers) = ts_loop_carry(dl, out_pcr, out_pcr + 87 * MS, dl + 5_000_000).unwrap();
        assert_eq!(epoch, dl + 87_000_000, "wall gap == PCR gap");
        assert_eq!(fillers.len(), 2, "87 ms in three ≤ 35 ms steps");
        assert_eq!(fillers[0], (out_pcr + 29 * MS, dl + 29_000_000));
        assert_eq!(fillers[1], (out_pcr + 58 * MS, dl + 58_000_000));
        // Fillers already due go out now (skipped, they left a PCR step
        // past 40 ms at every loop).
        let (_, late) = ts_loop_carry(dl, out_pcr, out_pcr + 87 * MS, dl + 40_000_000).unwrap();
        assert_eq!(
            late,
            vec![(out_pcr + 29 * MS, dl + 40_000_000), (out_pcr + 58 * MS, dl + 58_000_000)]
        );
        // A file open that overran the gap starts now, every filler with it.
        let now = dl + 100_000_000;
        assert_eq!(
            ts_loop_carry(dl, out_pcr, out_pcr + 87 * MS, now),
            Some((now, vec![(out_pcr + 29 * MS, now), (out_pcr + 58 * MS, now)]))
        );
        // No carry: cold start, a backward step, a gap over 2 s.
        assert_eq!(ts_loop_carry(0, out_pcr, out_pcr + MS, dl), None);
        assert_eq!(ts_loop_carry(dl, out_pcr, out_pcr - MS, dl), None);
        assert_eq!(ts_loop_carry(dl, out_pcr, out_pcr + 3_000 * MS, dl), None);
    }

    /// A 1 s TS file shaped like a broadcast capture: PCR every 20 ms on the
    /// video PID, audio every 20 ms 50 ms ahead of it, video every 40 ms
    /// whose lead over the PCR grows from 100 to 400 ms — so the audio / PCR
    /// loop anchor alone lands the next loop's first video DTS ~200 ms
    /// before this loop's last. A video PES sits ahead of the first PCR.
    fn loop_fixture() -> Vec<u8> {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pes_start_packet, pmt_section};
        const T0: u64 = 10_000; // ms
        let mut ev: Vec<(u64, u8, [u8; TS_PACKET])> = Vec::new();
        ev.push((0, 0, pat_packet(&[(1, 0x1000)], 0, 0)));
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[]), (0x0F, 0x101, &[])]);
        ev.push((0, 1, packetize_sections(0x1000, &[&pmt], 0)[0]));
        for k in 0..50u64 {
            let t = k * 20;
            let pcr = crate::engine::ts_parse::pcr_only_packet(0x100, 0, (T0 + t) * 27_000, false);
            ev.push((t, 3, pcr));
            ev.push((t, 4, pes_start_packet(0x101, 0, 0xC0, (T0 + t + 50) * 90, None)));
        }
        for k in 0..25u64 {
            let t = k * 40;
            let lead = 100 + k * 25 / 2;
            let ts = (T0 + t + lead) * 90;
            let es = if k == 0 { SPS } else { P_SLICE };
            // The first frame goes ahead of the first PCR.
            let order = if k == 0 { 2 } else { 5 };
            ev.push((t, order, video_pes(0x100, 0, ts, Some(ts), es)));
        }
        ev.sort_by_key(|(t, o, _)| (*t, *o));
        ev.iter().flat_map(|(_, _, p)| p.iter().copied()).collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn looping_a_ts_file_keeps_video_dts_monotonic_and_wall_time_equal_to_pcr_time() {
        use crate::engine::ts_parse::{extract_pcr, extract_pes_dts, extract_pes_pts};
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("loop-3d.ts");
        std::fs::File::create(&path).unwrap().write_all(&loop_fixture()).unwrap();

        // The wall clock across the splice is what 3d is about: take it from
        // the deadline the pacer sleeps to for each message, not from when a
        // receiver task happened to run (a loaded test run stalls that by
        // tens of ms).
        pacer_trace::watch("media-pacer-loop-3d.ts");
        let (tx, _rx) = broadcast::channel::<RtpPacket>(4096);
        let stats = std::sync::Arc::new(FlowStatsAccumulator::new(
            "f".into(),
            "f".into(),
            "media_player".into(),
        ));
        let cancel = CancellationToken::new();
        let mut seq_num: u16 = 0;
        let mut cont = SpliceContinuity::default();
        let mut transcoder: Option<crate::engine::input_transcode::InputTranscoder> = None;
        let (events, _events_rx) = crate::manager::events::event_channel();
        let media_stats = std::sync::Arc::new(MediaPlayerStats::default());
        let mut demux_cache = DemuxCacheField::default();
        for _ in 0..2 {
            cont.open_file("loop-3d.ts");
            let mut session = PlayerSession {
                seq_num: &mut seq_num,
                per_input_tx: &tx,
                stats: &stats,
                cancel: &cancel,
                cont: &mut cont,
                transcoder: &mut transcoder,
                pid_overrides: None,
                post: &mut None,
                bundle_size: BUNDLE_SIZE,
                pcr_deadlines: true,
                media_stats: &media_stats,
                events: &events,
                flow_id: "f",
                input_id: "i",
                demux_cache: &mut demux_cache,
            };
            play_ts_file(&path, None, None, &mut session).await.unwrap();
        }
        drop(tx);
        let got = pacer_trace::take("media-pacer-loop-3d.ts");
        let t0 = got[0].0;
        let mut video = Vec::new(); // (pts, dts)
        let mut pcrs = Vec::new(); // (pcr, wall_us)
        let mut filler_bundles = 0;
        for (_, b) in &got {
            // A filler datagram: the PAT / PMT when owed across the splice
            // (see `PsiRepeat`), AF-only PCRs (one; more when slots already
            // due go out together), padded with null packets to a multiple
            // of seven packets.
            let pids: Vec<u16> = b
                .chunks(TS_PACKET)
                .map(|p| ((p[1] as u16 & 0x1F) << 8) | p[2] as u16)
                .skip_while(|p| *p == 0 || *p == 0x1000)
                .collect();
            let pcrs = pids.iter().take_while(|p| **p == 0x100).count();
            if b.len().is_multiple_of(7 * TS_PACKET) && pcrs > 0 && pids[pcrs..].iter().all(|p| *p == 0x1FFF) {
                filler_bundles += pcrs;
            }
        }
        for (at, b) in &got {
            for p in b.chunks(TS_PACKET) {
                let pid = ((p[1] as u16 & 0x1F) << 8) | p[2] as u16;
                if pid != 0x100 {
                    continue;
                }
                if let Some(v) = extract_pcr(p) {
                    pcrs.push((v, at.saturating_sub(t0) / 1_000));
                }
                if p[1] & 0x40 != 0
                    && let Some(pts) = extract_pes_pts(p)
                {
                    video.push((pts, extract_pes_dts(p).unwrap_or(pts)));
                }
            }
        }
        // 7a: the frame ahead of the first PCR carries the offset timestamp
        // (100 ms after the output timeline's start), not the file's raw one.
        assert_eq!(video[0].0, 100 * 90, "held, then rewritten: {:?}", video[0]);
        // 7b: decode timestamps never step back across the loop.
        assert_eq!(video.len(), 50);
        for w in video.windows(2) {
            assert!(w[1].1 > w[0].1, "video DTS {} -> {}", w[0].1, w[1].1);
        }
        // 3d: across the splice the wall clock advances with the PCR, and
        // filler PCRs keep every PCR step within 35 ms.
        // Loop 1 ends at PCR 980 ms (last video DTS 1360 ms, the step before
        // it 53 ms); loop 2's first video DTS sits 100 ms after its first
        // PCR, so the video term puts that PCR at 1360 + 53 − 100 = 1313 ms —
        // past the audio / PCR anchor (1030 + 30 ms).
        let first2_expected = 1_313 * 27_000;
        let splice: Vec<(u64, u64)> = pcrs
            .iter()
            .copied()
            .skip_while(|(v, _)| *v <= 980 * 27_000)
            .take_while(|(v, _)| *v <= first2_expected)
            .collect();
        let (last1, last1_wall) = *pcrs.iter().rfind(|(v, _)| *v <= 980 * 27_000).unwrap();
        let (first2, first2_wall) = *pcrs.iter().find(|(v, _)| *v >= first2_expected).unwrap();
        assert_eq!(first2, first2_expected, "the video term set loop 2's first PCR");
        let pcr_gap_ms = (first2 - last1) as i64 / 27_000;
        let wall_gap_ms = (first2_wall as i64 - last1_wall as i64) / 1_000;
        assert!(
            (wall_gap_ms - pcr_gap_ms).abs() < 60,
            "wall gap {wall_gap_ms} ms vs PCR gap {pcr_gap_ms} ms"
        );
        // …and stays with it well into the next loop (a schedule re-based
        // on `now` would run the whole loop that gap early).
        let (later, later_wall) = *pcrs.iter().find(|(v, _)| *v >= first2 + 500 * 27_000).unwrap();
        let pcr_ms = (later - last1) as i64 / 27_000;
        let wall_ms = (later_wall as i64 - last1_wall as i64) / 1_000;
        assert!((wall_ms - pcr_ms).abs() < 60, "{wall_ms} ms of wall for {pcr_ms} ms of PCR");
        // Filler PCRs cover the gap, each sent at its own deadline: on the
        // wall clock they advance exactly as their values do. (A slot already
        // past when the file reopened goes out at once — only the first one
        // can be, so its step is not measured.)
        let fillers: Vec<(u64, u64)> =
            splice.iter().copied().filter(|(v, _)| *v < first2_expected).collect();
        assert!(fillers.len() >= 5, "PCRs across the {pcr_gap_ms} ms gap: {}", fillers.len());
        assert_eq!(filler_bundles, fillers.len(), "fillers go out in full 1316-byte datagrams");
        // (The pacer's floor spaces a message by half its own content
        // period — 26 ms for a 1316-byte datagram at this fixture's
        // ~200 kbps — so allow that much on each step.)
        assert!(fillers[0].0 - last1 <= 35 * 27_000, "no slot skipped");
        // Slots already due went out together at the reopen; from the first
        // one sent on its own schedule, the wall follows the values.
        let on_time = fillers
            .windows(2)
            .position(|w| w[1].1 > w[0].1)
            .map_or(fillers.len(), |i| i + 1);
        for w in fillers.windows(2) {
            assert!(w[1].0 - w[0].0 <= 35 * 27_000 && w[1].1 >= w[0].1);
        }
        for w in fillers[on_time.min(fillers.len())..].windows(2) {
            let dv = (w[1].0 - w[0].0) as i64 / 27;
            let dw = (w[1].1 - w[0].1) as i64;
            assert!((dv - dw).abs() < 10_000, "filler step {dw} us on the wall for {dv} us of PCR");
        }
    }

    /// An MPTS whose first PAT program (1, PCR 0x100) runs 1.2 s ahead of the
    /// program whose PCR comes first in the file (2, PCR 0x200 — the
    /// anchor): 1 s of both, PCR every 20 ms, audio every 20 ms, video every
    /// 40 ms (100 ms lead, the first frame an SPS / IDR).
    fn mpts_fixture() -> Vec<u8> {
        mpts_fixture_with(MptsShape::default())
    }

    /// What [`mpts_fixture_with`] varies.
    #[derive(Clone, Copy)]
    struct MptsShape {
        /// Audio PES of program 1.
        p1_audio: u64,
        /// Audio PES steps of both programs (90 kHz), repeated in turn.
        audio_steps: &'static [u64],
        /// The anchor program's PMT carries ~200 bytes of ES descriptors,
        /// so it spans two packets.
        long_anchor_pmt: bool,
    }

    impl Default for MptsShape {
        fn default() -> Self {
            Self { p1_audio: 50, audio_steps: &[1_800], long_anchor_pmt: false }
        }
    }

    /// [`mpts_fixture`] reshaped: program 1's audio running `p1_audio` PES,
    /// both programs' audio PES `audio_steps` apart in turn, the anchor PMT
    /// long.
    fn mpts_fixture_with(shape: MptsShape) -> Vec<u8> {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pes_start_packet, pmt_section};
        const T0: u64 = 10_000; // ms
        let mut ev: Vec<(u64, u8, [u8; TS_PACKET])> = Vec::new();
        ev.push((0, 0, pat_packet(&[(1, 0x1000), (2, 0x1100)], 0, 0)));
        // A user-private descriptor (tag 0xF0) of 100 bytes.
        let pad: Vec<u8> = [0xF0, 100].into_iter().chain(std::iter::repeat_n(0xAB, 100)).collect();
        for (prog, pmt, v, a) in [(1u16, 0x1000u16, 0x100u16, 0x101u16), (2, 0x1100, 0x200, 0x201)] {
            let info: &[u8] = if prog == 2 && shape.long_anchor_pmt { &pad } else { &[] };
            let sec = pmt_section(prog, 0, v, &[], &[(0x1B, v, info), (0x0F, a, info)]);
            let pkts = packetize_sections(pmt, &[&sec], 0);
            assert_eq!(pkts.len(), if info.is_empty() { 1 } else { 2 });
            for p in pkts {
                ev.push((0, 1, p));
            }
        }
        // Program 2 first on every tick: its PCR is the file's first.
        for (skew, v, a, o, na) in
            [(0u64, 0x200u16, 0x201u16, 0u8, 50u64), (1_200, 0x100, 0x101, 4, shape.p1_audio)]
        {
            for k in 0..50u64 {
                let t = k * 20;
                let c = T0 + skew + t;
                ev.push((t, 2 + o, crate::engine::ts_parse::pcr_only_packet(v, 0, c * 27_000, false)));
            }
            // Program 2's audio: the PES that end within the second, whatever
            // their steps; program 1's runs its `p1_audio` PES, the same steps.
            let step = |i: usize| shape.audio_steps[i % shape.audio_steps.len()];
            let pes = std::iter::successors(Some((0u64, 0usize)), |&(off, i)| Some((off + step(i), i + 1)));
            let offsets: Vec<u64> = if o == 0 {
                pes.take_while(|&(off, i)| off + step(i) <= 90_000).map(|(off, _)| off).collect()
            } else {
                pes.take(na as usize).map(|(off, _)| off).collect()
            };
            for off in offsets {
                let t = off / 90;
                ev.push((t, 3 + o, pes_start_packet(a, 0, 0xC0, (T0 + skew + 50) * 90 + off, None)));
            }
            for k in 0..25u64 {
                let t = k * 40;
                let d = (T0 + skew + t + 100) * 90;
                let es = if k == 0 { SPS } else { P_SLICE };
                ev.push((t, 4 + o, video_pes(v, 0, d, Some(d), es)));
            }
        }
        ev.sort_by_key(|(t, o, _)| (*t, *o));
        ev.iter().flat_map(|(_, _, p)| p.iter().copied()).collect()
    }

    /// Play `bytes` (a TS file named `name`) twice through one
    /// `SpliceContinuity`, PCR-paced, and return what the pacer scheduled.
    async fn loop_ts_twice(name: &str, bytes: &[u8]) -> Vec<(u64, bytes::Bytes)> {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::File::create(&path).unwrap().write_all(bytes).unwrap();
        let thread = format!("media-pacer-{name}");
        pacer_trace::watch(&thread);
        let (tx, _rx) = broadcast::channel::<RtpPacket>(4096);
        let stats = std::sync::Arc::new(FlowStatsAccumulator::new(
            "f".into(),
            "f".into(),
            "media_player".into(),
        ));
        let cancel = CancellationToken::new();
        let mut seq_num: u16 = 0;
        let mut cont = SpliceContinuity::default();
        let mut transcoder: Option<crate::engine::input_transcode::InputTranscoder> = None;
        let (events, _events_rx) = crate::manager::events::event_channel();
        let media_stats = std::sync::Arc::new(MediaPlayerStats::default());
        let mut demux_cache = DemuxCacheField::default();
        for _ in 0..2 {
            cont.open_file(name);
            let mut session = PlayerSession {
                seq_num: &mut seq_num,
                per_input_tx: &tx,
                stats: &stats,
                cancel: &cancel,
                cont: &mut cont,
                transcoder: &mut transcoder,
                pid_overrides: None,
                post: &mut None,
                bundle_size: BUNDLE_SIZE,
                pcr_deadlines: true,
                media_stats: &media_stats,
                events: &events,
                flow_id: "f",
                input_id: "i",
                demux_cache: &mut demux_cache,
            };
            play_ts_file(&path, None, None, &mut session).await.unwrap();
        }
        drop(tx);
        pacer_trace::take(&thread)
    }

    /// [`loop_fixture`] with its PAT and PMT at `psi_at` (ms) instead of at
    /// the start, and its video's lead over the PCR growing by `lead_growth`
    /// ms across the file (which the loop's video term turns into a splice
    /// gap as long).
    fn loop_fixture_sparse_psi(psi_at: [u64; 2], lead_growth: u64) -> Vec<u8> {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pes_start_packet, pmt_section};
        const T0: u64 = 10_000; // ms
        let mut ev: Vec<(u64, u8, [u8; TS_PACKET])> = Vec::new();
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[]), (0x0F, 0x101, &[])]);
        for t in psi_at {
            ev.push((t, 0, pat_packet(&[(1, 0x1000)], 0, 0)));
            ev.push((t, 1, packetize_sections(0x1000, &[&pmt], 0)[0]));
        }
        for k in 0..50u64 {
            let t = k * 20;
            let pcr = crate::engine::ts_parse::pcr_only_packet(0x100, 0, (T0 + t) * 27_000, false);
            ev.push((t, 3, pcr));
            ev.push((t, 4, pes_start_packet(0x101, 0, 0xC0, (T0 + t + 50) * 90, None)));
        }
        for k in 0..25u64 {
            let t = k * 40;
            let ts = (T0 + t + 100 + k * lead_growth / 24) * 90;
            let es = if k == 0 { SPS } else { P_SLICE };
            ev.push((t, 5, video_pes(0x100, 0, ts, Some(ts), es)));
        }
        ev.sort_by_key(|(t, o, _)| (*t, *o));
        ev.iter().flat_map(|(_, _, p)| p.iter().copied()).collect()
    }

    /// TR 101 290 1.3 / 1.5 across a loop: the file's last PAT / PMT is
    /// 300 ms before its end and its first 300 ms after its start, so the
    /// splice alone would leave ~650 ms without either. The last copies go
    /// out again on time — PAT and PMT never more than 500 ms apart by
    /// their pacing deadlines — CC continuous, bytes as they were. Due
    /// 150 ms after the file's end, the copies ride the next file's head.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn looping_repeats_the_pat_and_pmt_across_the_splice() {
        assert_psi_repeated(&loop_ts_twice("psi-head.ts", &loop_fixture_sparse_psi([300, 700], 0)).await);
    }

    /// Whole access units across a splice: the smallest move that makes the
    /// most audio gaps whole, under one access unit.
    #[test]
    fn whole_audio_frames_moves_the_least_for_the_most_pids() {
        let mp2 = 2_160.0; // 1152 samples at 48 kHz
        let aac = 1_920.0; // 1024
        assert_eq!(whole_audio_frames(&[]), 0);
        assert_eq!(whole_audio_frames(&[(19_800, mp2)]), 1_800, "220 ms -> 240 ms: ten frames");
        assert_eq!(whole_audio_frames(&[(21_600, mp2)]), 0, "already ten frames");
        // Spain: eighteen MP2 PIDs, one gap — one move serves them all.
        assert_eq!(whole_audio_frames(&vec![(19_800, mp2); 18]), 1_800);
        // Two codecs no one move can serve: the smaller.
        assert_eq!(whole_audio_frames(&[(19_800, mp2), (19_800, aac)]), 1_320);
        // Two PIDs of one codec over one of another: the two.
        assert_eq!(whole_audio_frames(&[(19_800, mp2), (19_800, mp2), (19_200, aac)]), 1_800);
        // 1024 samples at 44.1 kHz is 2089.8 ticks: whole to the tick.
        let d = whole_audio_frames(&[(10_000, 2_089.795_918)]);
        assert!(((10_000 + d) as f64 / 2_089.795_918 - 5.0).abs() < 1.0 / 2_089.0, "{d}");
    }

    /// The access-unit length the previous file played with keeps the grid
    /// when this file's head shows no PMT (Spain's PAT lies past its head):
    /// the head's own is only the fallback.
    #[test]
    fn the_splice_keeps_the_grid_the_previous_file_played() {
        // Last audio PES at output 100 000; this file's first at raw
        // 50 000, its first PCR raw 45 000 (90 kHz).
        let mut cont =
            SpliceContinuity { ts_last_es: vec![(0x44F, 100_000, 10_800)], ..SpliceContinuity::default() };
        let head = TsHeadInfo {
            first_pcr: Some((0x44D, 45_000 * 300)),
            first_es: vec![(0x44F, 50_000)],
            ..TsHeadInfo::default()
        };
        // Target 115 000: the first PES lands at 120 000, 20 000 after the
        // last — 9.26 MP2 frames.
        assert_eq!(splice_whole_frames(&cont, &head, 115_000), 0, "no length known: no move");
        cont.ts_last_audio_au = vec![(0x44F, 1_152, 48_000)];
        assert_eq!(splice_whole_frames(&cont, &head, 115_000), 1_600, "to 21 600: ten frames");
        let aac_head = TsHeadInfo { audio_au: vec![(0x44F, 1_024, 48_000)], ..head.clone() };
        assert_eq!(splice_whole_frames(&cont, &aac_head, 115_000), 1_600, "the played length first");
        cont.ts_last_audio_au.clear();
        assert_eq!(splice_whole_frames(&cont, &aac_head, 115_000), 1_120, "else the head's: 21 120, 11 AAC frames");
    }

    /// A file records each audio PID's access-unit length as it plays (off
    /// its first PES that opens on a frame header), for the next splice.
    #[test]
    fn a_playing_file_records_its_audio_frame_length() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pes_start_packet, pmt_section};
        let mut cont = SpliceContinuity::default();
        let mut splice = TsFileSplice::new(0, None);
        splice.splice_offset_27m = Some(0);
        let mut out = Vec::new();
        splice.push(pat_packet(&[(1, 0x1000)], 0, 0), None, &mut cont, &mut out);
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[]), (0x03, 0x101, &[])]);
        splice.push(packetize_sections(0x1000, &[&pmt], 0)[0], None, &mut cont, &mut out);
        let mut a = pes_start_packet(0x101, 0, 0xC0, 90_000, None);
        let es = crate::engine::ts_parse::pes_payload_offset(&a).unwrap();
        // Not a frame header yet (a PES opening mid-frame): nothing learned.
        splice.push(a, None, &mut cont, &mut out);
        assert!(splice.audio_au.is_empty());
        a[es..es + 4].copy_from_slice(&[0xFF, 0xFC, 0xA4, 0x00]);
        splice.push(a, None, &mut cont, &mut out);
        assert_eq!(splice.audio_au, vec![(0x101, 1_152, 48_000)]);
    }

    /// [`loop_fixture`] with real MP2 frame headers in its audio (a PES per
    /// 24 ms frame, stream_type 0x03), so the head shows the frame length.
    fn loop_fixture_mp2() -> Vec<u8> {
        let mut ts = loop_fixture();
        for p in ts.chunks_mut(TS_PACKET) {
            let pid = ((p[1] as u16 & 0x1F) << 8) | p[2] as u16;
            if pid == 0x1000 && p[1] & 0x40 != 0 {
                // The PMT: audio 0x0F -> 0x03, CRC again.
                let s = 5 + p[4] as usize;
                let len = (((p[s + 1] & 0x0F) as usize) << 8) | p[s + 2] as usize;
                let mut i = s + 12 + ((((p[s + 10] & 0x0F) as usize) << 8) | p[s + 11] as usize);
                while i + 5 <= s + 3 + len - 4 {
                    if ((p[i + 1] as u16 & 0x1F) << 8 | p[i + 2] as u16) == 0x101 {
                        p[i] = 0x03;
                    }
                    i += 5 + ((((p[i + 3] & 0x0F) as usize) << 8) | p[i + 4] as usize);
                }
                let crc = crate::engine::ts_parse::mpeg2_crc32(&p[s..s + 3 + len - 4]);
                p[s + 3 + len - 4..s + 3 + len].copy_from_slice(&crc.to_be_bytes());
            }
            if pid == 0x101 && p[1] & 0x40 != 0 {
                let es = crate::engine::ts_parse::pes_payload_offset(p).unwrap();
                p[es..es + 4].copy_from_slice(&[0xFF, 0xFD, 0xA4, 0x00]);
            }
        }
        ts
    }

    /// Across a loop, the audio's gap is a whole number of its frames: the
    /// re-encoder's frame grid then stays where the source's is (see
    /// `whole_audio_frames`). The fixture's audio would otherwise step
    /// 20 ms of PES time plus the splice's remainder.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_loop_leaves_whole_audio_frames_between_its_files() {
        let ts = loop_fixture_mp2();
        let head = scan_ts_head(&ts, TS_PACKET, None);
        assert_eq!(head.audio_au, vec![(0x101, 1_152, 48_000)]);
        let trace = loop_ts_twice("mp2-loop.ts", &ts).await;
        let pts = pes_pts_of(&trace, 0x101);
        let steps: Vec<i64> = pts.windows(2).map(|w| pts_diff_90k(w[1], w[0])).collect();
        let splice: Vec<i64> = steps.iter().copied().filter(|s| *s != 1_800).collect();
        assert_eq!(splice.len(), 1, "one splice: {steps:?}");
        assert!(splice[0] > 1_800, "{splice:?}");
        assert_eq!(splice[0] % 2_160, 0, "step {} ticks", splice[0]);
    }

    /// A 384-byte AC-3 syncframe (48 kHz, 96 kbit/s) whose body is `fill`.
    fn ac3_frame(fill: u8) -> Vec<u8> {
        let mut f = vec![fill; 384];
        f[..6].copy_from_slice(&[0x0B, 0x77, 0, 0, 12, 8 << 3]);
        f
    }

    /// A one-second file cut out of a broadcast capture the way
    /// `tnt-paris-uhf-24.ts` is: its AC-3 track (0x101) opens with two
    /// packets continuing a frame whose start is not in the file, and its
    /// last PES carries only the first packet of its frame. Video and PCR
    /// as [`loop_fixture`]. Frame `k` is filled with byte `k + 1`, the
    /// leading continuation with 0x55.
    fn loop_fixture_cut_ac3() -> Vec<u8> {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, payload_packet, pes_packets, pmt_section};
        const T0: u64 = 10_000; // ms
        let mut ev: Vec<(u64, u8, [u8; TS_PACKET])> = Vec::new();
        ev.push((0, 0, pat_packet(&[(1, 0x1000)], 0, 0)));
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[]), (0x81, 0x101, &[])]);
        ev.push((0, 1, packetize_sections(0x1000, &[&pmt], 0)[0]));
        for _ in 0..2 {
            let mut p = payload_packet(0x101, 0);
            p[4..].fill(0x55);
            ev.push((0, 2, p));
        }
        for k in 0..50u64 {
            let t = k * 20;
            let pcr = crate::engine::ts_parse::pcr_only_packet(0x100, 0, (T0 + t) * 27_000, false);
            ev.push((t, 3, pcr));
        }
        for k in 0..31u64 {
            let t = k * 32;
            let mut cc = 0;
            let ts = pes_packets(0x101, 0xBD, &ac3_frame(k as u8 + 1), (T0 + t + 50) * 90, &mut cc);
            let packets: Vec<[u8; TS_PACKET]> =
                ts.chunks(TS_PACKET).map(|c| c.try_into().unwrap()).collect();
            // The last frame is cut after its first packet.
            let keep = if k == 30 { 1 } else { packets.len() };
            for p in &packets[..keep] {
                ev.push((t, 4, *p));
            }
        }
        for k in 0..25u64 {
            let t = k * 40;
            let ts = (T0 + t + 100) * 90;
            let es = if k == 0 { SPS } else { P_SLICE };
            let order = if k == 0 { 2 } else { 5 };
            ev.push((t, order, video_pes(0x100, 0, ts, Some(ts), es)));
        }
        ev.sort_by_key(|(t, o, _)| (*t, *o));
        ev.iter().flat_map(|(_, _, p)| p.iter().copied()).collect()
    }

    /// The leading continuation packets of a file cut mid-PES are dropped
    /// on its audio as on its video, so at the loop the shared framer sees
    /// the truncated last frame cut short by the next file's first PES and
    /// discards it — every access unit it cuts is a whole frame of the
    /// file. They used to be appended to the truncated frame (its PES still
    /// owed the bytes, the CC ran on), and the frame they made decoded a
    /// burst of up to full scale at every loop on every re-encoding output.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_loop_never_glues_a_files_leading_continuation_onto_its_truncated_last_frame() {
        use crate::engine::audio_au::{AuCutter, AuFormat};
        let ts = loop_fixture_cut_ac3();
        assert_eq!(scan_ts_head(&ts, TS_PACKET, None).es_pids, vec![0x100, 0x101]);
        let trace = loop_ts_twice("cut-ac3.ts", &ts).await;
        let audio: Vec<&[u8]> = trace
            .iter()
            .flat_map(|(_, b)| b.chunks(TS_PACKET))
            .filter(|p| ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == 0x101)
            .collect();
        assert!(
            !audio.iter().any(|p| p[4..].iter().all(|&b| b == 0x55)),
            "no leading continuation packet goes out"
        );
        let mut cutter = AuCutter::new(AuFormat::Ac3);
        let mut aus = Vec::new();
        for p in &audio {
            cutter.push_packet(p);
            aus.extend(std::iter::from_fn(|| cutter.next(false)));
        }
        aus.extend(std::iter::from_fn(|| cutter.next(true)));
        let fills: Vec<u8> = aus.iter().map(|a| a.data[100]).collect();
        assert!(aus.iter().all(|a| a.data == ac3_frame(a.data[100])), "every access unit a whole frame: {fills:?}");
        assert_eq!(aus.len(), 60, "both loops' 30 whole frames: {fills:?}");
        // Each loop's truncated frame stays home (`scan_ts_tail`): nothing
        // reaches the framer that is not a whole frame.
        assert_eq!(cutter.take_discarded(), 0, "nothing to discard");
    }

    /// [`loop_fixture_cut_ac3`] as an MPTS capture can lay it out: its
    /// leading continuation packets first, its first PAT and PMT behind
    /// 2 900 null packets — past the 512 KB the head scan reads.
    fn loop_fixture_cut_ac3_late_psi() -> Vec<u8> {
        let ts = loop_fixture_cut_ac3();
        let mut packets: Vec<[u8; TS_PACKET]> = ts.chunks(TS_PACKET).map(|c| c.try_into().unwrap()).collect();
        let pid = |p: &[u8; TS_PACKET]| (p[1] as u16 & 0x1F) << 8 | p[2] as u16;
        let psi: Vec<[u8; TS_PACKET]> = packets.iter().filter(|p| matches!(pid(p), 0 | 0x1000)).take(2).copied().collect();
        assert_eq!(psi.len(), 2, "the PAT and PMT");
        packets.retain(|p| !psi.contains(p));
        let after_cont = packets.iter().rposition(|p| pid(p) == 0x101 && p[4..].iter().all(|&b| b == 0x55)).unwrap() + 1;
        let mut tail = packets.split_off(after_cont);
        packets.extend(std::iter::repeat_n(TS_NULL_PACKET, 2_900));
        packets.extend(psi);
        packets.append(&mut tail);
        packets.concat()
    }

    /// The bench's `tnt-paris-uhf-24.ts`: the MPTS played whole, its first
    /// PAT 1.5 MB in. The head scan saw no PMT, and the in-stream PMT gates
    /// only a PID nothing of which has gone out — the audio's leading
    /// continuation had — so nothing was gated, and those packets went out
    /// at every loop after the truncated last frame: completed with them, it
    /// decoded a burst of up to full scale on every RTMP / HLS re-encode,
    /// and on a TS output took the loop's clock fill back from the next
    /// loop's programme (`ClockFill`). Until the PSI is known every PID's
    /// head is gated, so they stay home, and (`scan_ts_tail`) so does the
    /// truncated frame.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_whose_psi_lies_past_the_head_still_drops_its_leading_continuation() {
        use crate::engine::audio_au::{AuCutter, AuFormat};
        let ts = loop_fixture_cut_ac3_late_psi();
        let head = scan_ts_head(&ts[..512 * 1024], TS_PACKET, None);
        assert!(head.es_pids.is_empty(), "the head scan sees no PMT");
        let trace = loop_ts_twice("cut-ac3-late-psi.ts", &ts).await;
        let audio: Vec<&[u8]> = trace
            .iter()
            .flat_map(|(_, b)| b.chunks(TS_PACKET))
            .filter(|p| ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == 0x101)
            .collect();
        assert!(
            !audio.iter().any(|p| p[4..].iter().all(|&b| b == 0x55)),
            "no leading continuation packet goes out"
        );
        let mut cutter = AuCutter::new(AuFormat::Ac3);
        let mut aus = Vec::new();
        for p in &audio {
            cutter.push_packet(p);
            aus.extend(std::iter::from_fn(|| cutter.next(false)));
        }
        aus.extend(std::iter::from_fn(|| cutter.next(true)));
        let fills: Vec<u8> = aus.iter().map(|a| a.data[100]).collect();
        assert!(aus.iter().all(|a| a.data == ac3_frame(a.data[100])), "every access unit a whole frame: {fills:?}");
        assert_eq!(aus.len(), 60, "both loops' 30 whole frames: {fills:?}");
        assert_eq!(cutter.take_discarded(), 0);
    }

    /// The gate on its own: before the PSI is known, a PID's leading
    /// continuation is dropped whatever it is (a PCR it carries leaves
    /// adaptation-field-only); once every PMT the PAT names has parsed, a
    /// PID no PMT names passes from its first packet.
    #[test]
    fn before_the_psi_is_known_every_pids_head_is_gated() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, payload_packet, pes_start_packet, pmt_section};
        let mut splice = TsFileSplice::new(0, None);
        let mut cont = SpliceContinuity::default();
        let mut out = Vec::new();
        let pid_of = |p: &[u8; TS_PACKET]| (p[1] as u16 & 0x1F) << 8 | p[2] as u16;
        splice.push(payload_packet(0x101, 3), None, &mut cont, &mut out);
        splice.push(with_pcr(payload_packet(0x100, 7), 27_000_000), Some(0x100), &mut cont, &mut out);
        assert_eq!(out.len(), 1, "only the PCR goes out");
        assert_eq!(pid_of(&out[0]), 0x100);
        assert!(!crate::engine::ts_parse::ts_has_payload(&out[0]), "adaptation-field-only");
        out.clear();
        splice.push(pes_start_packet(0x101, 4, 0xC0, 900_000, None), None, &mut cont, &mut out);
        splice.push(payload_packet(0x101, 5), None, &mut cont, &mut out);
        assert_eq!(out.len(), 2, "from its first PES start on");
        out.clear();
        splice.push(pat_packet(&[(1, 0x1000)], 0, 0), None, &mut cont, &mut out);
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[]), (0x03, 0x101, &[])]);
        splice.push(packetize_sections(0x1000, &[&pmt], 0)[0], None, &mut cont, &mut out);
        assert!(splice.psi_learned());
        out.clear();
        splice.push(payload_packet(0x0200, 0), None, &mut cont, &mut out);
        assert_eq!(out.len(), 1, "after the PSI, a PID no PMT names is not gated");
    }

    /// The splice learns its PMT PIDs and each program's streams from the
    /// tables in force: a PAT naming another PMT PID and a PMT naming
    /// another audio PID, each announcing the next table
    /// (`current_next_indicator` 0), teach it nothing. Read as the tables,
    /// the PAT took the program's PMT PID away and the PMT named the
    /// announced audio, whose PTS then set the next file's anchor.
    #[test]
    fn the_splice_learns_from_the_tables_in_force() {
        use crate::engine::ts_test_fixtures::{
            announced, announced_section, packetize_sections, pat_packet, pmt_section,
        };
        let pmt = |audio: u16, version: u8| {
            pmt_section(1, version, 0x100, &[], &[(0x1B, 0x100, &[]), (0x03, audio, &[])])
        };
        let mut splice = TsFileSplice::new(0, None);
        let mut cont = SpliceContinuity::default();
        let mut out = Vec::new();
        for pkt in [
            pat_packet(&[(1, 0x1000)], 0, 0),
            announced(pat_packet(&[(1, 0x1100)], 1, 1)),
            packetize_sections(0x1000, &[&pmt(0x101, 0)], 0)[0],
            packetize_sections(0x1000, &[&announced_section(pmt(0x105, 1))], 1)[0],
        ] {
            splice.push(pkt, Some(0x100), &mut cont, &mut out);
        }
        assert_eq!(splice.pat_pmt_pids, [0x1000]);
        assert!(splice.psi_learned());
        assert_eq!(splice.audio_pids, HashSet::from([0x101]));
    }

    /// A source announcing its next PAT may send it ahead of the PAT in
    /// force in every PAT packet. The splice, its PSI repetition and the
    /// head scan read the PAT in force behind it. Passing the whole packet
    /// over, they learned no PMT PID from a file holding only such PAT
    /// packets: the splice no program, the repetition nothing to repeat
    /// across a splice, the head scan no stream (edge#212).
    #[test]
    fn the_pat_in_force_behind_the_next_one_is_read() {
        use crate::engine::ts_test_fixtures::{
            next_pat_then_pat_in_force, packetize_sections, pmt_section,
        };
        let both = next_pat_then_pat_in_force(&[(1, 0x1100)], &[(1, 0x1000)], 0, 0);
        let es: &[(u8, u16, &[u8])] = &[(0x1B, 0x100, &[]), (0x03, 0x101, &[])];
        let pmt = packetize_sections(0x1000, &[&pmt_section(1, 0, 0x100, &[], es)], 0)[0];
        let mut splice = TsFileSplice::new(0, None);
        let mut cont = SpliceContinuity::default();
        let mut out = Vec::new();
        for pkt in [both, pmt] {
            splice.push(pkt, Some(0x100), &mut cont, &mut out);
        }
        assert_eq!(splice.pat_pmt_pids, [0x1000]);
        assert_eq!(splice.audio_pids, HashSet::from([0x101]));
        let ms = 1_000_000u64;
        let mut r = PsiRepeat::default();
        r.observe(&both, Some(1_000 * ms));
        r.observe(&pmt, Some(1_000 * ms));
        assert_eq!(r.pmt_pids, [0x1000]);
        r.open_file();
        assert_eq!(r.due(1_301 * ms), vec![both, pmt], "the PAT and PMT repeated");
        let mut ts = both.to_vec();
        ts.extend_from_slice(&pmt);
        assert_eq!(scan_ts_head(&ts, TS_PACKET, None).es_pids, vec![0x100, 0x101]);
    }

    /// An ADTS frame of `len` bytes (AAC-LC, 48 kHz, stereo, no CRC) whose
    /// body is `fill`.
    fn adts_frame(len: usize, fill: u8) -> Vec<u8> {
        let mut f = vec![fill; len];
        f[..7].copy_from_slice(&[
            0xFF,
            0xF1,
            (1 << 6) | (3 << 2),
            (2 << 6) | ((len >> 11) as u8 & 0x03),
            (len >> 3) as u8,
            ((len as u8) << 5) | 0x1F,
            0xFC,
        ]);
        f
    }

    /// A one-second file whose AAC (0x101) straddles its PES as NHK's 1seg
    /// services carry it — 246-byte ADTS frames (frame `k` filled with
    /// `k + 1`) cut into PES of 720 bytes, data_alignment_indicator 0 — cut
    /// out of a capture: its first PES opens 146 bytes from the end of frame
    /// 0, and its last frame, 46, stops 70 bytes short, in a last PES
    /// short of the length it declares. `whole`: frame 46 complete instead,
    /// the last PES as long as it says. Video and PCR as
    /// [`loop_fixture_cut_ac3`].
    fn loop_fixture_straddling_adts(whole: bool) -> Vec<u8> {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        const T0: u64 = 10_000; // ms
        const FRAME: usize = 246;
        let es: Vec<u8> = (0..47u8).flat_map(|k| adts_frame(FRAME, k + 1)).collect();
        let end = if whole { es.len() } else { es.len() - 70 };
        let es = &es[100..end];
        let mut ev: Vec<(u64, u8, [u8; TS_PACKET])> = Vec::new();
        ev.push((0, 0, pat_packet(&[(1, 0x1000)], 0, 0)));
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[]), (0x0F, 0x101, &[])]);
        ev.push((0, 1, packetize_sections(0x1000, &[&pmt], 0)[0]));
        for k in 0..50u64 {
            let t = k * 20;
            ev.push((t, 3, crate::engine::ts_parse::pcr_only_packet(0x100, 0, (T0 + t) * 27_000, false)));
        }
        let mut cc = 0u8;
        for (j, chunk) in es.chunks(720).enumerate() {
            // The PTS of the first frame that starts in this PES.
            let first = (100 + j * 720).div_ceil(FRAME) as u64;
            let t = first * 1_024 * 1_000 / 48_000;
            let mut pes = vec![0x00, 0x00, 0x01, 0xC0];
            pes.extend_from_slice(&(8u16 + 720).to_be_bytes());
            pes.extend_from_slice(&[0x80, 0x80, 0x05]);
            let mut stamp = [0u8; 5];
            crate::engine::ts_test_fixtures::put_ts(&mut stamp, 0x2, (T0 + t + 50) * 90);
            pes.extend_from_slice(&stamp);
            pes.extend_from_slice(chunk);
            for part in pes.chunks(184) {
                let mut p = [0xFFu8; TS_PACKET];
                p[0] = SYNC_BYTE;
                p[1] = if part.as_ptr() == pes.as_ptr() { 0x40 } else { 0x00 } | 0x01;
                p[2] = 0x01;
                if part.len() == 184 {
                    p[3] = 0x10 | cc;
                    p[4..].copy_from_slice(part);
                } else {
                    p[3] = 0x30 | cc;
                    let af = 184 - part.len();
                    p[4] = (af - 1) as u8;
                    if af > 1 {
                        p[5] = 0x00;
                    }
                    p[TS_PACKET - part.len()..].copy_from_slice(part);
                }
                cc = (cc + 1) & 0x0F;
                ev.push((t, 4, p));
            }
        }
        for k in 0..25u64 {
            let t = k * 40;
            let ts = (T0 + t + 100) * 90;
            let es = if k == 0 { SPS } else { P_SLICE };
            let order = if k == 0 { 2 } else { 5 };
            ev.push((t, order, video_pes(0x100, 0, ts, Some(ts), es)));
        }
        ev.sort_by_key(|(t, o, _)| (*t, *o));
        ev.iter().flat_map(|(_, _, p)| p.iter().copied()).collect()
    }

    /// Where the tail scan cuts: a frame straddling into a last PES its
    /// file does not finish is cut where it starts — inside the PES before,
    /// which then declares only what it keeps; a cut AC-3 frame alone in
    /// its PES takes its PES with it; a file whose audio ends on a whole
    /// frame is left alone, and so is an audio track the shared cutter
    /// does not frame whose last PES is whole.
    #[test]
    fn the_tail_scan_cuts_each_audio_pid_after_its_last_whole_frame() {
        use crate::engine::audio_au::{AuCutter, AuFormat};
        let ts = loop_fixture_straddling_adts(false);
        let trims = scan_ts_tail(&ts, 0, TS_PACKET, &[]);
        assert_eq!(trims.len(), 1, "{trims:?}");
        let t = &trims[0];
        assert_eq!(t.pid, 0x101);
        // Applied, the PID's stream ends on a whole frame and every PES
        // carries the length it declares.
        let mut kept = Vec::new();
        for (i, p) in ts.chunks(TS_PACKET).enumerate() {
            let mut p: [u8; TS_PACKET] = p.try_into().unwrap();
            if apply_tail_trims(&mut p, (i * TS_PACKET) as u64, &trims) {
                kept.push(p);
            }
        }
        let audio: Vec<&[u8; TS_PACKET]> =
            kept.iter().filter(|p| ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == 0x101).collect();
        let mut cutter = AuCutter::new(AuFormat::Adts);
        let mut aus = Vec::new();
        for p in &audio {
            cutter.push_packet(*p);
            aus.extend(std::iter::from_fn(|| cutter.next(false)));
        }
        assert_eq!(cutter.take_discarded(), 146, "the head's partial frame");
        aus.extend(std::iter::from_fn(|| cutter.next(true)));
        assert_eq!(cutter.take_discarded(), 0, "no partial frame at the end");
        assert_eq!(aus.len(), 45, "frames 1 to 45");
        assert_eq!(aus.last().unwrap().data, adts_frame(246, 46));
        let mut pes: Vec<Vec<u8>> = Vec::new();
        for p in &audio {
            let payload = &p[crate::engine::ts_parse::ts_payload_offset(*p)..];
            if p[1] & 0x40 != 0 {
                pes.push(payload.to_vec());
            } else if let Some(last) = pes.last_mut() {
                last.extend_from_slice(payload);
            }
        }
        for (i, b) in pes.iter().enumerate() {
            assert_eq!(u16::from_be_bytes([b[4], b[5]]) as usize, b.len() - 6, "PES {i} carries what it declares");
        }
        // Frame 46 starts 6 bytes before the end of the second-to-last
        // PES (100 + 15 * 720 = 46 * 246 + 6), which keeps 714 bytes.
        assert_eq!(pes.len(), 16, "the last PES has gone");
        assert!(t.pes_len.is_some() && t.keep > 0, "{t:?}");
        // A whole end, and a cut AC-3 frame alone in its PES.
        assert!(scan_ts_tail(&loop_fixture_straddling_adts(true), 0, TS_PACKET, &[]).is_empty());
        let ac3 = loop_fixture_cut_ac3();
        let trims = scan_ts_tail(&ac3, 0, TS_PACKET, &[]);
        let last_pes_at = ac3
            .chunks(TS_PACKET)
            .rposition(|p| p[1] & 0x40 != 0 && ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == 0x101)
            .unwrap();
        assert_eq!(trims, vec![TailTrim { pid: 0x101, cut_at: (last_pes_at * TS_PACKET) as u64, keep: 0, pes_len: None }]);
        // Read from another offset (a 4 MB tail of a longer file), the
        // offsets follow; with no PAT in it the head names the audio.
        assert!(scan_ts_tail(&ac3[188..], 188, TS_PACKET, &[]).is_empty(), "no audio known");
        let trims = scan_ts_tail(&ac3[188..], 188, TS_PACKET, &[(0x101, Some(AuFormat::Ac3))]);
        assert_eq!(trims[0].cut_at, (last_pes_at * TS_PACKET) as u64);
        // A track the cutter does not frame: its last PES whole is left
        // alone, cut short it goes.
        assert!(scan_ts_tail(&ac3, 0, TS_PACKET, &[(0x101, None)]).len() == 1, "the PMT's framing wins");
        let unframed: Vec<u8> = ac3
            .chunks(TS_PACKET)
            .filter(|p| ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) != 0)
            .flatten()
            .copied()
            .collect();
        let trims = scan_ts_tail(&unframed, 0, TS_PACKET, &[(0x101, None)]);
        assert_eq!(trims.len(), 1, "the cut last PES");
        assert_eq!((trims[0].keep, trims[0].pes_len), (0, None));
        // However the walk goes, no cut reaches back past the PID's
        // second-to-last PES start: here every PES is one packet with CC 0
        // and a lone header whose frame runs past it (a fixture, but a
        // stream the walk keeps restarting on). Taken for duplicates, its
        // packets once left only the first PES to judge, and the whole PID
        // went from there.
        let mp2 = loop_fixture_mp2();
        let starts: Vec<u64> = mp2
            .chunks(TS_PACKET)
            .enumerate()
            .filter(|(_, p)| p[1] & 0x40 != 0 && ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == 0x101)
            .map(|(i, _)| (i * TS_PACKET) as u64)
            .collect();
        for t in scan_ts_tail(&mp2, 0, TS_PACKET, &[]) {
            assert!(t.cut_at >= starts[starts.len() - 2], "{t:?}");
        }
    }

    /// A PAT naming another PMT PID and a PMT naming the audio as AAC, each
    /// announcing the next table (`current_next_indicator` 0), ahead of the
    /// tables in force: the head and tail scans read the program in force —
    /// its streams, and its AC-3 audio cut as AC-3. The head scan took the
    /// announced PAT for the file's (finding no PMT) and the announced PMT
    /// for the program's; the tail scan the same, framing the audio as the
    /// announced PMT named it.
    #[test]
    fn the_head_and_tail_scans_read_the_tables_in_force() {
        use crate::engine::audio_au::AuFormat;
        use crate::engine::ts_test_fixtures::{
            announced, announced_section, packetize_sections, pat_packet, pmt_section,
        };
        let fixture = loop_fixture_cut_ac3();
        let es: &[(u8, u16, &[u8])] = &[(0x1B, 0x100, &[]), (0x0F, 0x101, &[])];
        let next_pmt = announced_section(pmt_section(1, 1, 0x100, &[], es));
        let mut ts = announced(pat_packet(&[(1, 0x1100)], 1, 15)).to_vec();
        ts.extend_from_slice(&fixture[..TS_PACKET]);
        ts.extend_from_slice(&packetize_sections(0x1000, &[&next_pmt], 15)[0]);
        ts.extend_from_slice(&fixture[TS_PACKET..]);
        let head = scan_ts_head(&ts, TS_PACKET, None);
        assert_eq!(head.es_pids, vec![0x100, 0x101]);
        assert_eq!(head.audio_es, vec![(0x101, Some(AuFormat::Ac3))]);
        let last_pes_at = ts
            .chunks(TS_PACKET)
            .rposition(|p| p[1] & 0x40 != 0 && ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == 0x101)
            .unwrap();
        let trims = scan_ts_tail(&ts, 0, TS_PACKET, &[]);
        let cut_at = (last_pes_at * TS_PACKET) as u64;
        assert_eq!(trims, vec![TailTrim { pid: 0x101, cut_at, keep: 0, pes_len: None }]);
    }

    /// N3: the straddling AAC's truncated last frame never reaches an output
    /// at a loop. It used to: the next file's first PES opens mid-frame, so
    /// the shared framer could not tell the frame was cut short, and
    /// completed it with the next file's first 70 bytes — a frame of
    /// garbage every passthrough output forwarded once per loop, and every
    /// re-encode decoded (fdk 0x4002).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_loop_never_completes_a_cut_last_frame_with_the_next_files_head() {
        use crate::engine::audio_au::{AuCutter, AuFormat};
        let ts = loop_fixture_straddling_adts(false);
        let trace = loop_ts_twice("straddling-adts.ts", &ts).await;
        let audio: Vec<&[u8]> = trace
            .iter()
            .flat_map(|(_, b)| b.chunks(TS_PACKET))
            .filter(|p| ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == 0x101)
            .collect();
        let mut cutter = AuCutter::new(AuFormat::Adts);
        let mut aus = Vec::new();
        for p in &audio {
            cutter.push_packet(p);
            aus.extend(std::iter::from_fn(|| cutter.next(false)));
        }
        aus.extend(std::iter::from_fn(|| cutter.next(true)));
        let fills: Vec<u8> = aus.iter().map(|a| a.data[100]).collect();
        assert!(
            aus.iter().all(|a| a.data == adts_frame(246, a.data[100])),
            "every access unit a whole frame of the file: {fills:?}"
        );
        assert_eq!(aus.len(), 90, "both loops' frames 1 to 45: {fills:?}");
        assert_eq!(cutter.take_discarded(), 2 * 146, "each loop's leading partial frame, nothing else");
    }

    /// An audio PID's carry is the longest of its recent PES steps — but a
    /// hole among them (a 400 ms dropout between 120 ms PES) is no PES and
    /// does not set it; a muxer's own two- / three-frame alternation does.
    #[test]
    fn an_audio_hole_is_not_carried_across_a_splice() {
        let mut e = EsLast::new(0x101, false, 900_000);
        let mut t = 900_000u64;
        for k in 0..9 {
            // Eight steps kept: seven PES of 120 ms and, fourth from the
            // end, 120 ms of PES plus a 400 ms hole.
            t += if k == 5 { 10_800 + 36_000 } else { 10_800 };
            e.observe(t);
        }
        assert_eq!(e.carry(), 10_800, "the PES, not the hole");
        // A muxer alternating two- and three-frame PES ends on either.
        let mut e = EsLast::new(0x101, false, 900_000);
        let mut t = 900_000u64;
        for k in 0..8 {
            t += if k % 2 == 0 { 3_840 } else { 5_760 };
            e.observe(t);
        }
        assert_eq!(e.carry(), 5_760);
        // One step known: it is all there is to go on.
        let mut e = EsLast::new(0x101, false, 900_000);
        e.observe(900_000 + 16_500);
        assert_eq!(e.carry(), 16_500);
        // None: the splice guard.
        assert_eq!(EsLast::new(0x101, false, 900_000).carry(), SPLICE_GUARD_TICKS_90K);
    }

    /// The splice guard's bookkeeping: a table owed goes out again once
    /// 300 ms went by, once per 300 ms, until the new file sends it; a
    /// playlist file whose PAT drops a PMT PID drops that table; nothing
    /// is repeated more than 3 s after the file opened.
    #[test]
    fn psi_repeat_owes_each_table_until_the_new_file_sends_it() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let ms = 1_000_000u64;
        let mut r = PsiRepeat::default();
        let pat = pat_packet(&[(1, 0x1000)], 0, 0);
        let pmt = packetize_sections(0x1000, &[&pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[])])], 0)[0];
        r.observe(&pat, Some(1_000 * ms));
        r.observe(&pmt, Some(1_000 * ms));
        assert!(!r.guarding(), "nothing owed within a file");
        r.open_file();
        assert!(r.guarding());
        assert!(r.due(1_200 * ms).is_empty());
        assert_eq!(r.due(1_301 * ms), vec![pat, pmt]);
        assert!(r.due(1_600 * ms).is_empty());
        assert_eq!(r.due(1_601 * ms), vec![pat, pmt]);
        // The new file sends its PAT (the PMT PID moved): the old PMT is
        // no longer owed, nor is the PAT.
        let pat2 = pat_packet(&[(1, 0x2000)], 0, 0);
        r.observe(&pat2, Some(1_850 * ms));
        assert!(!r.guarding());
        assert!(r.due(2_400 * ms).is_empty());
        // Another splice that never sends its PSI: repeated for 3 s only.
        r.open_file();
        assert_eq!(r.due(2_400 * ms), vec![pat2]);
        assert_eq!(r.due(2_701 * ms), vec![pat2]);
        assert!(r.due(5_401 * ms).is_empty(), "past the guard");
        assert!(!r.guarding());
    }

    /// A PAT or PMT announcing the next table (`current_next_indicator` 0)
    /// is not a copy of the table to repeat across a splice, nor does it
    /// move the PMT PIDs or count as the new file sending its table:
    /// repeated as the last copy, no receiver honouring the indicator takes
    /// it for the table in force.
    #[test]
    fn psi_repeat_keeps_the_tables_in_force() {
        use crate::engine::ts_test_fixtures::{
            announced, announced_section, packetize_sections, pat_packet, pmt_section,
        };
        let ms = 1_000_000u64;
        let mut r = PsiRepeat::default();
        let pat = pat_packet(&[(1, 0x1000)], 0, 0);
        let pmt = packetize_sections(0x1000, &[&pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[])])], 0)[0];
        let next_pmt = announced_section(pmt_section(1, 1, 0x101, &[], &[(0x24, 0x101, &[])]));
        let next_pmt = packetize_sections(0x1000, &[&next_pmt], 1)[0];
        let next_pat = announced(pat_packet(&[(1, 0x2000)], 1, 1));
        for pkt in [pat, pmt, next_pmt, next_pat] {
            r.observe(&pkt, Some(1_000 * ms));
        }
        assert_eq!(r.pmt_pids, [0x1000]);
        r.open_file();
        r.observe(&next_pat, Some(1_100 * ms));
        r.observe(&next_pmt, Some(1_100 * ms));
        assert!(r.guarding(), "the new file has not sent its tables");
        assert_eq!(r.due(1_301 * ms), vec![pat, pmt]);
    }

    /// A file this input muxes itself (an MP4, an image slate) between two
    /// TS files: nothing of the first TS file's PSI is owed to the second.
    /// Kept, the first file's PAT and PMT — seconds old, so due at once —
    /// went out at the second's head, describing neither.
    #[test]
    fn a_muxed_file_between_two_ts_files_leaves_nothing_owed() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let ms = 1_000_000u64;
        let mut cont = SpliceContinuity::default();
        cont.open_file("a.ts");
        let pat = pat_packet(&[(1, 0x1000)], 0, 0);
        let pmt = packetize_sections(0x1000, &[&pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[])])], 0)[0];
        cont.psi.observe(&pat, Some(1_000 * ms));
        cont.psi.observe(&pmt, Some(1_000 * ms));
        cont.close_file(900_000);
        cont.open_muxed_file("b.mp4");
        cont.close_file(1_800_000);
        cont.open_file("c.ts");
        assert!(!cont.psi.guarding(), "nothing owed to c.ts");
        assert!(cont.psi.due(9_000 * ms).is_empty());
        // TS to TS still repeats.
        cont.psi.observe(&pat, Some(9_000 * ms));
        cont.psi.observe(&pmt, Some(9_000 * ms));
        cont.open_file("c.ts");
        assert_eq!(cont.psi.due(9_400 * ms), vec![pat, pmt]);
    }

    /// The new file's PMT spans two packets and the old copy falls due
    /// between them: it waits until the new unit is through (then the new
    /// file has sent the table, and nothing is owed). Repeated there, the
    /// old unit's PUSI cut the new section short.
    #[test]
    fn an_old_pmt_never_lands_inside_the_new_files_pmt() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let ms = 1_000_000u64;
        let mut r = PsiRepeat::default();
        let pat = pat_packet(&[(1, 0x1000)], 0, 0);
        let old = packetize_sections(0x1000, &[&pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[])])], 0)[0];
        r.observe(&pat, Some(1_000 * ms));
        r.observe(&old, Some(1_000 * ms));
        r.open_file();
        // The new PMT: 200 bytes of descriptors on its video ES.
        let mut desc = vec![0xF0u8, 198];
        desc.resize(200, 0x55);
        let new = packetize_sections(0x1000, &[&pmt_section(1, 1, 0x100, &[], &[(0x24, 0x100, &desc)])], 0);
        assert_eq!(new.len(), 2, "a two-packet PMT");
        r.observe(&pat, Some(1_250 * ms));
        r.observe(&new[0], Some(1_250 * ms));
        assert!(r.due(1_400 * ms).is_empty(), "the new unit is in flight");
        r.observe(&new[1], Some(1_400 * ms));
        assert!(!r.guarding(), "the new file sent its PMT");
        assert!(r.due(1_800 * ms).is_empty());
        // An old unit left mid-flight by the previous file does not hold
        // the repeat back.
        let mut r = PsiRepeat::default();
        r.observe(&pat, Some(1_000 * ms));
        r.observe(&old, Some(1_000 * ms));
        r.observe(&new[0], Some(1_100 * ms));
        r.open_file();
        assert_eq!(r.due(1_400 * ms), vec![pat, old]);
    }

    /// As above with 400 ms of tail and a 300 ms splice: due 50 ms after
    /// the file's end, the copies ride the splice's filler PCRs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_pat_and_pmt_ride_the_splice_fillers_when_due() {
        assert_psi_repeated(&loop_ts_twice("psi-gap.ts", &loop_fixture_sparse_psi([200, 600], 300)).await);
    }

    fn assert_psi_repeated(trace: &[(u64, bytes::Bytes)]) {
        let mut at: std::collections::HashMap<u16, Vec<u64>> = Default::default();
        let mut cc: std::collections::HashMap<u16, u8> = Default::default();
        let mut pmts: Vec<Vec<u8>> = Vec::new();
        for (deadline, b) in trace {
            for p in b.chunks(TS_PACKET) {
                let pid = (p[1] as u16 & 0x1F) << 8 | p[2] as u16;
                if pid != 0 && pid != 0x1000 {
                    continue;
                }
                if let Some(prev) = cc.insert(pid, p[3] & 0x0F) {
                    assert_eq!((prev + 1) & 0x0F, p[3] & 0x0F, "CC on 0x{pid:X}");
                }
                if p[1] & 0x40 != 0 {
                    at.entry(pid).or_default().push(*deadline);
                }
                if pid == 0x1000 {
                    pmts.push(p[4..].to_vec());
                }
            }
        }
        for pid in [0u16, 0x1000] {
            let t = &at[&pid];
            assert!(t.len() >= 5, "0x{pid:X}: {} tables", t.len());
            let worst = t.windows(2).map(|w| w[1].saturating_sub(w[0])).max().unwrap();
            assert!(worst <= 500_000_000, "0x{pid:X}: {} ms without it", worst / 1_000_000);
        }
        assert!(pmts.windows(2).all(|w| w[0] == w[1]), "every PMT the same section");
    }

    /// Every PES timestamp on `pid` in a pacer trace, in order.
    fn pes_pts_of(trace: &[(u64, bytes::Bytes)], pid: u16) -> Vec<u64> {
        trace
            .iter()
            .flat_map(|(_, b)| b.chunks(TS_PACKET))
            .filter(|p| ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == pid && p[1] & 0x40 != 0)
            .filter_map(crate::engine::ts_parse::extract_pes_pts)
            .collect()
    }

    /// The head scan takes the video of the program whose PCR comes first
    /// (the anchor's), not the PAT's first program's, and records every PCR
    /// PID's first PCR.
    #[test]
    fn the_head_scan_takes_the_anchor_programs_video() {
        let info = scan_ts_head(&mpts_fixture(), TS_PACKET, None);
        assert_eq!(info.first_pcr.map(|(p, _)| p), Some(0x200));
        assert_eq!(info.video, Some((0x200, 0x1B)));
        assert_eq!(
            info.first_pcrs,
            vec![(0x200, 10_000 * 27_000), (0x100, 11_200 * 27_000)]
        );
    }

    /// Every other PCR PID's gap is cut into equal steps of at most 35 ms
    /// over the anchor's wall gap — its own gap 29 ms longer than the
    /// anchor's included — and stops short of its first PCR in the next
    /// file; a program that steps back gets none.
    #[test]
    fn splice_fillers_spread_every_programs_gap() {
        let ms = 27_000u64;
        let (deadline, now) = (1_000_000_000u64, 1_000_000_000u64);
        let (epoch, anchor) = ts_loop_carry(deadline, 5_000 * ms, 5_300 * ms, now).unwrap();
        let gap_ns = epoch - deadline;
        let others = [(0x100u16, 9_000 * ms, 9_329 * ms), (0x300, 7_000 * ms, 6_990 * ms)];
        let groups = splice_fillers(0x200, &anchor, deadline, gap_ns, &others, now);
        assert!(groups.windows(2).all(|w| w[0].0 < w[1].0), "deadline order");
        assert!(groups.iter().all(|(at, _)| *at > deadline && *at < epoch));
        let of = |pid: u16| -> Vec<u64> {
            groups.iter().flat_map(|(_, g)| g.iter().filter(|(p, _)| *p == pid).map(|(_, v)| *v)).collect()
        };
        assert_eq!(of(0x200), anchor.iter().map(|(v, _)| *v).collect::<Vec<_>>());
        let p = of(0x100);
        let mut chain = vec![9_000 * ms];
        chain.extend(&p);
        chain.push(9_329 * ms);
        assert!(chain.windows(2).all(|w| w[1] > w[0] && w[1] - w[0] <= 35 * ms), "{p:?}");
        assert!(of(0x300).is_empty(), "a step back gets no fillers");
    }

    /// An MPTS played whole, looped (the shape of the 770_H rig source). The
    /// splice anchor follows the anchor PCR's program: its audio and video,
    /// not the 1.2 s-ahead audio of the PAT's first program, which put the
    /// next loop 1.2 s out in every program. And every program's PCR keeps
    /// stepping by at most 40 ms across the splice — the anchor's through
    /// its fillers, program 1's through its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn looping_an_mpts_keeps_every_programs_pcr_within_40_ms() {
        let got = loop_ts_twice("loop-mpts.ts", &mpts_fixture()).await;
        assert_mpts_loop_follows_the_anchor(&got);
    }

    /// The anchor program's PMT spans two packets (a dozen ES with their
    /// descriptors on a broadcast MPTS): the splice reassembles it, so it
    /// still names the anchor program and its ES. Read off one packet it
    /// named neither, and the loop target followed program 1's audio, 1.2 s
    /// ahead — loop 2 started at 2.28 s instead of 1.06 s.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_two_packet_anchor_pmt_still_anchors_the_mpts_splice() {
        let shape = MptsShape { long_anchor_pmt: true, ..Default::default() };
        let got = loop_ts_twice("loop-mpts-long-pmt.ts", &mpts_fixture_with(shape)).await;
        assert_mpts_loop_follows_the_anchor(&got);
    }

    /// The loop of [`mpts_fixture`] follows the anchor program (see
    /// `looping_an_mpts_keeps_every_programs_pcr_within_40_ms`).
    fn assert_mpts_loop_follows_the_anchor(got: &[(u64, bytes::Bytes)]) {
        use crate::engine::ts_parse::extract_pcr;
        let mut pcrs: std::collections::BTreeMap<u16, Vec<u64>> = Default::default();
        // The file's own anchor PCRs, fillers left out (a filler datagram
        // holds nothing but adaptation-field-only PCRs and null packets, and
        // the PAT / PMT when they are owed across the splice).
        let mut file_anchor = Vec::new();
        for (_, b) in got {
            let filler = b.chunks(TS_PACKET).all(|p| {
                let pid = ((p[1] as u16 & 0x1F) << 8) | p[2] as u16;
                pid == 0x1FFF
                    || (p[3] & 0x30 == 0x20 && extract_pcr(p).is_some())
                    || pid == 0
                    || pid == 0x1000
                    || pid == 0x1100
            });
            for p in b.chunks(TS_PACKET) {
                let pid = ((p[1] as u16 & 0x1F) << 8) | p[2] as u16;
                if let Some(v) = extract_pcr(p) {
                    pcrs.entry(pid).or_default().push(v);
                    if pid == 0x200 && !filler {
                        file_anchor.push(v);
                    }
                }
            }
        }
        let anchor = &pcrs[&0x200];
        let other = &pcrs[&0x100];
        assert!(anchor.len() >= 100 && other.len() >= 100, "{} / {}", anchor.len(), other.len());
        // Loop 1 ends at anchor PCR 980 ms; the anchor program's audio ends
        // at 1030 ms and its video (DTS 1060 ms, lead 100 ms) asks for 1000:
        // loop 2 starts at 1060 ms — not past program 1's audio, 1.2 s ahead.
        let first2 = *file_anchor.iter().find(|v| **v > 980 * 27_000).unwrap();
        assert_eq!(first2, 1_060 * 27_000, "loop 2 starts {} ms in", first2 / 27_000);
        let step: u64 = anchor.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert!(step <= 35 * 27_000, "anchor steps within 35 ms (max {} ms)", step / 27_000);
        for w in other.windows(2) {
            assert!(
                w[1] > w[0] && w[1] - w[0] <= 40 * 27_000,
                "program 1 PCR {} -> {} ms",
                w[0] / 27_000,
                w[1] / 27_000
            );
        }
    }

    /// Audio whose PES run longer than the 30 ms splice guard (HE-AAC at
    /// 48 kHz: 42.67 ms, 3840 ticks): the next file's first PES on each PID
    /// lands one PES step past the last — where the last one ends — not
    /// 30 ms past its start, inside it. Program 1's audio runs longest, so
    /// its term sets the offset.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn looping_moves_each_audio_pid_past_its_last_pes_end() {
        let shape = MptsShape { p1_audio: 27, audio_steps: &[3_840], ..Default::default() };
        let got = loop_ts_twice("loop-mpts-he-aac.ts", &mpts_fixture_with(shape)).await;
        for pid in [0x101u16, 0x201] {
            let pts = pes_pts_of(&got, pid);
            assert!(pts.len() >= 40, "0x{pid:x}: {} PES", pts.len());
            for w in pts.windows(2) {
                assert!(
                    w[1] >= w[0] + 3_840,
                    "0x{pid:x}: PES at {} ms starts inside the one at {} ms",
                    w[1] / 90,
                    w[0] / 90
                );
            }
        }
        let p1 = pes_pts_of(&got, 0x101);
        let gap = p1.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert_eq!(gap, 3_840, "program 1 continues where its last PES ends");
    }

    /// Audio PES far longer than a video frame: ffmpeg's mpegtsenc fills an
    /// audio PES to 2930 bytes (half its 0.7 s mux delay at most) — 183 ms of
    /// AAC-LC at 128 kbps, 16 500 ticks. A step was only recorded within a
    /// video frame's 5–100 ms, so this one counted for nothing and the next
    /// file's first PES started 30 ms past the last one's start — 153 ms
    /// inside it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn looping_moves_audio_past_a_pes_longer_than_100_ms() {
        let shape = MptsShape { p1_audio: 6, audio_steps: &[16_500], ..Default::default() };
        let got = loop_ts_twice("loop-mpts-long-pes.ts", &mpts_fixture_with(shape)).await;
        for pid in [0x101u16, 0x201] {
            let pts = pes_pts_of(&got, pid);
            assert!(pts.len() >= 10, "0x{pid:x}: {} PES", pts.len());
            for w in pts.windows(2) {
                assert!(
                    w[1] >= w[0] + 16_500,
                    "0x{pid:x}: PES at {} ms starts inside the one at {} ms",
                    w[1] / 90,
                    w[0] / 90
                );
            }
        }
        let p1 = pes_pts_of(&got, 0x101);
        let gap = p1.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert_eq!(gap, 16_500, "program 1 continues where its last PES ends");
    }

    /// A muxer alternating two- and three-frame PES (AAC-LC at 48 kHz: 3840
    /// and 5760 ticks) whose file ends on a three-frame PES after a two-frame
    /// one: the carry is the longest recent step, so the next file starts
    /// where that last PES ends. Carried by the last step alone (the length
    /// of the PES before it), the next file's first PES started a frame
    /// inside it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn looping_moves_audio_past_a_last_pes_longer_than_the_one_before() {
        let shape = MptsShape { p1_audio: 26, audio_steps: &[3_840, 5_760], ..Default::default() };
        let got = loop_ts_twice("loop-mpts-mixed-pes.ts", &mpts_fixture_with(shape)).await;
        let p1 = pes_pts_of(&got, 0x101);
        assert_eq!(p1.len(), 52, "two loops of 26 PES");
        // Each PES runs until the next one within a loop: 3840, 5760, ...
        for (i, w) in p1.windows(2).enumerate().filter(|(i, _)| *i != 25) {
            assert_eq!(w[1] - w[0], [3_840, 5_760][i % 26 % 2], "PES {i}");
        }
        assert_eq!(p1[26] - p1[25], 5_760, "loop 2 starts where the last (three-frame) PES ends");
    }

    /// Program 1's audio runs 100 ms longer than the anchor program's: the
    /// splice offset follows it too, so program 1's audio moves 30 ms past
    /// its last PES at the loop — anchored on the anchor program alone it
    /// overlapped itself by 70 ms — and every audio PTS on both programs
    /// keeps increasing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn looping_an_mpts_keeps_every_programs_audio_moving_forward() {
        use crate::engine::ts_parse::extract_pes_pts;
        let shape = MptsShape { p1_audio: 55, ..Default::default() };
        let got = loop_ts_twice("loop-mpts-audio.ts", &mpts_fixture_with(shape)).await;
        let mut audio: std::collections::BTreeMap<u16, Vec<u64>> = Default::default();
        for (_, b) in &got {
            for p in b.chunks(TS_PACKET) {
                let pid = ((p[1] as u16 & 0x1F) << 8) | p[2] as u16;
                if (pid == 0x101 || pid == 0x201)
                    && p[1] & 0x40 != 0
                    && let Some(pts) = extract_pes_pts(p)
                {
                    audio.entry(pid).or_default().push(pts);
                }
            }
        }
        for (pid, pts) in &audio {
            assert!(pts.len() >= 100, "0x{pid:x}: {} PES", pts.len());
            for w in pts.windows(2) {
                assert!(w[1] > w[0], "0x{pid:x} audio {} -> {} ms", w[0] / 90, w[1] / 90);
            }
        }
        // Program 1's next audio PES comes the 30 ms guard after its last.
        let p1 = &audio[&0x101];
        let gap = p1.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert_eq!(gap, 30 * 90, "the splice guard");
    }
}
