// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Thumbnail generation module.
//!
//! Subscribes to a flow's broadcast channel as an independent consumer,
//! buffers recent video access units, and periodically generates a small
//! JPEG thumbnail. Like the media analyzer, this module **cannot** block
//! the hot path — if it falls behind, it receives `Lagged(n)` and silently
//! skips packets.
//!
//! ## Backend selection
//!
//! When the `media-codecs` feature is enabled (default), thumbnails are
//! generated **in-process** via `video-engine` (FFmpeg libavcodec/libswscale).
//! A long-lived [`TsDemuxer`] owned by the loop turns the inbound
//! MPEG-TS stream into demuxed access units (one per PES), each tagged with
//! its presentation timestamp. On every cadence tick the loop walks the
//! retained AUs, prepends the demuxer's cached parameter sets (SPS/PPS for
//! H.264, VPS+SPS+PPS for HEVC), and feeds the decoder one packet per AU
//! via [`video_engine::decode_thumbnail_packets`]. This per-AU framing is
//! what the mpegts demuxer inside ffmpeg provides — without it, open-GOP
//! broadcast streams that signal random access through `recovery_point`
//! SEIs (rather than IDR NAL units) never decode a frame.
//!
//! When the feature is disabled, the module falls back to piping the
//! buffered TS data to an external **ffmpeg subprocess** (the legacy
//! path), which carries its own mpegts demuxer.
//!
//! ## Independence from content analysis
//!
//! Thumbnail generation is unconditionally on whenever `FlowConfig.thumbnail`
//! is true and the in-process backend (or external ffmpeg) is available.
//! Toggling any of the `content_analysis` tiers (lite / audio_full /
//! video_full) **never** affects thumbnail capture — they are separate
//! broadcast subscribers with independent lifecycles. The owning loop
//! holds its own `TsDemuxer`, so the analysers can be off entirely and
//! thumbnails still render.
//!
//! ## Freeze-frame and black-screen detection
//!
//! After each JPEG capture the module performs two lightweight checks:
//!
//! 1. **Freeze detection** — the JPEG bytes are hashed and compared with
//!    the previous capture. A run of identical hashes spanning ~30 s raises
//!    a `"frozen"` alarm; the exact count scales with the configured capture
//!    cadence (see `resolve_thumbnail_timing`), so it is 6 captures at the
//!    5 s default and 30 at a 1 s cadence. The alarm is reset when the input
//!    ring runs dry or a capture errors so it does not stick across quiet
//!    periods.
//!
//! 2. **Black-screen detection** — when in-process, the average luminance
//!    is computed from the decoded Y plane (no second subprocess). When
//!    using the ffmpeg subprocess fallback, a secondary ffmpeg invocation
//!    decodes the JPEG to a tiny 4×4 grayscale image.
//!
//! Alarm state is stored in the [`ThumbnailAccumulator`] and included in
//! the per-flow stats snapshot sent to the manager every second.

use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
#[cfg(not(feature = "media-codecs"))]
use bytes::BytesMut;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::stats::collector::ThumbnailAccumulator;

use super::packet::RtpPacket;
use super::ts_parse::strip_rtp_header;
#[cfg(feature = "media-codecs")]
use super::ts_demux::{DemuxedFrame, TsDemuxer};
#[cfg(feature = "media-codecs")]
use super::video_encode_util::SourceScaler;

/// Default thumbnail cadence (seconds) when a flow doesn't override it via
/// `FlowConfig.thumbnail_interval_secs`.
const DEFAULT_THUMBNAIL_INTERVAL_SECS: u64 = 5;

/// Wall-clock window of identical frames that defines "frozen".
const FREEZE_WINDOW_SECS: u64 = 30;

/// Freeze detection samples at least this far apart, **independent of the
/// preview capture cadence**. This is the load-bearing decoupling: a fast
/// preview (1 s) re-snapshots the buffered ring far more often than the
/// source produces a new random-access point, and the decoder legitimately
/// re-yields the *same* picture (the per-capture decode is anchored at the
/// most recent IDR and capped, so within one GOP successive fast captures
/// return an identical frame). Comparing those adjacent fast captures reads
/// a perfectly healthy feed as "frozen". Sampling freeze on a fixed floor
/// makes detection behave identically at every cadence — matching the
/// known-good 5 s default. The preview image still updates at the capture
/// cadence; only the *freeze comparison* is throttled to this floor.
const FREEZE_SAMPLE_FLOOR_SECS: u64 = 5;

/// How long the broadcast channel may stay silent before the input is
/// declared "gone" (`no_signal`). Flat — this is a data-arrival timeout, not
/// a frame-content one, so it is cadence-independent (it's evaluated on each
/// periodic tick; a slow cadence simply checks it less often). Picked so a
/// working stream's inter-packet jitter never trips it.
const NO_SIGNAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Minimum gap between out-of-cycle captures driven by the external refresh
/// trigger. Prevents a flood of switch events from stacking decode work.
const TRIGGER_MIN_GAP: Duration = Duration::from_millis(500);

/// Per-capture decode floor — always decode at least this many AUs from the
/// anchor so even the fastest cadence produces a usable picture.
const MIN_DECODE_FRAMES: usize = 8;

/// Decode budget in AUs **per second**. The per-capture decode cap is
/// `interval_secs × this`, clamped to `[MIN_DECODE_FRAMES, MAX_DECODE_FRAMES]`,
/// so the decode *rate* stays ≈ constant (the proven 5 s load of ~10 AU/s)
/// regardless of cadence. Without this, a 1 s cadence decoded the full 50-AU
/// window every second — 5× the CPU of the 5 s default, per generator, which
/// could starve the real-time media path on a loaded host.
const DECODE_FRAMES_PER_SEC: usize = 10;

/// Per-cadence timing derived from the configured thumbnail interval.
struct ThumbnailTiming {
    /// How often to capture (and publish) a fresh preview frame.
    interval: Duration,
    /// Fixed spacing at which freeze detection samples, decoupled from the
    /// capture cadence — see [`FREEZE_SAMPLE_FLOOR_SECS`].
    freeze_sample_interval: Duration,
    /// Consecutive identical freeze *samples* required to raise "frozen".
    /// Derived from the sample spacing so "frozen" fires at ~FREEZE_WINDOW_SECS
    /// at any cadence.
    freeze_threshold: u64,
    /// Per-capture decode AU cap (media-codecs path), scaled so the decode
    /// rate stays bounded across cadences.
    decode_frames_cap: usize,
}

/// Resolve the per-flow thumbnail cadence (clamped to the validated 1..=60 s
/// range) plus the cadence-independent freeze sampling and the cadence-scaled
/// decode cap.
fn resolve_thumbnail_timing(interval_secs: Option<u32>) -> ThumbnailTiming {
    let secs = interval_secs
        .map(|s| (s as u64).clamp(1, 60))
        .unwrap_or(DEFAULT_THUMBNAIL_INTERVAL_SECS);
    // Freeze samples no faster than the floor; at slow cadences it samples
    // once per capture (it can't sample more often than captures happen).
    let sample_secs = secs.max(FREEZE_SAMPLE_FLOOR_SECS);
    // Decode cap scales with cadence so frames/sec stays ≈ constant; at the
    // 5 s default this resolves to the full MAX_DECODE_FRAMES (50), unchanged.
    let decode_frames_cap =
        (secs as usize * DECODE_FRAMES_PER_SEC).clamp(MIN_DECODE_FRAMES, MAX_DECODE_FRAMES);
    ThumbnailTiming {
        interval: Duration::from_secs(secs),
        freeze_sample_interval: Duration::from_secs(sample_secs),
        // ceil(window / sample_spacing), min 2 so a single repeat at a slow
        // cadence can't false-positive. At the 5 s sample floor this is 6,
        // matching the legacy behaviour exactly.
        freeze_threshold: FREEZE_WINDOW_SECS.div_ceil(sample_secs).max(2),
        decode_frames_cap,
    }
}

/// Apply a successful capture. The preview JPEG is published every capture,
/// and the instantaneous black check runs every capture, but freeze detection
/// only samples on the fixed [`ThumbnailTiming::freeze_sample_interval`] —
/// the "frozen" verdict persists between samples so a fast preview cadence
/// neither flickers nor false-trips the alarm.
fn process_capture(
    stats: &ThumbnailAccumulator,
    timing: &ThumbnailTiming,
    result: &InternalThumbnailResult,
    now: std::time::Instant,
    last_freeze_sample_at: &mut Option<std::time::Instant>,
    last_frozen: &mut bool,
) {
    stats.store(result.jpeg.clone());

    let freeze_due = last_freeze_sample_at
        .map(|t| now.duration_since(t) >= timing.freeze_sample_interval)
        .unwrap_or(true);
    if freeze_due {
        *last_freeze_sample_at = Some(now);
        let jpeg_hash = hash_jpeg(&result.jpeg);
        *last_frozen = stats.check_freeze(jpeg_hash, timing.freeze_threshold);
    }

    // Black is instantaneous and takes priority; otherwise carry the last
    // freeze verdict forward between samples.
    if result.luminance < BLACK_LUMINANCE_THRESHOLD {
        stats.set_alarm(Some("black".to_string()));
    } else if *last_frozen {
        stats.set_alarm(Some("frozen".to_string()));
    } else {
        stats.set_alarm(None);
    }
}

/// Clear freeze state after a capture error or a no-signal gap so a stale
/// "frozen" flag never sticks and the next good capture re-baselines cleanly.
fn reset_thumbnail_state(
    stats: &ThumbnailAccumulator,
    last_freeze_sample_at: &mut Option<std::time::Instant>,
    last_frozen: &mut bool,
) {
    stats.reset_freeze();
    *last_freeze_sample_at = None;
    *last_frozen = false;
}

/// Maximum demuxed video bytes to retain in the in-process ring. Sized so
/// a typical-GOP keyframe is always in scope — broadcast GOPs run 1–2 s,
/// pre-encoded MP4 sources with 10 s GOPs are still covered: at 21 Mbps,
/// 8 MB is ~3 s; at 2 Mbps it's ~32 s. The byte budget is a *retention*
/// cap, not a per-tick decode budget — see [`MAX_DECODE_FRAMES`].
#[cfg(feature = "media-codecs")]
const MAX_AU_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// How long a wait for the new source's first random-access point after a
/// stream discontinuity — the ring's and the warm decoder's — runs before
/// any anchor ends it, an access unit carrying parameter sets included
/// ([`takes_after_discontinuity`]): the shortest wait the CMAF output
/// reports, and the re-encoder gives up on.
#[cfg(feature = "media-codecs")]
const SWITCH_ANCHOR_WAIT: Duration = Duration::from_secs(10);

/// Maximum number of access units to feed the decoder per tick. Bounds
/// per-tick CPU regardless of source pattern:
/// - Short-GOP broadcast streams: anchor lands at the latest keyframe a
///   few frames before the end of the ring, well under this cap.
/// - Open-GOP H.264 with `recovery_point` SEIs (DVB-T 1080i25, etc.):
///   the no-keyframe fallback feeds the most recent `MAX_DECODE_FRAMES`
///   AUs so libavcodec has a couple of GOP boundaries' worth of context.
/// - Long-GOP MP4 (10 s GOP at 25 fps = 250 frames between IDRs): the
///   anchor is clamped forward so we decode at most this many frames —
///   the resulting thumbnail trails by ~ MAX_DECODE_FRAMES / fps but
///   never burns multi-second decodes per tick.
///
/// 50 ≈ 2 s at 25 fps / 1 s at 50 fps / 0.83 s at 60 fps — enough for an
/// SBS-style open-GOP stream (SPS/I-slice every ~2.5 s) to lock on
/// reliably, and small enough that 6 concurrent thumbnail loops decoding
/// at ~15 ms / frame stay under ~25 % CPU steady-state.
///
/// This is the *upper bound*; the per-capture cap is scaled down at faster
/// cadences by [`resolve_thumbnail_timing`] (`decode_frames_cap`) so the
/// decode rate stays constant. Not feature-gated because the resolver
/// references it in every build.
const MAX_DECODE_FRAMES: usize = 50;

/// Subprocess-fallback raw TS budget. Larger than the AU budget because
/// the legacy ffmpeg-pipe path needs PAT/PMT + a keyframe in the same
/// chunk it streams to ffmpeg's mpegts demuxer.
#[cfg(not(feature = "media-codecs"))]
const MAX_BUFFER_BYTES: usize = 32 * 1024 * 1024;

/// Thumbnail output dimensions.
const THUMBNAIL_WIDTH: u32 = 320;
const THUMBNAIL_HEIGHT: u32 = 180;

/// MPEG-TS sync byte.
const TS_SYNC_BYTE: u8 = 0x47;

/// MPEG-TS packet size.
const TS_PACKET_SIZE: usize = 188;

/// Average luminance (0–255) below which a frame is considered black.
const BLACK_LUMINANCE_THRESHOLD: f64 = 16.0;

// ── Subprocess fallback constants (used when media-codecs is disabled) ──

/// ffmpeg subprocess timeout.
#[cfg(not(feature = "media-codecs"))]
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(5);

/// Timeout for the lightweight black-detection ffmpeg invocation.
#[cfg(not(feature = "media-codecs"))]
const BLACK_DETECT_TIMEOUT: Duration = Duration::from_secs(3);

// ── Public API ───────────────────────────────────────────────────────────

/// Spawn the thumbnail generator as an independent broadcast subscriber.
///
/// `program_number` selects which MPEG-TS program to render when the input
/// is an MPTS. `None` keeps the default (lowest program_number in the PAT);
/// `Some(N)` filters the buffered TS to only show program N. The selection
/// is delegated to the loop's owned [`TsDemuxer`] — there is no separate
/// program-filter pass.
/// `interval_secs` overrides the capture cadence (validated to 1..=60 s on
/// the config path); `None` keeps the [`DEFAULT_THUMBNAIL_INTERVAL_SECS`]
/// default. Freeze / no-signal detection windows scale with it.
pub fn spawn_thumbnail_generator(
    broadcast_tx: &broadcast::Sender<RtpPacket>,
    stats: Arc<ThumbnailAccumulator>,
    cancel: CancellationToken,
    program_number: Option<u16>,
    interval_secs: Option<u32>,
) -> JoinHandle<()> {
    let rx = broadcast_tx.subscribe();
    tokio::spawn(thumbnail_loop(
        rx,
        stats,
        cancel,
        program_number,
        interval_secs,
    ))
}

/// Check whether thumbnail generation is available on this system.
///
/// With `media-codecs` feature: always `true` (compiled in).
/// Without: checks for external ffmpeg binary.
pub fn check_thumbnail_available() -> bool {
    #[cfg(feature = "media-codecs")]
    {
        true
    }
    #[cfg(not(feature = "media-codecs"))]
    {
        check_ffmpeg_subprocess_available()
    }
}

/// Legacy name — kept for backward compatibility with external call sites.
#[allow(dead_code)]
pub fn check_ffmpeg_available() -> bool {
    check_thumbnail_available()
}

// ── Thumbnail Loop ──────────────────────────────────────────────────────

async fn thumbnail_loop(
    mut rx: broadcast::Receiver<RtpPacket>,
    stats: Arc<ThumbnailAccumulator>,
    cancel: CancellationToken,
    program_number: Option<u16>,
    interval_secs: Option<u32>,
) {
    #[cfg(feature = "media-codecs")]
    {
        video_engine::silence_ffmpeg_logs();
    }

    // The cadence is live-reconfigurable: an operator can change the flow's
    // thumbnail interval and `ThumbnailAccumulator::set_configured_interval`
    // updates a shared atomic + wakes us, so the new cadence applies without a
    // flow restart. `running_secs` tracks what `timing`/`interval` are built
    // for; the loop rebuilds them when the configured value diverges.
    stats.init_configured_interval(interval_secs);
    let mut running_secs = interval_secs;
    let mut timing = resolve_thumbnail_timing(running_secs);

    if let Some(n) = program_number {
        tracing::info!(
            "Thumbnail generator started (program filter target = {}, interval = {}s)",
            n,
            timing.interval.as_secs()
        );
    } else {
        tracing::info!(
            "Thumbnail generator started (interval = {}s)",
            timing.interval.as_secs()
        );
    }

    let mut interval = tokio::time::interval(timing.interval);
    // Skip-don't-burst: if the runtime stalls and several ticks accumulate,
    // we don't want to fire them back-to-back on the same buffered data —
    // that yields identical JPEG hashes and false-positive "frozen" alarms.
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval.tick().await; // consume first immediate tick

    // External refresh trigger — switch_active_input calls notify_one() on
    // the newly-active input's accumulator so its thumbnail refreshes within
    // `TRIGGER_MIN_GAP` instead of waiting up to the full 5s interval.
    let refresh_trigger = stats.refresh_trigger.clone();
    let mut last_capture: Option<std::time::Instant> = None;
    // Freeze detection state — sampled on `timing.freeze_sample_interval`,
    // decoupled from the capture cadence. `last_frozen` carries the verdict
    // between samples so the alarm stays stable.
    let mut last_freeze_sample_at: Option<std::time::Instant> = None;
    let mut last_frozen = false;

    // Buffer state. The in-process path keeps a ring of demuxed access
    // units; the subprocess fallback keeps a ring of raw TS chunks because
    // it pipes them straight into ffmpeg's mpegts demuxer.
    #[cfg(feature = "media-codecs")]
    let mut state = LiveState::new(program_number);
    #[cfg(not(feature = "media-codecs"))]
    let mut state = SubprocessState::new();

    // Wall-clock of the most recent *useful* broadcast packet — i.e. one
    // that contains at least one non-NULL TS payload. The post-fixer flow
    // channel emits NULL-PID (0x1FFF) keepalive padding every 250 ms while
    // the active input is silent (so downstream UDP sockets stay alive); a
    // naive "any packet recently?" timer would never trip `no_signal` in
    // that case and the freeze counter would latch FROZEN on stale buffer
    // data instead. Tracking only useful packets makes the broadcast look
    // genuinely silent from the thumbnail generator's point of view.
    let mut last_useful_packet_at: Option<std::time::Instant> = None;

    // Adaptive warm-decoder state (media-codecs only). A generator stays on the
    // cheap cold path until its output is observed stale on a live feed, then
    // escalates to a persistent decoder so long-GOP sources preview at cadence.
    #[cfg(feature = "media-codecs")]
    let mut warm: Option<WarmDecoder> = None;
    #[cfg(feature = "media-codecs")]
    let mut stale_count: u32 = 0;
    #[cfg(feature = "media-codecs")]
    let mut last_capture_hash: Option<u64> = None;
    // Whether this generator has ever published a thumbnail this session. Drives
    // cold-start warm escalation: a low-bitrate first source (a still-image
    // slate at a few fps) drains the AU ring between ticks, so ticks land on
    // `Skip` and the normal stale-based escalation never accumulates — a short
    // first slate right after a restart then ends before any preview exists.
    #[cfg(feature = "media-codecs")]
    let mut has_captured_any = false;
    // The capture whose picture a stream discontinuity's wait has left up
    // and that has been reported as such (`flag_stale_after_discontinuity`).
    #[cfg(feature = "media-codecs")]
    let mut stale_flagged: Option<std::time::Instant> = None;

    loop {
        // Hot-apply a live cadence change. Checked every iteration — the loop
        // wakes frequently on `rx.recv()` while data flows, and
        // `set_configured_interval` also fires `refresh_trigger` so a change
        // applies promptly even on a silent flow. Rebuilds the timer + timing
        // (which re-derives the cadence-independent freeze sampling + decode
        // cap) and resets freeze state — a cadence change is a legitimate
        // point to re-baseline freeze detection.
        let configured_secs = stats.configured_interval();
        if configured_secs != running_secs {
            running_secs = configured_secs;
            timing = resolve_thumbnail_timing(running_secs);
            interval = tokio::time::interval(timing.interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await; // consume the immediate first tick
            last_freeze_sample_at = None;
            last_frozen = false;
            tracing::info!(
                "Thumbnail cadence changed live to {}s",
                timing.interval.as_secs()
            );
        }

        tokio::select! {
            _ = cancel.cancelled() => {
                tracing::info!("Thumbnail generator stopping (cancelled)");
                break;
            }

            _ = refresh_trigger.notified() => {
                // External trigger — capture now if we've got buffered data
                // and the cooldown has elapsed. Skip silently otherwise; the
                // next 5s interval tick will still fire.
                let cooldown_ok = last_capture
                    .map(|t| t.elapsed() >= TRIGGER_MIN_GAP)
                    .unwrap_or(true);
                if !cooldown_ok {
                    continue;
                }
                // Prefer a warm frame if the warm decoder has locked; else cold.
                #[cfg(feature = "media-codecs")]
                let warm_frame = warm.as_ref().and_then(|w| w.latest());
                #[cfg(not(feature = "media-codecs"))]
                let warm_frame: Option<InternalThumbnailResult> = None;
                // Gate on the same rule as the periodic tick rather than raw
                // `has_data()`. The invariant the tick declares — a warm frame
                // publishes even with an empty ring, because it was decoded
                // from the live edge and not from the ring — was not honoured
                // here, so an external refresh on a source whose ring happens
                // to be empty silently did nothing while a perfectly good warm
                // frame sat available. `stream_silent = false`: a trigger only
                // arrives on activity.
                if capture_gate(false, state.has_data(), warm_frame.is_some())
                    != CaptureGate::Capture
                {
                    continue;
                }
                let result = match warm_frame {
                    Some(r) => Ok(r),
                    None => state.capture(timing.decode_frames_cap).await,
                };
                match result {
                    Ok(result) => {
                        let now = std::time::Instant::now();
                        #[cfg(feature = "media-codecs")]
                        note_capture_success(
                            &result,
                            &mut warm,
                            &mut stale_count,
                            &mut last_capture_hash,
                            state.codec(),
                            program_number,
                        );
                        process_capture(
                            &stats,
                            &timing,
                            &result,
                            now,
                            &mut last_freeze_sample_at,
                            &mut last_frozen,
                        );
                        last_capture = Some(now);
                        #[cfg(feature = "media-codecs")]
                        {
                            has_captured_any = true;
                        }
                        // Re-align the periodic interval so the next scheduled
                        // tick is one interval from now, not from whenever it
                        // last fired.
                        interval.reset();
                    }
                    Err(e) => {
                        #[cfg(feature = "media-codecs")]
                        note_capture_error(
                            &mut warm,
                            &mut stale_count,
                            state.codec(),
                            program_number,
                        );
                        tracing::debug!("Thumbnail trigger capture failed: {e}");
                        stats.record_error(e);
                        reset_thumbnail_state(
                            &stats,
                            &mut last_freeze_sample_at,
                            &mut last_frozen,
                        );
                    }
                }
            }

            _ = interval.tick() => {
                // Detect "gone" before "frozen": if the broadcast channel
                // has been silent for `NO_SIGNAL_TIMEOUT`, the input has
                // stopped — re-decoding the stale buffer would produce
                // identical JPEGs and trip the freeze alarm with the
                // wrong cause. Resetting freeze state here also gives a
                // clean slate for when the stream resumes.
                let stream_silent = last_useful_packet_at
                    .map(|t| t.elapsed() >= NO_SIGNAL_TIMEOUT)
                    .unwrap_or(true);
                #[cfg(feature = "media-codecs")]
                let warm_frame = warm.as_ref().and_then(|w| w.latest());
                #[cfg(not(feature = "media-codecs"))]
                let warm_frame: Option<InternalThumbnailResult> = None;

                let gate = capture_gate(stream_silent, state.has_data(), warm_frame.is_some());
                if gate != CaptureGate::Capture {
                    tracing::debug!(
                        "Thumbnail gate={:?}: stream_silent={} has_data={} warm={} since_useful_ms={}",
                        gate,
                        stream_silent,
                        state.has_data(),
                        warm_frame.is_some(),
                        last_useful_packet_at
                            .map(|t| t.elapsed().as_millis() as i64)
                            .unwrap_or(-1),
                    );
                }
                if gate == CaptureGate::NoSignal {
                    reset_thumbnail_state(&stats, &mut last_freeze_sample_at, &mut last_frozen);
                    stats.set_alarm(Some("no_signal".to_string()));
                    // Source gone — tear down any warm decoder so a dead feed
                    // never holds a decode thread; it re-escalates if it returns.
                    #[cfg(feature = "media-codecs")]
                    {
                        if let Some(w) = warm.take() {
                            w.shutdown();
                        }
                        stale_count = 0;
                        last_capture_hash = None;
                    }
                    continue;
                }
                // `Skip`: packets are still arriving but there is neither a warm
                // frame nor a buffered AU this tick. Deliberately NOT an alarm
                // and NOT a warm-decoder teardown — see `capture_gate` — save a
                // thumbnail a stream discontinuity's wait has left up for the
                // freeze window, which is flagged as the frozen picture it is.
                if gate == CaptureGate::Skip {
                    #[cfg(feature = "media-codecs")]
                    flag_stale_after_discontinuity(
                        &stats,
                        state.awaits_anchor(),
                        last_capture,
                        std::time::Instant::now(),
                        &mut stale_flagged,
                    );
                    // Cold-start warm escalation: we have never published a
                    // thumbnail this session and the ring is empty while packets
                    // ARE flowing (Skip implies not silent) — so no decodable AU
                    // has reached the ring yet, or one oversized AU evicted the
                    // rest. The stale-based escalation cannot accumulate here
                    // (Skip advances no counter), so a short first item would
                    // end before any preview. Bring the warm decoder up now: it
                    // tracks the live edge off the incoming packets and
                    // publishes even with an empty ring. Steady state (already
                    // captured once) keeps the cheap cold path as the default.
                    #[cfg(feature = "media-codecs")]
                    if !has_captured_any && warm.is_none() {
                        // `escalate_warm` no-ops until the codec is classified,
                        // so this retries harmlessly across ticks until it takes.
                        escalate_warm(
                            &mut warm,
                            state.codec(),
                            program_number,
                            "cold-start low-rate source (empty AU ring, no preview yet)",
                        );
                    }
                    continue;
                }

                let result = match warm_frame {
                    Some(r) => Ok(r),
                    None => state.capture(timing.decode_frames_cap).await,
                };
                match result {
                    Ok(result) => {
                        tracing::debug!("Thumbnail captured: {} bytes JPEG", result.jpeg.len());
                        let now = std::time::Instant::now();
                        #[cfg(feature = "media-codecs")]
                        note_capture_success(
                            &result,
                            &mut warm,
                            &mut stale_count,
                            &mut last_capture_hash,
                            state.codec(),
                            program_number,
                        );
                        process_capture(
                            &stats,
                            &timing,
                            &result,
                            now,
                            &mut last_freeze_sample_at,
                            &mut last_frozen,
                        );
                        last_capture = Some(now);
                        #[cfg(feature = "media-codecs")]
                        {
                            has_captured_any = true;
                        }
                    }
                    Err(e) => {
                        #[cfg(feature = "media-codecs")]
                        note_capture_error(
                            &mut warm,
                            &mut stale_count,
                            state.codec(),
                            program_number,
                        );
                        tracing::debug!("Thumbnail capture failed: {e}");
                        stats.record_error(e);
                        // Capture failed — we have no ground truth this tick,
                        // so clear freeze state rather than leaving a stale flag.
                        reset_thumbnail_state(
                            &stats,
                            &mut last_freeze_sample_at,
                            &mut last_frozen,
                        );
                    }
                }
            }

            result = rx.recv() => {
                match result {
                    Ok(packet) => {
                        let ts_payload = strip_rtp_header(&packet);
                        if ts_payload.is_empty() {
                            continue;
                        }

                        // Only consume data that looks like valid MPEG-TS.
                        if ts_payload.len() >= TS_PACKET_SIZE && ts_payload[0] == TS_SYNC_BYTE {
                            // Walk the 188-byte packets in this chunk and
                            // count any that carry a non-NULL PID. A chunk
                            // that contains nothing but 0x1FFF padding is
                            // the input forwarder's keepalive — it keeps
                            // downstream sockets warm but contributes no
                            // decodable video, so it must not reset the
                            // no-signal timer.
                            if has_useful_pid(ts_payload) {
                                last_useful_packet_at = Some(std::time::Instant::now());
                            }

                            state.ingest(ts_payload);
                            // Feed the warm decoder too (when escalated). Cheap
                            // copy, drop-on-full — never blocks the subscriber.
                            #[cfg(feature = "media-codecs")]
                            if let Some(w) = warm.as_ref() {
                                w.feed(Bytes::copy_from_slice(ts_payload));
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::debug!("Thumbnail generator lagged, skipped {n} packets");
                        // The demuxer's PES assemblers self-resync on the
                        // next PUSI, so no explicit reset is required.
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        tracing::info!("Thumbnail generator: broadcast channel closed");
                        break;
                    }
                }
            }
        }
    }

    // Loop exited (cancelled / channel closed) — stop any warm decoder thread.
    #[cfg(feature = "media-codecs")]
    if let Some(w) = warm.take() {
        w.shutdown();
    }
}

/// What the periodic tick should do, given the feed + buffer state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureGate {
    /// The feed itself has stopped: raise `no_signal`, drop the warm decoder.
    NoSignal,
    /// Data is still arriving but there is nothing to publish this tick.
    /// Not an alarm, and the warm decoder must survive — save the last
    /// thumbnail left up by a stream discontinuity's wait for the freeze
    /// window ([`flag_stale_after_discontinuity`]).
    Skip,
    /// Publish (warm frame if present, else a cold snapshot).
    Capture,
}

/// Decide a tick's action.
///
/// The distinction that matters: a genuinely silent feed (`stream_silent`, a
/// flat data-arrival timeout) is NOT the same as an empty demuxed-AU ring.
/// Conflating them meant every empty-ring tick raised `no_signal`, tore down
/// the warm decoder and reset the escalation counter, so a short item had no
/// way to complete the 3-failure escalation inside its airtime and produced no
/// preview at all.
///
/// **The ring does not drain.** `LiveState::frames` is append-only —
/// `capture()` takes `&self` and clones, and the only eviction is the
/// byte-budget `pop_front` in `push_frame`. Earlier comments here (and the
/// `CLAUDE.md` row copied from them) blamed a low-frame-rate source whose AUs
/// "drain between ticks"; that cannot happen. An empty ring means exactly one
/// of four things:
///
///  * no AU has arrived yet (cold start, or a source that has not begun);
///  * a single AU exceeded `MAX_AU_BUFFER_BYTES` (8 MB) and evicted every
///    predecessor on push — which is precisely what the 1.84 Gbps still-image
///    encoder bug produced, and what declaring 90 kHz PTS on that encoder
///    fixed;
///  * the flow carries no decodable video PID at all;
///  * a stream discontinuity cleared it, and the new source's first anchor
///    has not come ([`takes_after_discontinuity`]).
///
/// None of those is a lost signal, and none of them should cost the warm
/// decoder — which is why `Skip` exists and why it is neither an alarm nor a
/// teardown. The last thumbnail a discontinuity's wait leaves up for the
/// freeze window is flagged, as an unchanging picture is
/// ([`flag_stale_after_discontinuity`]).
///
/// A warm frame is publishable even with an empty ring: it was decoded from the
/// live edge, not from the ring.
fn capture_gate(stream_silent: bool, has_data: bool, has_warm_frame: bool) -> CaptureGate {
    if stream_silent {
        return CaptureGate::NoSignal;
    }
    if has_warm_frame || has_data {
        return CaptureGate::Capture;
    }
    CaptureGate::Skip
}

/// What a tick with nothing to publish ([`CaptureGate::Skip`]) does while a
/// stream discontinuity's wait runs ([`takes_after_discontinuity`]): the
/// last thumbnail stays up, a picture from before the discontinuity. Once it
/// has stayed up [`FREEZE_WINDOW_SECS`], the alarm an unchanging picture
/// raises is raised — `frozen`, or `black` kept, as a black picture's
/// captures keep it — and `last_error` says why, once a picture left up.
///
/// Without it a switch to an input whose video the demuxer yields nothing
/// of (audio only, JPEG 2000 or JPEG XS video, a PMT with no video), or to
/// a source sending no point to start on, left the previous input's
/// picture up as the flow's live thumbnail with no alarm and no error for
/// as long as that input stayed on air: the ring, cleared at the
/// discontinuity, and the warm decoder, dropped there, had nothing to
/// publish, and such a tick skips. Before the wait the ring kept the old
/// source's pictures, their captures came out identical and `frozen` was
/// raised after the freeze window (edge#212).
///
/// `flagged`: the capture already reported, so `capture_errors` counts one
/// a picture left up, not one a tick.
#[cfg(feature = "media-codecs")]
fn flag_stale_after_discontinuity(
    stats: &ThumbnailAccumulator,
    awaits_anchor: bool,
    last_capture: Option<std::time::Instant>,
    now: std::time::Instant,
    flagged: &mut Option<std::time::Instant>,
) {
    let Some(at) = last_capture else {
        return;
    };
    let up_for = now.saturating_duration_since(at);
    if !awaits_anchor || up_for < Duration::from_secs(FREEZE_WINDOW_SECS) {
        return;
    }
    if stats.current_alarm().as_deref() != Some("black") {
        stats.set_alarm(Some("frozen".to_string()));
    }
    if *flagged != Some(at) {
        *flagged = Some(at);
        tracing::info!(
            "Thumbnail: {STALE_AFTER_DISCONTINUITY}; flagged frozen, {} s up",
            up_for.as_secs()
        );
        stats.record_error(STALE_AFTER_DISCONTINUITY);
    }
}

/// The `last_error` of a thumbnail left up by a stream discontinuity's wait
/// ([`flag_stale_after_discontinuity`]).
#[cfg(feature = "media-codecs")]
const STALE_AFTER_DISCONTINUITY: &str = "no picture since a stream discontinuity (an input switch or a PMT \
     change): the thumbnail is the last one from before it";

/// Whether a media-player source boundary just occurred in the warm decoder's
/// input, meaning its persistent decoder must be re-opened.
///
/// A playlist switches sources underneath a decoder that lives for the whole
/// flow. It can neither switch codec (H.264 ↔ MPEG-2) nor re-anchor its
/// reference frames across the cut, so without this it wedges on the previous
/// source's last frame — which the main loop then serves indefinitely.
///
/// `PTS_BOUNDARY_TICKS` is 1 s in 90 kHz. Adjacent AUs within one source sit
/// tens of ms apart, so only a real cut trips it; B-frame reorder (well under
/// a second) does not.
#[cfg(feature = "media-codecs")]
fn is_source_boundary(
    frame_codec: video_codec::VideoCodec,
    current_codec: video_codec::VideoCodec,
    pts: u64,
    last_pts: Option<u64>,
) -> bool {
    const PTS_BOUNDARY_TICKS: i64 = 90_000;
    if frame_codec != current_codec {
        return true;
    }
    last_pts
        .map(|lp| (pts as i64 - lp as i64).abs() > PTS_BOUNDARY_TICKS)
        .unwrap_or(false)
}

/// Return true if any 188-byte TS packet in this chunk carries a non-NULL
/// PID. Used to distinguish keepalive padding (all 0x1FFF) from real data.
fn has_useful_pid(ts_payload: &[u8]) -> bool {
    let mut off = 0;
    while off + TS_PACKET_SIZE <= ts_payload.len() {
        if ts_payload[off] != TS_SYNC_BYTE {
            break;
        }
        let pid = (((ts_payload[off + 1] & 0x1F) as u16) << 8) | ts_payload[off + 2] as u16;
        if pid != 0x1FFF {
            return true;
        }
        off += TS_PACKET_SIZE;
    }
    false
}

// ── Unified thumbnail result ────────────────────────────────────────────

/// Result from either the in-process or subprocess thumbnail path.
#[derive(Clone)]
struct InternalThumbnailResult {
    jpeg: Bytes,
    /// Average luminance (0.0-255.0). For black-screen detection.
    luminance: f64,
}

// ── Adaptive warm decoder (long-GOP responsiveness) ──────────────────────
//
// The cold path re-decodes from the most-recent keyframe each tick, so for a
// source with a long keyframe (IDR) interval — which an external feed can set
// arbitrarily and the operator can't control — the preview only advances when
// a fresh IDR is buffered (once per GOP, e.g. 22 s), no matter the configured
// cadence. To stay responsive for ANY source, a generator escalates to this
// warm decoder once its cold output is observed stale while packets are still
// arriving. The warm decoder keeps one libavcodec decoder alive on a dedicated
// thread, decoding every frame as it arrives (tracking the live edge
// regardless of GOP) and exposing the latest scaled+encoded JPEG in a shared
// slot the async loop samples at the cadence. Short-GOP sources never
// escalate, so the cheap cold path stays the default.

/// Warm-thread AU queue depth. Generous so transient broadcast bursts don't
/// drop AUs (a dropped AU corrupts the warm decoder until the next keyframe);
/// the thread decodes faster than real-time so it normally stays near-empty.
#[cfg(feature = "media-codecs")]
const WARM_AU_QUEUE: usize = 64;

/// Consecutive stale captures (identical output, or repeated decode failure)
/// on a feed that is still delivering packets before a generator escalates to
/// a warm decoder. At a 1 s cadence that's ~3 s of confirmed staleness.
#[cfg(feature = "media-codecs")]
const WARM_ESCALATE_STALE: u32 = 3;

/// Don't re-scale+encode faster than this on the warm thread — the async loop
/// only samples at the cadence (≥1 s), so encoding every decoded frame would
/// be wasted scale+JPEG work. Bounds the warm encode rate (~4/s) independent
/// of source fps, while staying fresher than the fastest 1 s cadence.
#[cfg(feature = "media-codecs")]
const WARM_ENCODE_MIN_GAP: Duration = Duration::from_millis(250);

#[cfg(feature = "media-codecs")]
enum WarmMsg {
    /// One stripped MPEG-TS payload to demux + decode.
    Ts(Bytes),
    Shutdown,
}

/// Handle to a warm decoder running on a dedicated `std::thread`.
#[cfg(feature = "media-codecs")]
struct WarmDecoder {
    tx: std::sync::mpsc::SyncSender<WarmMsg>,
    latest: Arc<std::sync::Mutex<Option<InternalThumbnailResult>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(feature = "media-codecs")]
impl WarmDecoder {
    fn spawn(
        codec: video_codec::VideoCodec,
        program_number: Option<u16>,
        cfg: video_codec::ThumbnailConfig,
    ) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<WarmMsg>(WARM_AU_QUEUE);
        let latest = Arc::new(std::sync::Mutex::new(None));
        let latest_thread = latest.clone();
        let handle = std::thread::Builder::new()
            .name("thumb-warm".to_string())
            .spawn(move || warm_decode_loop(codec, program_number, cfg, rx, latest_thread))
            .ok();
        Self {
            tx,
            latest,
            handle,
        }
    }

    /// Forward a stripped TS payload to the warm thread. Drop-on-full — never
    /// blocks the broadcast subscriber / data path.
    fn feed(&self, ts: Bytes) {
        let _ = self.tx.try_send(WarmMsg::Ts(ts));
    }

    /// The latest warm JPEG, or `None` until the decoder has locked (e.g. right
    /// after escalation, before the next IDR lets it start producing frames).
    fn latest(&self) -> Option<InternalThumbnailResult> {
        self.latest.lock().unwrap().clone()
    }

    fn shutdown(mut self) {
        let _ = self.tx.send(WarmMsg::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Dedicated-thread loop: one [`WarmTrack`] decoding every arriving frame to
/// track the live edge, a scaler and an encoder, republishing the latest
/// scaled JPEG into the shared slot at most every `WARM_ENCODE_MIN_GAP`.
#[cfg(feature = "media-codecs")]
fn warm_decode_loop(
    codec: video_codec::VideoCodec,
    program_number: Option<u16>,
    cfg: video_codec::ThumbnailConfig,
    rx: std::sync::mpsc::Receiver<WarmMsg>,
    latest: Arc<std::sync::Mutex<Option<InternalThumbnailResult>>>,
) {
    video_engine::silence_ffmpeg_logs();
    let mut track = WarmTrack::new(codec, program_number);
    // Scaler kept for the source it was built for; rebuilt on a change of
    // size or pixel format.
    let mut scaler = SourceScaler::default();
    let encoder = video_engine::JpegEncoder::new(cfg.quality);
    let mut last_encode: Option<std::time::Instant> = None;

    while let Ok(msg) = rx.recv() {
        let ts = match msg {
            WarmMsg::Ts(b) => b,
            WarmMsg::Shutdown => break,
        };
        let fed = track.feed(&ts, |event| match event {
            // Drop the cached frame the moment its source is left, not once
            // a decoder for the next one has opened: until then — and for
            // good, should the open fail — it would serve the previous
            // source's last picture, the frozen thumbnail the re-open exists
            // to prevent.
            WarmEvent::Left => *latest.lock().unwrap() = None,
            WarmEvent::Opened => {
                scaler.clear();
                last_encode = None;
            }
            // A `DecodedFrame` is only valid until the next `receive_frame`,
            // so republish it (rate-limited) the moment it's decoded — never
            // hold it across another decode.
            WarmEvent::Picture(f) => {
                let due = last_encode
                    .map(|t| t.elapsed() >= WARM_ENCODE_MIN_GAP)
                    .unwrap_or(true);
                if due
                    && let Some(result) = warm_scale_encode(f, &mut scaler, &encoder, &cfg) {
                        *latest.lock().unwrap() = Some(result);
                        last_encode = Some(std::time::Instant::now());
                    }
            }
        });
        if let Err(e) = fed {
            tracing::warn!("Warm thumbnail decoder: open failed: {e}");
            return;
        }
    }
}

/// What [`WarmTrack::feed`] tells the thread that publishes its pictures.
#[cfg(feature = "media-codecs")]
enum WarmEvent<'a> {
    /// The track has left the source the published picture is of: withdraw
    /// it.
    Left,
    /// A fresh decoder has opened: its first picture is due at once, on a
    /// scaler built for it.
    Opened,
    /// A decoded picture, valid only for the call.
    Picture(&'a video_engine::DecodedFrame),
}

/// The warm decoder's video: a demuxer of its own and one persistent
/// decoder, fed every access unit to track the live edge.
///
/// The decoder is persistent for the whole flow, but a media-player playlist
/// switches sources underneath it — a new codec (H.264 ↔ MPEG-2), or the
/// same codec on a fresh PTS timeline. A single long-lived decoder fed
/// across that boundary can neither switch codecs nor re-anchor its
/// reference frames: it wedges on the last frame of the *previous* source
/// and the published frame then stays that stale JPEG forever (the freeze an
/// operator sees once the loop passes the first clip — the thumbnail sticks
/// on the last frame of whichever source last decoded cleanly). A fresh
/// decoder is opened on any such boundary ([`is_source_boundary`]) and the
/// published frame dropped, so the warm path re-locks on the new source
/// instead of staying frozen.
///
/// A stream discontinuity (an input switch, or a PMT version change the
/// source makes) is such a boundary too, and the PTS need not show it: the
/// inputs whose timestamps a flow regenerates on its master clock (a TS
/// input's default) keep close to one timeline across a switch. The decoder
/// is dropped there and the next one opened on the new source's first
/// anchor, which the ring waits for alike ([`takes_after_discontinuity`],
/// its 10 s give-up included). Decoded on across it, the new source's
/// pictures before that anchor referenced the old source's, and the
/// published frame, which the main loop prefers to the ring, was garbled
/// until the anchor, while the ring, cleared at the discontinuity, rightly
/// had nothing (edge#212).
#[cfg(feature = "media-codecs")]
struct WarmTrack {
    demuxer: TsDemuxer,
    /// Opened on the first access unit, so an H.264 decoder's reorder depth
    /// is seeded from it (`video_engine::ReorderSeed`), as is every
    /// re-open. `None` while a stream discontinuity's wait runs.
    decoder: Option<video_engine::VideoDecoder>,
    current_codec: video_codec::VideoCodec,
    last_pts: Option<u64>,
    /// Set at a stream discontinuity, to when it came: the decoder was
    /// dropped, and access units are dropped until the new source's first
    /// anchor, where the next one opens.
    awaiting_anchor: Option<std::time::Instant>,
}

#[cfg(feature = "media-codecs")]
impl WarmTrack {
    fn new(codec: video_codec::VideoCodec, program_number: Option<u16>) -> Self {
        Self {
            demuxer: TsDemuxer::new(program_number),
            decoder: None,
            current_codec: codec,
            last_pts: None,
            awaiting_anchor: None,
        }
    }

    /// Demux `ts` and decode its video, telling `on` what happened. `Err`:
    /// no decoder could be opened on the stream's first access unit, and the
    /// warm path ends.
    fn feed(&mut self, ts: &[u8], mut on: impl FnMut(WarmEvent<'_>)) -> Result<(), String> {
        for frame in self.demuxer.demux(ts) {
            if matches!(frame, DemuxedFrame::Discontinuity) {
                self.decoder = None;
                self.last_pts = None;
                self.awaiting_anchor = Some(std::time::Instant::now());
                on(WarmEvent::Left);
                continue;
            }
            let Some(au) = VideoAccessUnit::from_frame(frame, self.awaiting_anchor.is_some()) else {
                continue;
            };
            if au.data.is_empty() {
                continue;
            }
            if let Some(since) = self.awaiting_anchor {
                if !takes_after_discontinuity(&mut self.awaiting_anchor, au.starts, au.anchor) {
                    continue;
                }
                match open_warm_decoder(au.codec, &au.data) {
                    Ok(d) => {
                        self.decoder = Some(d);
                        self.current_codec = au.codec;
                        on(WarmEvent::Opened);
                    }
                    Err(e) => {
                        // The next anchor tries again.
                        tracing::debug!(
                            "Warm thumbnail decoder: reopen after a discontinuity failed: {e}"
                        );
                        self.awaiting_anchor = Some(since);
                        continue;
                    }
                }
                self.last_pts = Some(au.pts);
            } else {
                // Re-open a fresh decoder at a source boundary so the
                // persistent one can't wedge on the previous source, and
                // withdraw the published frame so the main loop stops
                // serving the stale one until the new one decodes.
                let boundary = is_source_boundary(au.codec, self.current_codec, au.pts, self.last_pts);
                self.last_pts = Some(au.pts);
                if self.decoder.is_none() && !boundary {
                    let d = open_warm_decoder(au.codec, &au.data).map_err(|e| e.to_string())?;
                    self.decoder = Some(d);
                    self.current_codec = au.codec;
                    on(WarmEvent::Opened);
                } else if boundary {
                    on(WarmEvent::Left);
                    match open_warm_decoder(au.codec, &au.data) {
                        Ok(d) => {
                            self.decoder = Some(d);
                            self.current_codec = au.codec;
                            on(WarmEvent::Opened);
                        }
                        Err(e) => {
                            tracing::debug!("Warm thumbnail decoder: reopen failed: {e}");
                        }
                    }
                }
            }
            let Some(decoder) = self.decoder.as_mut() else {
                continue;
            };
            if decoder.send_packet_with_pts(&au.data, au.pts as i64).is_err() {
                continue;
            }
            while let Ok(f) = decoder.receive_frame() {
                on(WarmEvent::Picture(&f));
            }
        }
        Ok(())
    }
}

/// A decoder for the warm path opened on `au`, so an H.264 decoder's
/// reorder depth is seeded from it (`video_engine::ReorderSeed`).
#[cfg(feature = "media-codecs")]
fn open_warm_decoder(
    codec: video_codec::VideoCodec,
    au: &[u8],
) -> Result<video_engine::VideoDecoder, video_codec::VideoError> {
    video_engine::VideoDecoder::open_opts(
        codec,
        video_engine::DecoderOptions {
            reorder_seed: video_engine::ReorderSeed::FromAccessUnit(au),
            ..Default::default()
        },
    )
}

#[cfg(feature = "media-codecs")]
fn warm_scale_encode(
    frame: &video_engine::DecodedFrame,
    scaler: &mut SourceScaler<video_engine::VideoScaler>,
    encoder: &video_engine::JpegEncoder,
    cfg: &video_codec::ThumbnailConfig,
) -> Option<InternalThumbnailResult> {
    let (sw, sh, fmt) = (frame.width(), frame.height(), frame.pixel_format());
    if sw == 0 || sh == 0 {
        return None;
    }
    let s = scaler
        .for_source(sw, sh, fmt, || {
            video_engine::VideoScaler::new(sw, sh, fmt, cfg.width, cfg.height)
        })
        .inspect_err(|e| tracing::debug!("Warm thumbnail scaler init failed: {e}"))
        .ok()?;
    let scaled = s.scale(frame).ok()?;
    let jpeg = encoder.encode(&scaled).ok()?;
    Some(InternalThumbnailResult {
        jpeg,
        luminance: frame.average_luminance(),
    })
}

/// Spawn a warm decoder for this generator if not already running.
#[cfg(feature = "media-codecs")]
fn escalate_warm(
    warm: &mut Option<WarmDecoder>,
    codec: Option<video_codec::VideoCodec>,
    program_number: Option<u16>,
    reason: &str,
) {
    if warm.is_some() {
        return;
    }
    let Some(codec) = codec else {
        return; // codec not classified yet — try again next capture
    };
    tracing::info!(
        "Thumbnail: {reason} while packets arriving (likely long-GOP source) — \
         escalating to warm decoder for a responsive preview"
    );
    let cfg = video_codec::ThumbnailConfig {
        width: THUMBNAIL_WIDTH,
        height: THUMBNAIL_HEIGHT,
        quality: 5,
    };
    *warm = Some(WarmDecoder::spawn(codec, program_number, cfg));
}

/// Post-capture escalation bookkeeping on a SUCCESSFUL cold capture. Tracks
/// consecutive identical output and escalates to warm when the preview is
/// confirmed stale on a still-live feed. No-op once warm (warm frames are
/// fresh by construction).
#[cfg(feature = "media-codecs")]
fn note_capture_success(
    result: &InternalThumbnailResult,
    warm: &mut Option<WarmDecoder>,
    stale_count: &mut u32,
    last_capture_hash: &mut Option<u64>,
    codec: Option<video_codec::VideoCodec>,
    program_number: Option<u16>,
) {
    let h = hash_jpeg(&result.jpeg);
    if warm.is_some() {
        *stale_count = 0;
        *last_capture_hash = Some(h);
        return;
    }
    if *last_capture_hash == Some(h) {
        *stale_count += 1;
    } else {
        *stale_count = 0;
    }
    *last_capture_hash = Some(h);
    if *stale_count >= WARM_ESCALATE_STALE {
        escalate_warm(warm, codec, program_number, "preview output not advancing");
        *stale_count = 0;
    }
}

/// Post-capture escalation bookkeeping on a FAILED cold capture. A repeated
/// failure on a live feed means the decoder cannot re-anchor mid-GOP (the IDR
/// has scrolled out of the buffer) — also a long-GOP signature.
#[cfg(feature = "media-codecs")]
fn note_capture_error(
    warm: &mut Option<WarmDecoder>,
    stale_count: &mut u32,
    codec: Option<video_codec::VideoCodec>,
    program_number: Option<u16>,
) {
    if warm.is_some() {
        return; // warm decoder is warming up; a cold failure here is expected
    }
    *stale_count += 1;
    if *stale_count >= WARM_ESCALATE_STALE {
        escalate_warm(warm, codec, program_number, "preview decode failing");
        *stale_count = 0;
    }
}

// ════════════════════════════════════════════════════════════════════════
// In-process thumbnail backend (media-codecs feature)
// ════════════════════════════════════════════════════════════════════════

/// Anchor classification for a buffered access unit.
///
/// Streams that re-emit SPS/PPS mid-GOP (some broadcast contribution
/// encoders do this every few seconds for resync robustness) make a
/// pure `has_sps` heuristic mis-fire — picking a non-IDR SPS-bearing
/// AU as anchor means the decoder is fed a non-RAP starting point and
/// produces green / pixelated output until enough P-frames have flowed.
/// `snapshot_for_decode` therefore prefers `Idr` over `ParamSet` over
/// `None`, falling through only when the stronger marker is absent.
#[cfg(feature = "media-codecs")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnchorKind {
    /// Codec-defined random-access point — H.264 IDR (NAL 5), HEVC
    /// NAL 19/20/21 (IDR_W_RADL / IDR_N_LP / CRA_NUT), MPEG-2
    /// I-picture whose AU opens with a sequence_header
    /// ([`mpeg2_anchor`]). The decoder can start cold from this AU.
    Idr,
    /// Parameter-set-only marker — H.264 SPS (NAL 7), HEVC
    /// VPS/SPS/PPS (NAL 32/33/34), MPEG-2 sequence_header. Open-GOP
    /// broadcast streams that never emit IDR rely on these to mark
    /// recovery points; preferred only when no `Idr` exists in the
    /// buffer.
    ParamSet,
    /// Not an anchor — VCL only, references prior frames.
    None,
}

#[cfg(feature = "media-codecs")]
struct ThumbnailFrame {
    /// Concatenated Annex B NALs (one access unit) ready to feed the decoder.
    annex_b: Vec<u8>,
    /// Presentation timestamp from the source PES (90 kHz ticks).
    pts: i64,
    /// Random-access classification — see [`AnchorKind`].
    anchor: AnchorKind,
}

/// Live-thumbnail loop state for the in-process backend.
///
/// Owns its own `TsDemuxer` so thumbnail generation stays independent of
/// any other subscriber on the broadcast channel — toggling `content_analysis`
/// (or any future broadcast-tap feature) cannot affect this path.
#[cfg(feature = "media-codecs")]
struct LiveState {
    demuxer: TsDemuxer,
    /// Demuxed access units in arrival order (oldest at front).
    frames: VecDeque<ThumbnailFrame>,
    /// Sum of `annex_b.len()` across `frames` for the byte-budget eviction.
    frames_bytes: usize,
    /// Cached video codec resolved from the demuxer's PMT scan.
    codec: Option<video_codec::VideoCodec>,
    /// Set at a stream discontinuity (an input switch), to when it came:
    /// the ring was cleared, and access units are dropped until the new
    /// source's first anchor ([`takes_after_discontinuity`]).
    awaiting_anchor: Option<std::time::Instant>,
}

#[cfg(feature = "media-codecs")]
impl LiveState {
    fn new(program_number: Option<u16>) -> Self {
        Self {
            demuxer: TsDemuxer::new(program_number),
            frames: VecDeque::new(),
            frames_bytes: 0,
            codec: None,
            awaiting_anchor: None,
        }
    }

    fn has_data(&self) -> bool {
        !self.frames.is_empty()
    }

    /// Whether a stream discontinuity's wait for the new source's first
    /// anchor runs, the ring cleared at it.
    fn awaits_anchor(&self) -> bool {
        self.awaiting_anchor.is_some()
    }

    /// The resolved video codec, once the demuxer has classified the stream.
    /// Used to open a warm decoder on escalation.
    fn codec(&self) -> Option<video_codec::VideoCodec> {
        self.codec
    }

    fn ingest(&mut self, ts_payload: &[u8]) {
        let demuxed = self.demuxer.demux(ts_payload);
        for frame in demuxed {
            // A stream discontinuity (an input switch): nothing before it
            // decodes with anything after it. The ring held the old source's
            // last anchor and the new source's pictures after it, and a
            // capture anchored there decoded the new source's pictures
            // against the old one's references — a garbled thumbnail until
            // the new source's first anchor aged the old one out (edge#212).
            // The ring starts again, from the new source's first anchor.
            if matches!(frame, DemuxedFrame::Discontinuity) {
                self.frames.clear();
                self.frames_bytes = 0;
                self.awaiting_anchor = Some(std::time::Instant::now());
                continue;
            }
            // Audio and SCTE-35 are not consumed for thumbnails.
            let Some(au) = VideoAccessUnit::from_frame(frame, self.awaiting_anchor.is_some()) else {
                continue;
            };
            self.codec = Some(au.codec);
            if takes_after_discontinuity(&mut self.awaiting_anchor, au.starts, au.anchor) {
                self.push_frame(au.data, au.pts, au.anchor);
            }
        }
    }

    fn push_frame(&mut self, annex_b: Vec<u8>, pts: u64, anchor: AnchorKind) {
        if annex_b.is_empty() {
            return;
        }
        let bytes = annex_b.len();
        // PTS in the source is unsigned 33-bit; cast to i64 is lossless.
        let pts_i64 = pts as i64;
        self.frames.push_back(ThumbnailFrame {
            annex_b,
            pts: pts_i64,
            anchor,
        });
        self.frames_bytes += bytes;
        while self.frames_bytes > MAX_AU_BUFFER_BYTES {
            match self.frames.pop_front() {
                Some(old) => self.frames_bytes -= old.annex_b.len(),
                None => break,
            }
        }
    }

    /// Snapshot the ring into a `(headers, packets, codec)` tuple ready
    /// for `decode_thumbnail_packets`. Anchor + send-count strategy:
    ///
    /// - **Anchor**: prefer the **most recent IDR** (`AnchorKind::Idr`)
    ///   — codec-defined random-access point, decoder starts cold and
    ///   produces clean output. Some broadcast contribution encoders
    ///   re-emit SPS mid-GOP every few seconds; mistaking those for
    ///   random-access points means feeding the decoder a non-RAP and
    ///   the result is a green / pixelated frame. Only when **no IDR
    ///   exists in the buffer** (open-GOP DVB-T-style streams) do we
    ///   fall back to the most recent `AnchorKind::ParamSet`. As a
    ///   last resort, anchor at `len - MAX_DECODE_FRAMES`.
    /// - **Send count**: at most [`MAX_DECODE_FRAMES`] AUs from the
    ///   anchor forward. Bounds per-tick decoder work regardless of
    ///   GOP length, so a long-GOP MP4 source doesn't decode 250
    ///   frames each tick. The thumbnail trails the live edge by at
    ///   most `MAX_DECODE_FRAMES / fps` seconds in this case.
    fn snapshot_for_decode(
        &self,
        decode_cap: usize,
    ) -> Option<(Vec<u8>, Vec<(Vec<u8>, i64)>, video_codec::VideoCodec)> {
        let codec = self.codec?;
        if self.frames.is_empty() {
            return None;
        }
        let len = self.frames.len();
        let anchor = self
            .frames
            .iter()
            .rposition(|f| f.anchor == AnchorKind::Idr)
            .or_else(|| {
                self.frames
                    .iter()
                    .rposition(|f| f.anchor == AnchorKind::ParamSet)
            })
            .unwrap_or_else(|| len.saturating_sub(decode_cap));

        let packets: Vec<(Vec<u8>, i64)> = self
            .frames
            .iter()
            .skip(anchor)
            .take(decode_cap)
            .map(|f| (f.annex_b.clone(), f.pts))
            .collect();

        let headers = build_headers(&self.demuxer, codec);
        Some((headers, packets, codec))
    }

    async fn capture(&self, decode_cap: usize) -> Result<InternalThumbnailResult, String> {
        let (headers, packets, codec) = self
            .snapshot_for_decode(decode_cap)
            .ok_or_else(|| "no video frames buffered".to_string())?;

        let cfg = video_codec::ThumbnailConfig {
            width: THUMBNAIL_WIDTH,
            height: THUMBNAIL_HEIGHT,
            quality: 5,
        };

        let result = tokio::task::spawn_blocking(move || {
            video_engine::decode_thumbnail_packets(&headers, &packets, codec, &cfg)
                .map_err(|e| format!("in-process thumbnail decode failed: {e}"))
        })
        .await
        .map_err(|e| format!("thumbnail task panicked: {e}"))??;

        Ok(InternalThumbnailResult {
            jpeg: result.jpeg,
            luminance: result.luminance,
        })
    }
}

/// Whether an access unit of `anchor` kind goes in: always, but while a
/// stream discontinuity has a thumbnail path waiting for the new source's
/// first anchor (`awaiting_anchor`, set to when it came), only one a
/// decoder can start on (`starts`), which ends the wait: an IDR / IRAP /
/// MPEG-2 I picture with its sequence header, or, from an IDR-less H.264
/// source, an intra picture or a gradual-refresh recovery point carrying
/// its SPS. An SPS re-sent on any other picture, which some broadcast
/// encoders do mid-GOP, does not: a decoder started there decodes P
/// pictures from nothing. The ring ([`LiveState`]) and the warm decoder
/// ([`WarmTrack`]) wait alike.
///
/// Once the wait has run [`SWITCH_ANCHOR_WAIT`], any anchor ends it, an
/// access unit carrying parameter sets included — as the ring takes a
/// source at its start, before any wait. A source that sends no point to
/// start on after its first — an HEVC intra-refresh encoder, or an H.264
/// one sending no recovery-point messages — used to keep the ring empty
/// until the next switch, and with a thumbnail already published this
/// session an empty ring skips the tick with no alarm and no warm decoder,
/// so the old source's picture stayed up for good (edge#212).
#[cfg(feature = "media-codecs")]
fn takes_after_discontinuity(
    awaiting_anchor: &mut Option<std::time::Instant>,
    starts: bool,
    anchor: AnchorKind,
) -> bool {
    let Some(since) = *awaiting_anchor else {
        return true;
    };
    if !starts {
        if anchor == AnchorKind::None || since.elapsed() < SWITCH_ANCHOR_WAIT {
            return false;
        }
        tracing::debug!(
            "Thumbnail: no random-access point {} s after a stream discontinuity; \
             anchoring on an access unit carrying parameter sets",
            SWITCH_ANCHOR_WAIT.as_secs()
        );
    }
    *awaiting_anchor = None;
    true
}

/// A demuxed video access unit as the thumbnail paths take it.
#[cfg(feature = "media-codecs")]
struct VideoAccessUnit {
    codec: video_codec::VideoCodec,
    /// The access unit ready to feed a decoder: Annex B NAL units, or the
    /// MPEG-2 elementary stream as it came.
    data: Vec<u8>,
    /// Presentation timestamp from the source PES (90 kHz ticks).
    pts: u64,
    anchor: AnchorKind,
    /// A decoder can start on it after a stream discontinuity
    /// ([`takes_after_discontinuity`]). Read only while such a wait runs,
    /// and `false` outside one for an H.264 picture that is no IDR.
    starts: bool,
}

#[cfg(feature = "media-codecs")]
impl VideoAccessUnit {
    /// `frame`'s video access unit, or `None` for a frame that is not one.
    /// `waiting`: a stream discontinuity's wait runs, so whether a decoder
    /// can start on it is asked — of an H.264 picture that is no IDR, a
    /// scan of its NAL units.
    fn from_frame(frame: DemuxedFrame, waiting: bool) -> Option<Self> {
        match frame {
            DemuxedFrame::H264 {
                nalus,
                pts,
                is_keyframe,
                ..
            } => {
                // Classify two-tiered: codec-defined IDR (NAL 5) is a clean
                // random-access point. SPS (NAL 7) is only a hint — some
                // broadcast encoders re-emit SPS mid-GOP every few seconds,
                // so picking an SPS-only AU as anchor mis-decodes the
                // stream. The snapshotter prefers IDR; ParamSet is the
                // open-GOP fallback.
                let has_sps = nalus.iter().any(|n| h264_nal_type(n) == 7);
                let anchor = if is_keyframe {
                    AnchorKind::Idr
                } else if has_sps {
                    AnchorKind::ParamSet
                } else {
                    AnchorKind::None
                };
                // Where an IDR-less source can be started on, with its SPS:
                // an intra picture (an open GOP's, behind a recovery point
                // or not), or a gradual-refresh recovery point (an
                // intra-refresh encoder's, on a P picture). `ParamSet`
                // anchors that end a wait after a switch, where an SPS
                // re-sent on any other picture does not.
                let starts = anchor == AnchorKind::Idr
                    || (anchor == AnchorKind::ParamSet
                        && waiting
                        && (crate::engine::cmaf::nalu::h264_first_picture_is_intra(&nalus)
                            || crate::engine::cmaf::nalu::h264_is_gradual_refresh(&nalus)));
                Some(Self {
                    codec: video_codec::VideoCodec::H264,
                    data: build_annex_b(&nalus),
                    pts,
                    anchor,
                    starts,
                })
            }
            DemuxedFrame::H265 {
                nalus,
                pts,
                is_keyframe,
                ..
            } => {
                // VPS (32) / SPS (33) / PPS (34) at GOP boundary — same
                // two-tier logic as H.264. Prefer codec-defined IDR_W_RADL /
                // IDR_N_LP / CRA_NUT (NAL 19/20/21, already folded into
                // `is_keyframe`); fall back to a parameter-set-bearing AU
                // only when no IDR has been seen.
                let has_param_set = nalus.iter().any(|n| matches!(h265_nal_type(n), 32..=34));
                let anchor = if is_keyframe {
                    AnchorKind::Idr
                } else if has_param_set {
                    AnchorKind::ParamSet
                } else {
                    AnchorKind::None
                };
                Some(Self {
                    codec: video_codec::VideoCodec::Hevc,
                    data: build_annex_b(&nalus),
                    pts,
                    anchor,
                    starts: anchor == AnchorKind::Idr,
                })
            }
            DemuxedFrame::Mpeg2 {
                es,
                pts,
                is_keyframe,
                ..
            } => {
                let anchor = mpeg2_anchor(&es, is_keyframe);
                Some(Self {
                    codec: video_codec::VideoCodec::Mpeg2,
                    data: es,
                    pts,
                    anchor,
                    starts: anchor == AnchorKind::Idr,
                })
            }
            // Audio, a stream discontinuity (the caller's) and SCTE-35 are
            // no video access unit.
            DemuxedFrame::Opus { .. }
            | DemuxedFrame::Aac { .. }
            | DemuxedFrame::OtherAudio { .. }
            | DemuxedFrame::Discontinuity
            | DemuxedFrame::Scte35(_) => None,
        }
    }
}

/// H.264 NAL unit type from the 1-byte header. Returns 0xFF for empty
/// NALUs so caller checks (e.g. `== 7`) never accidentally match.
#[cfg(feature = "media-codecs")]
#[inline]
fn h264_nal_type(nalu: &[u8]) -> u8 {
    if nalu.is_empty() {
        0xFF
    } else {
        nalu[0] & 0x1F
    }
}

/// HEVC NAL unit type from the 1-byte header. Returns 0xFF on empty.
#[cfg(feature = "media-codecs")]
#[inline]
fn h265_nal_type(nalu: &[u8]) -> u8 {
    if nalu.is_empty() {
        0xFF
    } else {
        (nalu[0] >> 1) & 0x3F
    }
}

/// An MPEG-2 access unit's [`AnchorKind`]. A cold decoder starts only on an
/// I-picture whose access unit opens with a `sequence_header`, because
/// [`build_headers`] has none to inject for MPEG-2: that is `Idr`. One that
/// opens with a sequence header but whose picture is not flagged an
/// I-picture is `ParamSet`. An I-picture without one is no anchor: an
/// I-frame-only stream, or an encoder that repeats the sequence header only
/// every few GOPs, sends many, and anchored on the newest of them a fresh
/// decoder decodes nothing.
#[cfg(feature = "media-codecs")]
fn mpeg2_anchor(es: &[u8], is_keyframe: bool) -> AnchorKind {
    match (mpeg2_starts_with_sequence_header(es), is_keyframe) {
        (true, true) => AnchorKind::Idr,
        (true, false) => AnchorKind::ParamSet,
        (false, _) => AnchorKind::None,
    }
}

/// Whether an MPEG-2 access unit starts with `sequence_header`
/// (`0x000001B3`). MPEG-2 broadcasts emit the sequence header at every
/// GoP boundary so any AU carrying one is a safe random-access anchor
/// even before we look for the I-picture.
#[cfg(feature = "media-codecs")]
#[inline]
fn mpeg2_starts_with_sequence_header(es: &[u8]) -> bool {
    let mut i = 0;
    while i + 4 <= es.len() {
        if es[i] == 0x00 && es[i + 1] == 0x00 && es[i + 2] == 0x01 {
            return es[i + 3] == 0xB3;
        }
        i += 1;
        if i > 32 {
            // Sequence header should land within the first few bytes of
            // an anchor AU; bail past that to avoid scanning a whole
            // payload looking for one that isn't there.
            break;
        }
    }
    false
}

/// Concatenate split NAL units (no start codes) into Annex B form by
/// prepending a 4-byte `00 00 00 01` start code in front of each NAL.
#[cfg(feature = "media-codecs")]
fn build_annex_b(nalus: &[Vec<u8>]) -> Vec<u8> {
    let total: usize = nalus.iter().map(|n| n.len() + 4).sum();
    let mut out = Vec::with_capacity(total);
    for nal in nalus {
        if nal.is_empty() {
            continue;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(nal);
    }
    out
}

/// Build the parameter-set blob the decoder needs before any VCL slice.
/// For H.264: SPS+PPS in Annex B; for HEVC: VPS+SPS+PPS. Returns an empty
/// Vec when the demuxer hasn't seen the corresponding NALUs yet — the
/// decoder will pick them up off the first AU that carries them inline.
#[cfg(feature = "media-codecs")]
fn build_headers(demuxer: &TsDemuxer, codec: video_codec::VideoCodec) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    let push = |out: &mut Vec<u8>, nalu: Option<&[u8]>| {
        if let Some(n) = nalu
            && !n.is_empty() {
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                out.extend_from_slice(n);
            }
    };
    match codec {
        video_codec::VideoCodec::H264 => {
            push(&mut out, demuxer.cached_sps());
            push(&mut out, demuxer.cached_pps());
        }
        video_codec::VideoCodec::Hevc => {
            push(&mut out, demuxer.cached_h265_vps());
            push(&mut out, demuxer.cached_h265_sps());
            push(&mut out, demuxer.cached_h265_pps());
        }
        video_codec::VideoCodec::Mpeg2 => {
            // MPEG-2 carries its sequence_header / sequence_extension
            // inline in the bitstream at every GoP boundary; there are
            // no out-of-band parameter sets the demuxer needs to inject.
        }
    }
    out
}

/// One-shot helper for callers that have a buffer of TS bytes (e.g. the
/// replay filmstrip writer). Spins up a fresh `TsDemuxer`, walks the
/// buffer, and returns a snapshot suitable for `decode_thumbnail_packets`
/// — same primitive as the live thumbnail loop, just without the long-
/// lived ring.
#[cfg(feature = "media-codecs")]
pub(crate) fn demux_snapshot_for_decode(
    ts_data: &[u8],
    program_number: Option<u16>,
) -> Option<(Vec<u8>, Vec<(Vec<u8>, i64)>, video_codec::VideoCodec)> {
    let mut state = LiveState::new(program_number);
    state.ingest(ts_data);
    // One-shot snapshot (not on the live cadence path) → full decode window.
    state.snapshot_for_decode(MAX_DECODE_FRAMES)
}

// ════════════════════════════════════════════════════════════════════════
// ffmpeg subprocess fallback (when media-codecs feature is disabled)
// ════════════════════════════════════════════════════════════════════════

#[cfg(not(feature = "media-codecs"))]
struct SubprocessState {
    buffer: VecDeque<Bytes>,
    buffer_bytes: usize,
}

#[cfg(not(feature = "media-codecs"))]
impl SubprocessState {
    fn new() -> Self {
        Self {
            buffer: VecDeque::new(),
            buffer_bytes: 0,
        }
    }

    fn has_data(&self) -> bool {
        self.buffer_bytes > 0
    }

    fn ingest(&mut self, ts_payload: &[u8]) {
        let chunk = Bytes::copy_from_slice(ts_payload);
        let chunk_len = chunk.len();
        self.buffer.push_back(chunk);
        self.buffer_bytes += chunk_len;
        while self.buffer_bytes > MAX_BUFFER_BYTES {
            match self.buffer.pop_front() {
                Some(old) => self.buffer_bytes -= old.len(),
                None => break,
            }
        }
    }

    // `_decode_cap` is the media-codecs frame cap; the subprocess path pipes
    // a raw TS chunk to ffmpeg and lets it pick the frame, so it's unused here.
    async fn capture(&self, _decode_cap: usize) -> Result<InternalThumbnailResult, String> {
        let total: usize = self.buffer.iter().map(|b| b.len()).sum();
        let mut out = BytesMut::with_capacity(total);
        for chunk in &self.buffer {
            out.extend_from_slice(chunk);
        }
        let ts_data = out.freeze();
        generate_thumbnail_subprocess(&ts_data).await
    }
}

#[cfg(not(feature = "media-codecs"))]
fn check_ffmpeg_subprocess_available() -> bool {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(not(feature = "media-codecs"))]
async fn generate_thumbnail_subprocess(ts_data: &[u8]) -> Result<InternalThumbnailResult, String> {
    use tokio::io::AsyncWriteExt;

    let mut child = tokio::process::Command::new("ffmpeg")
        .args([
            "-f", "mpegts",
            "-i", "pipe:0",
            "-vframes", "1",
            "-s", &format!("{THUMBNAIL_WIDTH}x{THUMBNAIL_HEIGHT}"),
            "-q:v", "5",
            "-f", "mjpeg",
            "-an",             // no audio
            "-loglevel", "error",
            "pipe:1",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn ffmpeg: {e}"))?;

    // Write TS data to ffmpeg stdin
    if let Some(mut stdin) = child.stdin.take() {
        let ts_bytes = Bytes::copy_from_slice(ts_data);
        tokio::spawn(async move {
            let _ = stdin.write_all(&ts_bytes).await;
            let _ = stdin.shutdown().await;
        });
    }

    // Wait for ffmpeg with timeout
    let output = tokio::time::timeout(FFMPEG_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| "ffmpeg timed out".to_string())?
        .map_err(|e| format!("ffmpeg failed: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("ffmpeg exited with {}: {}", output.status, stderr.trim()));
    }

    if output.stdout.is_empty() {
        return Err("ffmpeg produced no output".to_string());
    }

    let jpeg = Bytes::from(output.stdout);

    // Black-screen detection via secondary ffmpeg subprocess
    let luminance = detect_black_luminance_subprocess(&jpeg).await;

    Ok(InternalThumbnailResult { jpeg, luminance })
}

/// Detect average luminance via a lightweight ffmpeg invocation (subprocess fallback).
#[cfg(not(feature = "media-codecs"))]
async fn detect_black_luminance_subprocess(jpeg: &[u8]) -> f64 {
    use tokio::io::AsyncWriteExt;

    let result: Result<f64, String> = async {
        let mut child = tokio::process::Command::new("ffmpeg")
            .args([
                "-f", "mjpeg",
                "-i", "pipe:0",
                "-vframes", "1",
                "-s", "4x4",
                "-pix_fmt", "gray",
                "-f", "rawvideo",
                "-loglevel", "error",
                "pipe:1",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("Failed to spawn ffmpeg for black detection: {e}"))?;

        if let Some(mut stdin) = child.stdin.take() {
            let jpeg_bytes = Bytes::copy_from_slice(jpeg);
            tokio::spawn(async move {
                let _ = stdin.write_all(&jpeg_bytes).await;
                let _ = stdin.shutdown().await;
            });
        }

        let output = tokio::time::timeout(BLACK_DETECT_TIMEOUT, child.wait_with_output())
            .await
            .map_err(|_| "black-detect ffmpeg timed out".to_string())?
            .map_err(|e| format!("black-detect ffmpeg failed: {e}"))?;

        if !output.status.success() || output.stdout.is_empty() {
            return Err("black-detect ffmpeg produced no output".to_string());
        }

        let pixels = &output.stdout;
        let sum: f64 = pixels.iter().map(|&p| p as f64).sum();
        Ok(sum / pixels.len() as f64)
    }.await;

    match result {
        Ok(lum) => lum,
        Err(e) => {
            tracing::debug!("Black-screen detection failed: {e}");
            255.0 // assume not black on failure
        }
    }
}

// ── Detection Helpers ───────────────────────────────────────────────────

/// Compute a 64-bit hash of the JPEG bytes for freeze-frame comparison.
///
/// Identical video frames produce identical JPEG output from the same
/// settings, so a byte-level hash is a reliable equality test.
fn hash_jpeg(data: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut hasher);
    hasher.finish()
}

#[cfg(all(test, feature = "media-codecs"))]
mod tests {
    use super::*;

    // ── Capture gate ────────────────────────────────────────────────────
    //
    // Regression guards for the bug where a momentarily-empty AU ring was
    // treated as loss of signal: that raised `no_signal`, tore down the warm
    // decoder and reset the escalation counter every tick, so a short
    // low-rate item (a still-image slate) could never complete the 3-failure
    // warm escalation inside its airtime and produced no thumbnail at all.

    #[test]
    fn gate_silent_feed_is_no_signal_regardless_of_buffer() {
        // A real data timeout wins even if stale AUs or a warm frame linger —
        // those would just re-publish a picture of a feed that has stopped.
        assert_eq!(capture_gate(true, false, false), CaptureGate::NoSignal);
        assert_eq!(capture_gate(true, true, false), CaptureGate::NoSignal);
        assert_eq!(capture_gate(true, true, true), CaptureGate::NoSignal);
    }

    #[test]
    fn gate_empty_ring_on_live_feed_skips_without_alarming() {
        // THE regression: data still arriving, ring momentarily drained.
        // Must NOT be NoSignal — that is what tore down the warm decoder.
        assert_eq!(capture_gate(false, false, false), CaptureGate::Skip);
    }

    #[test]
    fn gate_warm_frame_publishes_even_with_empty_ring() {
        // A warm frame is decoded from the live edge, not from the ring, so an
        // empty ring must not suppress it — this is what actually restores the
        // preview for a low-rate still-image source.
        assert_eq!(capture_gate(false, false, true), CaptureGate::Capture);
    }

    #[test]
    fn gate_buffered_aus_capture() {
        assert_eq!(capture_gate(false, true, false), CaptureGate::Capture);
        assert_eq!(capture_gate(false, true, true), CaptureGate::Capture);
    }

    // ── Warm-decoder source boundary ────────────────────────────────────
    //
    // The warm decoder is one persistent decoder for the whole flow, but a
    // playlist switches sources underneath it. Missing a boundary means it
    // wedges on the previous source's last frame — which the main loop then
    // serves indefinitely (the "frozen thumbnail" failure).

    #[test]
    fn boundary_on_codec_change() {
        use video_codec::VideoCodec::{H264, Mpeg2};
        // H.264 -> MPEG-2 is the case that provably wedged the decoder.
        assert!(is_source_boundary(Mpeg2, H264, 1_000, Some(900)));
        assert!(is_source_boundary(H264, Mpeg2, 1_000, Some(900)));
    }

    #[test]
    fn boundary_on_pts_discontinuity_same_codec() {
        use video_codec::VideoCodec::H264;
        // Same codec, new source timeline (the car -> slate case).
        assert!(is_source_boundary(H264, H264, 5_000_000, Some(1_000)));
        // Backwards jump counts too — a new source can start lower.
        assert!(is_source_boundary(H264, H264, 1_000, Some(5_000_000)));
    }

    #[test]
    fn no_boundary_within_a_source() {
        use video_codec::VideoCodec::H264;
        // Adjacent AUs sit tens of ms apart (3600 ticks = 40 ms at 25 fps);
        // normal progression must not force a decoder re-open.
        assert!(!is_source_boundary(H264, H264, 3_600, Some(0)));
        assert!(!is_source_boundary(H264, H264, 90_000, Some(3_600)));
        // B-frame reorder is well under the 1 s threshold.
        assert!(!is_source_boundary(H264, H264, 10_000, Some(13_600)));
    }

    #[test]
    fn no_boundary_on_first_frame() {
        use video_codec::VideoCodec::H264;
        // Nothing to compare against yet — must not thrash the decoder open.
        assert!(!is_source_boundary(H264, H264, 12_345, None));
    }

    #[test]
    fn build_annex_b_prepends_start_codes() {
        let nalus = vec![vec![0x67, 0x42, 0x00], vec![0x68, 0xCE], vec![0x65, 0x88]];
        let out = build_annex_b(&nalus);
        // Expect 0x00000001 prefix in front of each NAL.
        assert_eq!(&out[0..4], &[0x00, 0x00, 0x00, 0x01]);
        assert_eq!(&out[4..7], &[0x67, 0x42, 0x00]);
        assert_eq!(&out[7..11], &[0x00, 0x00, 0x00, 0x01]);
        assert_eq!(&out[11..13], &[0x68, 0xCE]);
        assert_eq!(&out[13..17], &[0x00, 0x00, 0x00, 0x01]);
        assert_eq!(&out[17..19], &[0x65, 0x88]);
    }

    #[test]
    fn build_annex_b_skips_empty_nalus() {
        let nalus: Vec<Vec<u8>> = vec![Vec::new(), vec![0x67, 0x42], Vec::new()];
        let out = build_annex_b(&nalus);
        // One NAL emitted: 4-byte start code + 2-byte body.
        assert_eq!(out.len(), 6);
        assert_eq!(&out[0..4], &[0x00, 0x00, 0x00, 0x01]);
        assert_eq!(&out[4..6], &[0x67, 0x42]);
    }

    #[test]
    fn configured_interval_roundtrips_and_clamps() {
        // The live-cadence channel the loop reads each iteration. None = the
        // spawn default; values clamp to the validated 1..=60 range.
        let acc = ThumbnailAccumulator::new();
        assert_eq!(acc.configured_interval(), None);
        acc.init_configured_interval(Some(2));
        assert_eq!(acc.configured_interval(), Some(2));
        acc.set_configured_interval(Some(1));
        assert_eq!(acc.configured_interval(), Some(1));
        acc.set_configured_interval(Some(30));
        assert_eq!(acc.configured_interval(), Some(30));
        acc.set_configured_interval(None);
        assert_eq!(acc.configured_interval(), None);
        // Clamp out-of-range to the bounds rather than 0 (which would mean
        // "default") or an unbounded value.
        acc.set_configured_interval(Some(0));
        assert_eq!(acc.configured_interval(), Some(1));
        acc.set_configured_interval(Some(1000));
        assert_eq!(acc.configured_interval(), Some(60));
    }

    #[test]
    fn thumbnail_timing_default_matches_legacy_5s() {
        // None must reproduce the historical hardcoded behaviour exactly.
        let t = resolve_thumbnail_timing(None);
        assert_eq!(t.interval, Duration::from_secs(5));
        assert_eq!(t.freeze_sample_interval, Duration::from_secs(5));
        assert_eq!(t.freeze_threshold, 6);
        assert_eq!(t.decode_frames_cap, 50);
    }

    #[test]
    fn freeze_sampling_floor_is_cadence_independent() {
        // The load-bearing fix: freeze sampling never goes faster than the
        // 5 s floor (so fast previews sample like the 5 s default); slow
        // cadences sample once per capture and the threshold scales down so
        // "frozen" still fires at ~FREEZE_WINDOW_SECS.
        let cases = [
            (1u32, 5u64, 6u64),
            (2, 5, 6),
            (5, 5, 6),
            (10, 10, 3),
            (30, 30, 2), // ceil(30/30)=1 → floored to 2
        ];
        for (secs, want_sample_secs, want_threshold) in cases {
            let t = resolve_thumbnail_timing(Some(secs));
            assert_eq!(
                t.freeze_sample_interval,
                Duration::from_secs(want_sample_secs),
                "freeze sample interval wrong at {secs}s"
            );
            assert_eq!(
                t.freeze_threshold, want_threshold,
                "freeze threshold wrong at {secs}s"
            );
        }
    }

    #[test]
    fn decode_cap_keeps_decode_rate_bounded() {
        // Per-capture decode scales with cadence so the decode RATE stays at
        // or below the proven 5 s load (~10 AU/s) — not the 50 AU/s a naive
        // 1 s cadence would have burned per generator.
        let cases = [(1u32, 10usize), (2, 20), (5, 50), (10, 50), (30, 50)];
        for (secs, want_cap) in cases {
            let t = resolve_thumbnail_timing(Some(secs));
            assert_eq!(t.decode_frames_cap, want_cap, "decode cap wrong at {secs}s");
            let rate = t.decode_frames_cap as f64 / secs as f64;
            assert!(rate <= 10.0 + 1e-9, "decode rate {rate} AU/s too high at {secs}s");
        }
    }

    #[test]
    fn thumbnail_timing_clamps_out_of_range() {
        // Even if an out-of-range value slips past config validation, the
        // resolver clamps to 1..=60 rather than producing a zero-duration
        // interval (which would busy-loop the timer).
        assert_eq!(resolve_thumbnail_timing(Some(0)).interval, Duration::from_secs(1));
        assert_eq!(resolve_thumbnail_timing(Some(1000)).interval, Duration::from_secs(60));
    }

    /// Drive `process_capture` directly with synthetic frames + fabricated
    /// monotonic timestamps to prove the freeze behaviour end-to-end. This is
    /// the regression guard for the 1 s false-frozen bug.
    fn run_capture_sim(
        cadence_secs: u32,
        ticks: u64,
        jpeg_for: impl Fn(u64) -> Bytes,
    ) -> (bool, Option<u64>) {
        let stats = ThumbnailAccumulator::new();
        let timing = resolve_thumbnail_timing(Some(cadence_secs));
        let base = std::time::Instant::now();
        let mut last_sample: Option<std::time::Instant> = None;
        let mut last_frozen = false;
        let mut first_frozen_tick: Option<u64> = None;
        for i in 0..ticks {
            let result = InternalThumbnailResult {
                jpeg: jpeg_for(i),
                luminance: 100.0, // not black
            };
            // Captures are `cadence_secs` apart on the wall clock.
            let now = base + Duration::from_secs(i * cadence_secs as u64);
            process_capture(&stats, &timing, &result, now, &mut last_sample, &mut last_frozen);
            if last_frozen && first_frozen_tick.is_none() {
                first_frozen_tick = Some(i);
            }
        }
        (last_frozen, first_frozen_tick)
    }

    #[test]
    fn freeze_never_trips_on_distinct_fast_captures() {
        // A healthy feed previewed at 1 s — a different frame every second —
        // must NEVER read as frozen. This is exactly what regressed.
        let (frozen, _) =
            run_capture_sim(1, 60, |i| Bytes::from(vec![i as u8, (i >> 8) as u8, 0xAB]));
        assert!(!frozen, "distinct frames at 1 s must never read as frozen");
    }

    #[test]
    fn freeze_trips_after_window_on_static_feed_at_any_cadence() {
        // A genuinely static feed must still be caught. At 1 s preview cadence
        // freeze samples every 5 s (floor) with threshold 6, so the 6th
        // identical sample lands at t=25 s — not on the 2nd 1 s capture.
        let frozen_jpeg = Bytes::from_static(b"static-frame-bytes");
        let (frozen_1s, at_1s) = run_capture_sim(1, 40, |_| frozen_jpeg.clone());
        assert!(frozen_1s, "a static feed at 1 s must eventually read frozen");
        // 6 samples at the 5 s floor: ticks 0,5,10,15,20,25 → frozen at tick 25.
        assert_eq!(at_1s, Some(25), "frozen fired at the wrong 1 s tick");

        // Same at the 5 s default: samples every tick, threshold 6 → tick 5.
        let (frozen_5s, at_5s) = run_capture_sim(5, 12, |_| frozen_jpeg.clone());
        assert!(frozen_5s);
        assert_eq!(at_5s, Some(5), "frozen fired at the wrong 5 s tick");
    }

    #[test]
    fn freeze_clears_when_a_static_feed_resumes_motion() {
        // Static for a while (trips frozen), then frames change again: the
        // next freeze sample with a different hash must clear the alarm.
        let stats = ThumbnailAccumulator::new();
        let timing = resolve_thumbnail_timing(Some(1)); // sample every 5 s
        let base = std::time::Instant::now();
        let mut last_sample = None;
        let mut last_frozen = false;
        let frozen_jpeg = Bytes::from_static(b"frozen");
        // 35 s of static → frozen by t=25 s.
        for i in 0..36u64 {
            let r = InternalThumbnailResult { jpeg: frozen_jpeg.clone(), luminance: 100.0 };
            process_capture(&stats, &timing, &r, base + Duration::from_secs(i), &mut last_sample, &mut last_frozen);
        }
        assert!(last_frozen, "should be frozen after 35 s static");
        // Motion resumes: distinct frames. The next freeze sample (≥5 s after
        // the last) sees a new hash and clears.
        for i in 36..46u64 {
            let r = InternalThumbnailResult { jpeg: Bytes::from(vec![i as u8]), luminance: 100.0 };
            process_capture(&stats, &timing, &r, base + Duration::from_secs(i), &mut last_sample, &mut last_frozen);
        }
        assert!(!last_frozen, "frozen must clear once motion resumes");
        assert_ne!(stats.current_alarm(), Some("frozen".to_string()));
    }

    /// The first picture a fresh `codec` decoder makes of `es`.
    fn first_picture(codec: video_codec::VideoCodec, es: &[u8]) -> video_engine::DecodedFrame {
        let mut decoder = video_engine::VideoDecoder::open(codec).unwrap();
        decoder.send_packet(es).unwrap();
        decoder.send_flush().unwrap();
        decoder.receive_frame().expect("a picture")
    }

    /// Two feeds of one size a Take can switch between: a 4:2:2 10-bit one
    /// (`h264_176x144_422p10_1f.h264`, one frame of `testsrc` from libx264
    /// High 4:2:2, made with `ffmpeg -f lavfi -i
    /// testsrc=size=176x144:rate=25 -frames:v 1 -c:v libx264 -profile:v
    /// high422 -pix_fmt yuv422p10le -preset veryfast -crf 35 -bsf:v
    /// filter_units=remove_types=6 -f h264`) and a 4:2:0 8-bit one (the
    /// vendored MPEG-2 stream's first picture). The warm scaler is built
    /// for each frame's own pixel format; keyed on the size alone it kept
    /// the 4:2:2 10-bit context for the 4:2:0 8-bit picture.
    #[test]
    fn a_pixel_format_change_at_one_size_rebuilds_the_warm_scaler() {
        use video_codec::{VideoChroma, VideoCodec};
        video_engine::silence_ffmpeg_logs();
        let ten_bit = first_picture(VideoCodec::H264, include_bytes!("testdata/h264_176x144_422p10_1f.h264"));
        let m2v: &[u8] = include_bytes!("testdata/mpeg2_176x144_25p_40f.m2v");
        let second_picture = (4..m2v.len() - 4).find(|&i| m2v[i..i + 4] == [0, 0, 1, 0]).unwrap();
        let second_picture = (second_picture + 4..m2v.len() - 4)
            .find(|&i| m2v[i..i + 4] == [0, 0, 1, 0])
            .unwrap();
        let eight_bit = first_picture(VideoCodec::Mpeg2, &m2v[..second_picture]);
        assert_eq!((ten_bit.width(), ten_bit.height()), (176, 144));
        assert_eq!((eight_bit.width(), eight_bit.height()), (176, 144));
        assert_eq!(Some(ten_bit.pixel_format()), video_engine::av_pix_fmt_for_yuv(VideoChroma::Yuv422, 10));
        assert_eq!(Some(eight_bit.pixel_format()), video_engine::av_pix_fmt_for_yuv(VideoChroma::Yuv420, 8));

        let cfg = video_codec::ThumbnailConfig {
            width: THUMBNAIL_WIDTH,
            height: THUMBNAIL_HEIGHT,
            quality: 5,
        };
        let encoder = video_engine::JpegEncoder::new(cfg.quality);
        let mut scaler = SourceScaler::default();
        for frame in [&ten_bit, &eight_bit, &ten_bit] {
            assert!(warm_scale_encode(frame, &mut scaler, &encoder, &cfg).is_some());
            assert_eq!(
                scaler.source(),
                Some((176, 144, frame.pixel_format())),
                "a scaler built for this frame's own pixel format"
            );
        }
    }

    /// Read the committed long-GOP asset (22 s keyframe interval), or None to
    /// skip when it isn't present (fresh checkout without the testbed asset).
    fn load_long_gop_asset() -> Option<Vec<u8>> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../testbed/assets/longgop_g550_25fps.ts"
        );
        match std::fs::read(path) {
            Ok(b) => Some(b),
            Err(_) => {
                eprintln!("SKIP long-GOP empirical test: asset not found at {path}");
                None
            }
        }
    }

    /// Empirical, real-decode proof of the long-GOP fix. Feeds a moving source
    /// with a 22 s keyframe interval through the COLD path (which pins to a
    /// frame just after each keyframe) and the WARM decode logic (a persistent
    /// decoder that tracks every frame), and asserts the warm path yields far
    /// more distinct previews. Deterministic — no threads or wall-clock timing.
    #[test]
    fn empirical_warm_refreshes_long_gop_while_cold_pins() {
        use std::collections::HashSet;
        let Some(ts) = load_long_gop_asset() else {
            return;
        };
        video_engine::silence_ffmpeg_logs();
        let cfg = video_codec::ThumbnailConfig {
            width: THUMBNAIL_WIDTH,
            height: THUMBNAIL_HEIGHT,
            quality: 5,
        };

        // ── COLD: progressive ingest + capture from the most-recent keyframe.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut cold_hashes: HashSet<u64> = HashSet::new();
        rt.block_on(async {
            let mut state = LiveState::new(None);
            for chunk in ts.chunks(188 * 280) {
                state.ingest(chunk);
                if let Ok(r) = state.capture(50).await {
                    cold_hashes.insert(hash_jpeg(&r.jpeg));
                }
            }
        });

        // ── WARM decode logic: one persistent decoder over the whole stream,
        // republishing the latest frame as it advances (what the warm thread
        // does, exercised synchronously so the measurement is deterministic).
        let mut warm_hashes: HashSet<u64> = HashSet::new();
        let mut demuxer = TsDemuxer::new(None);
        let mut decoder = video_engine::VideoDecoder::open(video_codec::VideoCodec::H264).unwrap();
        let mut scaler = SourceScaler::default();
        let encoder = video_engine::JpegEncoder::new(cfg.quality);
        let mut frame_no = 0u32;
        for chunk in ts.chunks(188 * 7) {
            for frame in demuxer.demux(chunk) {
                let (au, pts): (Vec<u8>, u64) = match frame {
                    DemuxedFrame::H264 { nalus, pts, .. } => (build_annex_b(&nalus), pts),
                    _ => continue,
                };
                if decoder.send_packet_with_pts(&au, pts as i64).is_err() {
                    continue;
                }
                while let Ok(f) = decoder.receive_frame() {
                    frame_no += 1;
                    // Sample roughly the rate the async loop would at ~1 s.
                    if frame_no.is_multiple_of(25)
                        && let Some(r) = warm_scale_encode(&f, &mut scaler, &encoder, &cfg) {
                            warm_hashes.insert(hash_jpeg(&r.jpeg));
                        }
                }
            }
        }

        eprintln!(
            "long-GOP (22 s keyframe interval): COLD distinct previews = {}, WARM distinct previews = {} (over ~{} decoded frames)",
            cold_hashes.len(),
            warm_hashes.len(),
            frame_no
        );
        // Cold pins to a couple of frames (one short burst per 22 s keyframe);
        // warm tracks the moving picture and refreshes throughout.
        assert!(
            warm_hashes.len() >= 10,
            "warm should produce many distinct previews on a long-GOP source (got {})",
            warm_hashes.len()
        );
        assert!(
            warm_hashes.len() > cold_hashes.len() * 3,
            "warm ({}) should refresh far more often than cold ({}) on a long-GOP source",
            warm_hashes.len(),
            cold_hashes.len()
        );
    }

    /// Smoke test for the THREADED warm decoder end-to-end: feed the asset and
    /// confirm the dedicated thread locks and republishes at least a couple of
    /// distinct previews into the shared slot. Tolerant of timing/drops.
    #[test]
    fn warm_decoder_thread_produces_previews() {
        use std::collections::HashSet;
        let Some(ts) = load_long_gop_asset() else {
            return;
        };
        let cfg = video_codec::ThumbnailConfig {
            width: THUMBNAIL_WIDTH,
            height: THUMBNAIL_HEIGHT,
            quality: 5,
        };
        let warm = WarmDecoder::spawn(video_codec::VideoCodec::H264, None, cfg);
        let mut hashes: HashSet<u64> = HashSet::new();
        for chunk in ts.chunks(188 * 7) {
            warm.feed(Bytes::copy_from_slice(chunk));
            // Pace gently so the bounded channel isn't constantly overrun and
            // the wall-clock encode gate produces distinct samples.
            std::thread::sleep(std::time::Duration::from_millis(2));
            if let Some(r) = warm.latest() {
                hashes.insert(hash_jpeg(&r.jpeg));
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
        if let Some(r) = warm.latest() {
            hashes.insert(hash_jpeg(&r.jpeg));
        }
        warm.shutdown();
        eprintln!("threaded warm decoder distinct previews = {}", hashes.len());
        assert!(
            hashes.len() >= 2,
            "threaded warm decoder should republish multiple distinct previews (got {})",
            hashes.len()
        );
    }

    /// The vendored MPEG-2 stream (`mpeg2_176x144_25p_40f.m2v`: an I picture
    /// every twelve, P pictures between) cut into access units, a sequence
    /// and GOP header going with the picture after them, as a muxer sends
    /// them.
    fn mpeg2_access_units() -> Vec<&'static [u8]> {
        let m2v: &'static [u8] = include_bytes!("testdata/mpeg2_176x144_25p_40f.m2v");
        let mut starts = vec![0];
        let mut has_picture = false;
        for i in 0..m2v.len() - 3 {
            if m2v[i..i + 3] != [0, 0, 1] || !matches!(m2v[i + 3], 0xB3 | 0xB8 | 0x00) {
                continue;
            }
            if has_picture {
                starts.push(i);
                has_picture = false;
            }
            has_picture |= m2v[i + 3] == 0x00;
        }
        starts.push(m2v.len());
        let aus: Vec<&[u8]> = starts.windows(2).map(|w| &m2v[w[0]..w[1]]).collect();
        assert_eq!(aus.len(), 40);
        for (n, au) in aus.iter().enumerate() {
            let anchor = mpeg2_anchor(au, crate::engine::ts_demux::mpeg2_au_is_keyframe(au));
            let want = if n % 12 == 0 { AnchorKind::Idr } else { AnchorKind::None };
            assert_eq!(anchor, want, "access unit {n}");
        }
        aus
    }

    /// One MPEG-2 program's TS (video on PID 0x200), each access unit a PES
    /// of its own at `(slot, au)`'s PTS, 900 000 + slot × 3 600: a flow's
    /// timeline that a switch does not break, as the master clock keeps it.
    struct Mpeg2Ts {
        cc: u8,
    }

    impl Mpeg2Ts {
        fn pts(slot: u64) -> u64 {
            900_000 + slot * 3_600
        }

        /// The PAT and the PMT at `version`; a new version is a switch.
        fn psi(version: u8) -> Vec<u8> {
            use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
            let mut ts = if version == 0 { pat_packet(&[(1, 0x100)], 0, 0).to_vec() } else { Vec::new() };
            let section = pmt_section(1, version, 0x200, &[], &[(0x02, 0x200, &[])]);
            ts.extend(packetize_sections(0x100, &[&section], version)[0]);
            ts
        }

        fn pictures(&mut self, pictures: &[(u64, &[u8])]) -> Vec<u8> {
            let mut ts = Vec::new();
            for (slot, au) in pictures {
                ts.extend(crate::engine::ts_test_fixtures::pes_packets(0x200, 0xE0, au, Self::pts(*slot), &mut self.cc));
            }
            ts
        }
    }

    /// What [`WarmTrack::feed`] told its caller, the pictures by PTS.
    #[derive(Debug, PartialEq)]
    enum Warm {
        Left,
        Opened,
        Picture(i64),
    }

    fn warm_feed(track: &mut WarmTrack, ts: &[u8]) -> Vec<Warm> {
        let mut seen = Vec::new();
        track
            .feed(ts, |event| {
                seen.push(match event {
                    WarmEvent::Left => Warm::Left,
                    WarmEvent::Opened => Warm::Opened,
                    WarmEvent::Picture(f) => Warm::Picture(f.pts().expect("a picture's PTS")),
                })
            })
            .expect("the decoder opens");
        seen
    }

    /// The old source's twelve pictures (a GOP of the stream) into a fresh
    /// warm track; what came out of it.
    fn warm_track_on_the_old_source(aus: &[&'static [u8]], ts: &mut Mpeg2Ts) -> (WarmTrack, Vec<Warm>) {
        let mut track = WarmTrack::new(video_codec::VideoCodec::Mpeg2, None);
        let mut feed = Mpeg2Ts::psi(0);
        let old: Vec<(u64, &[u8])> = (0..12).map(|n| (n as u64, aus[n])).collect();
        feed.extend(ts.pictures(&old));
        let seen = warm_feed(&mut track, &feed);
        (track, seen)
    }

    /// The warm decoder at an input switch to a source caught mid-GOP, on a
    /// timeline the switch does not break (the flow's master clock): its
    /// published frame is withdrawn at the discontinuity, nothing is decoded
    /// until the new source's first anchor, and a fresh decoder opened there
    /// publishes the new source from it. The decoder used to run on across
    /// the switch — the PTS showed no boundary — decoding the new source's
    /// P pictures against the old source's references, and its garbled
    /// pictures were published (preferred to the ring, which a switch
    /// clears) until the new source's first I picture (edge#212).
    #[test]
    fn the_warm_decoder_starts_again_at_a_discontinuity_on_the_new_anchor() {
        video_engine::silence_ffmpeg_logs();
        let aus = mpeg2_access_units();
        let mut ts = Mpeg2Ts { cc: 0 };
        let (mut track, seen) = warm_track_on_the_old_source(&aus, &mut ts);
        assert_eq!(seen.first(), Some(&Warm::Opened), "{seen:?}");
        assert!(seen.len() > 5, "the old source decodes: {seen:?}");

        // The switch, and the new source's P pictures ahead of its next I
        // picture (the stream's 18th to 23rd), on the clock's next slots.
        let mut feed = Mpeg2Ts::psi(1);
        let before: Vec<(u64, &[u8])> = (18..24).map(|n| (n as u64 - 6, aus[n])).collect();
        feed.extend(ts.pictures(&before));
        let seen = warm_feed(&mut track, &feed);
        let left = seen.iter().position(|s| *s == Warm::Left).expect("the published frame withdrawn");
        assert_eq!(left, seen.len() - 1, "nothing decoded after the switch: {seen:?}");
        assert!(
            seen[..left].iter().all(|s| matches!(s, Warm::Picture(p) if *p < Mpeg2Ts::pts(12) as i64)),
            "the old source's last pictures alone before it: {seen:?}"
        );

        // The new source's I picture with its sequence header, and on. The
        // last one waits in the demuxer for the next PES start.
        let from: Vec<(u64, &[u8])> = (24..31).map(|n| (n as u64 - 6, aus[n])).collect();
        let seen = warm_feed(&mut track, &ts.pictures(&from));
        assert_eq!(seen.first(), Some(&Warm::Opened), "{seen:?}");
        let pictures: Vec<i64> = seen[1..]
            .iter()
            .map(|s| match s {
                Warm::Picture(p) => *p,
                other => panic!("{other:?} in {seen:?}"),
            })
            .collect();
        let want: Vec<i64> = (18..24).map(|slot| Mpeg2Ts::pts(slot) as i64).collect();
        // A single-threaded MPEG-2 decoder holds one picture back.
        assert_eq!(pictures, &want[..want.len() - 1], "the new source, from its I picture");
    }

    /// The warm decoder's wait after a switch ends as the ring's does
    /// ([`takes_after_discontinuity`]): within [`SWITCH_ANCHOR_WAIT`] an
    /// access unit carrying parameter sets that is no anchor (an MPEG-2 P
    /// picture behind a sequence header) does not end it; past it, it does,
    /// and an access unit without them still does not.
    #[test]
    fn the_warm_decoders_wait_after_a_switch_gives_up_on_its_limit() {
        video_engine::silence_ffmpeg_logs();
        let aus = mpeg2_access_units();
        let mut ts = Mpeg2Ts { cc: 0 };
        let (mut track, _) = warm_track_on_the_old_source(&aus, &mut ts);
        // The sequence header and its extension, ahead of the GOP header.
        let gop = aus[0].windows(4).position(|w| w == [0, 0, 1, 0xB8]).unwrap();
        let with_sets: Vec<u8> = [&aus[0][..gop], aus[18]].concat();
        assert_eq!(
            mpeg2_anchor(&with_sets, crate::engine::ts_demux::mpeg2_au_is_keyframe(&with_sets)),
            AnchorKind::ParamSet
        );

        let mut feed = Mpeg2Ts::psi(1);
        feed.extend(ts.pictures(&[(12, &with_sets), (13, aus[19])]));
        let seen = warm_feed(&mut track, &feed);
        assert_eq!(seen.last(), Some(&Warm::Left), "within the wait: {seen:?}");

        track.awaiting_anchor = track.awaiting_anchor.map(|since| since - SWITCH_ANCHOR_WAIT);
        let seen = warm_feed(&mut track, &ts.pictures(&[(14, aus[20])]));
        assert!(seen.is_empty(), "no sets: {seen:?}");
        let seen = warm_feed(&mut track, &ts.pictures(&[(15, &with_sets), (16, aus[22])]));
        assert_eq!(seen.first(), Some(&Warm::Opened), "the sets past the limit: {seen:?}");
        assert!(track.awaiting_anchor.is_none());
    }

    /// The warm decoder thread at an input switch: the frame it publishes is
    /// withdrawn at the discontinuity, so the main loop serves nothing of a
    /// source it has left, and the new source's first anchor is published
    /// at once.
    #[test]
    fn the_warm_decoder_thread_withdraws_its_frame_at_a_discontinuity() {
        let wait_for = |warm: &WarmDecoder, published: bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while warm.latest().is_some() != published {
                assert!(std::time::Instant::now() < deadline, "published = {published} not reached");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let aus = mpeg2_access_units();
        let mut ts = Mpeg2Ts { cc: 0 };
        let cfg = video_codec::ThumbnailConfig {
            width: THUMBNAIL_WIDTH,
            height: THUMBNAIL_HEIGHT,
            quality: 5,
        };
        let warm = WarmDecoder::spawn(video_codec::VideoCodec::Mpeg2, None, cfg);
        let mut feed = Mpeg2Ts::psi(0);
        let old: Vec<(u64, &[u8])> = (0..12).map(|n| (n as u64, aus[n])).collect();
        feed.extend(ts.pictures(&old));
        warm.feed(Bytes::from(feed));
        wait_for(&warm, true);

        let mut feed = Mpeg2Ts::psi(1);
        let before: Vec<(u64, &[u8])> = (18..24).map(|n| (n as u64 - 6, aus[n])).collect();
        feed.extend(ts.pictures(&before));
        warm.feed(Bytes::from(feed));
        wait_for(&warm, false);

        let from: Vec<(u64, &[u8])> = (24..31).map(|n| (n as u64 - 6, aus[n])).collect();
        warm.feed(Bytes::from(ts.pictures(&from)));
        wait_for(&warm, true);
        warm.shutdown();
    }

    /// An input switch starts the ring again: until the new source's first
    /// anchor there is nothing to capture, and then the capture starts
    /// there. The ring used to keep the old source's last IDR, and a capture
    /// before the new source's first one anchored on it and decoded the new
    /// source's pictures against the old one's references.
    #[test]
    fn a_discontinuity_waits_for_the_new_anchor() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pes_packets, pmt_section};
        let au = |key: bool, tag: u8| {
            let mut au = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
            au.resize(300, tag);
            au
        };
        let pmt = |version: u8| {
            let section = pmt_section(1, version, 0x200, &[], &[(0x1B, 0x200, &[])]);
            packetize_sections(0x100, &[&section], version)[0]
        };
        let mut state = LiveState::new(None);
        let mut cc = 0;
        let mut ts = pat_packet(&[(1, 0x100)], 0, 0).to_vec();
        ts.extend(pmt(0));
        ts.extend(pes_packets(0x200, 0xE0, &au(true, 0xA1), 900_000, &mut cc));
        for i in 1..4 {
            ts.extend(pes_packets(0x200, 0xE0, &au(false, 0xA1), 900_000 + i * 3_600, &mut cc));
        }
        // The switch, and the new source's pictures before its IDR.
        ts.extend(pmt(1));
        for i in 0..3 {
            ts.extend(pes_packets(0x200, 0xE0, &au(false, 0xB2), 5_000_000 + i * 3_600, &mut cc));
        }
        state.ingest(&ts);
        assert!(state.snapshot_for_decode(MAX_DECODE_FRAMES).is_none(), "nothing to capture yet");

        let mut ts = Vec::new();
        ts.extend(pes_packets(0x200, 0xE0, &au(true, 0xB2), 5_010_800, &mut cc));
        for i in 1..3 {
            ts.extend(pes_packets(0x200, 0xE0, &au(false, 0xB2), 5_010_800 + i * 3_600, &mut cc));
        }
        state.ingest(&ts);
        let (_headers, packets, _codec) = state.snapshot_for_decode(MAX_DECODE_FRAMES).unwrap();
        // The last picture waits in the demuxer for the next PES start.
        let pts: Vec<i64> = packets.iter().map(|p| p.1).collect();
        assert_eq!(pts, [5_010_800, 5_014_400], "from the new source's IDR");
        assert!(packets.iter().all(|p| *p.0.last().unwrap() == 0xB2), "the new source's alone");
    }

    /// After a switch the ring takes the new source from the first access
    /// unit a decoder can start on, with its SPS: an IDR; from an IDR-less
    /// source an intra picture, behind a recovery point or not (an open GOP
    /// sends either); and a gradual-refresh recovery point on a P picture,
    /// all an intra-refresh encoder sends after its first IDR (x264, NVENC).
    /// Before it, neither a P picture carrying an SPS with no recovery point
    /// (an SPS some broadcast encoders re-send mid-GOP, whose capture would
    /// decode P pictures from nothing) nor an intra picture without its SPS
    /// ends the wait. The wait used to end on an IDR or an intra recovery
    /// point alone, and after a switch to an intra-refresh or open-GOP
    /// source without recovery points the ring stayed empty for good.
    #[test]
    fn the_wait_after_a_switch_ends_where_a_decoder_can_start() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pes_packets, pmt_section};
        const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x28, 0xAD];
        const PPS: &[u8] = &[0x68, 0xEE, 0x3C, 0x80];
        const SEI_RP: &[u8] = &[0x06, 0x00, 0x01, 0xC0, 0x06, 0x01, 0x84, 0x01, 0x01, 0x32, 0x80];
        const IDR: &[u8] = &[0x65, 0x88];
        const I_SLICE: &[u8] = &[0x41, 0x88, 0xB8, 0xA4];
        const P_SLICE: &[u8] = &[0x41, 0x9A, 0xF0, 0x98];
        let au = |nals: &[&[u8]], tag: u8| {
            let mut au = Vec::new();
            for nal in nals {
                au.extend([0, 0, 0, 1]);
                au.extend(*nal);
            }
            au.resize(au.len() + 300, tag);
            au
        };
        let pmt = |version: u8| {
            let section = pmt_section(1, version, 0x200, &[], &[(0x1B, 0x200, &[])]);
            packetize_sections(0x100, &[&section], version)[0]
        };
        let starts: [(&str, &[&[u8]]); 4] = [
            ("an IDR", &[SPS, PPS, IDR]),
            ("an intra recovery point", &[SPS, PPS, SEI_RP, I_SLICE]),
            ("an intra picture with no recovery point", &[SPS, PPS, I_SLICE]),
            ("a gradual-refresh recovery point", &[SPS, PPS, SEI_RP, P_SLICE]),
        ];
        for (start, nals) in starts {
            let mut state = LiveState::new(None);
            let mut cc = 0;
            let mut ts = pat_packet(&[(1, 0x100)], 0, 0).to_vec();
            ts.extend(pmt(0));
            ts.extend(pes_packets(0x200, 0xE0, &au(&[SPS, PPS, IDR], 0xA1), 900_000, &mut cc));
            ts.extend(pes_packets(0x200, 0xE0, &au(&[P_SLICE], 0xA1), 903_600, &mut cc));
            ts.extend(pmt(1));
            // The new source's pictures before its anchor: an SPS on a P
            // picture with no recovery point, an intra picture without its
            // SPS, and a P picture.
            let before: [&[&[u8]]; 3] = [&[SPS, PPS, P_SLICE], &[I_SLICE], &[P_SLICE]];
            for (i, nals) in before.into_iter().enumerate() {
                ts.extend(pes_packets(0x200, 0xE0, &au(nals, 0xB2), 5_000_000 + i as u64 * 3_600, &mut cc));
            }
            state.ingest(&ts);
            assert!(state.snapshot_for_decode(MAX_DECODE_FRAMES).is_none(), "{start}: nothing yet");

            let mut ts = pes_packets(0x200, 0xE0, &au(nals, 0xB2), 5_010_800, &mut cc);
            for i in 1..3 {
                ts.extend(pes_packets(0x200, 0xE0, &au(&[P_SLICE], 0xB2), 5_010_800 + i * 3_600, &mut cc));
            }
            state.ingest(&ts);
            let (_headers, packets, _codec) = state.snapshot_for_decode(MAX_DECODE_FRAMES).unwrap();
            // The last picture waits in the demuxer for the next PES start.
            let pts: Vec<i64> = packets.iter().map(|p| p.1).collect();
            assert_eq!(pts, [5_010_800, 5_014_400], "{start}: from the new source's anchor");
        }
    }

    /// A new source that sends no point to start on after a switch — an
    /// HEVC intra-refresh encoder, or an H.264 one sending no recovery
    /// points — has the ring take it from the first access unit carrying
    /// parameter sets once the wait has run [`SWITCH_ANCHOR_WAIT`], as at a
    /// source's start: before it nothing, and past it no access unit without
    /// one. The ring used to stay empty until the next switch, and the old
    /// source's thumbnail stayed up for good.
    #[test]
    fn the_wait_after_a_switch_gives_up_on_its_limit() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pes_packets, pmt_section};
        const H264_SETS: &[&[u8]] = &[&[0x67, 0x64, 0x00, 0x28, 0xAD], &[0x68, 0xEE, 0x3C, 0x80]];
        const H264_P: &[u8] = &[0x41, 0x9A, 0xF0, 0x98];
        const HEVC_SETS: &[&[u8]] = &[&[0x40, 0x01, 0x0C], &[0x42, 0x01, 0x01], &[0x44, 0x01, 0xC1]];
        const HEVC_TRAIL: &[u8] = &[0x02, 0x01, 0xD0];
        let au = |nals: &[&[u8]], tag: u8| {
            let mut au = Vec::new();
            for nal in nals {
                au.extend([0, 0, 0, 1]);
                au.extend(*nal);
            }
            au.resize(au.len() + 300, tag);
            au
        };
        for (stream_type, sets, picture) in [(0x1Bu8, H264_SETS, H264_P), (0x24, HEVC_SETS, HEVC_TRAIL)] {
            let pmt = |version: u8| {
                let section = pmt_section(1, version, 0x200, &[], &[(stream_type, 0x200, &[])]);
                packetize_sections(0x100, &[&section], version)[0]
            };
            let with_sets: Vec<&[u8]> = sets.iter().copied().chain([picture]).collect();
            let mut state = LiveState::new(None);
            let mut cc = 0;
            let mut ts = pat_packet(&[(1, 0x100)], 0, 0).to_vec();
            ts.extend(pmt(0));
            ts.extend(pes_packets(0x200, 0xE0, &au(&with_sets, 0xA1), 900_000, &mut cc));
            ts.extend(pmt(1));
            for i in 0..3 {
                ts.extend(pes_packets(0x200, 0xE0, &au(&with_sets, 0xB2), 5_000_000 + i * 3_600, &mut cc));
            }
            // Each batch's last picture waits in the demuxer for the next
            // PES start: one without sets.
            ts.extend(pes_packets(0x200, 0xE0, &au(&[picture], 0xB2), 5_010_800, &mut cc));
            state.ingest(&ts);
            assert!(state.snapshot_for_decode(MAX_DECODE_FRAMES).is_none(), "0x{stream_type:02X}: within the wait");

            state.awaiting_anchor = state.awaiting_anchor.map(|since| since - SWITCH_ANCHOR_WAIT);
            let mut ts = Vec::new();
            for i in 1..3 {
                ts.extend(pes_packets(0x200, 0xE0, &au(&[picture], 0xB2), 5_010_800 + i * 3_600, &mut cc));
            }
            state.ingest(&ts);
            assert!(state.snapshot_for_decode(MAX_DECODE_FRAMES).is_none(), "0x{stream_type:02X}: no sets");

            let mut ts = pes_packets(0x200, 0xE0, &au(&with_sets, 0xB2), 5_021_600, &mut cc);
            for i in 1..3 {
                ts.extend(pes_packets(0x200, 0xE0, &au(&[picture], 0xB2), 5_021_600 + i * 3_600, &mut cc));
            }
            state.ingest(&ts);
            let (_headers, packets, _codec) = state.snapshot_for_decode(MAX_DECODE_FRAMES).unwrap();
            let pts: Vec<i64> = packets.iter().map(|p| p.1).collect();
            assert_eq!(pts, [5_021_600, 5_025_200], "0x{stream_type:02X}: from the sets past the limit");
        }
    }

    /// A switch to an input whose video the demuxer yields nothing of (here
    /// audio alone; JPEG 2000 or JPEG XS video alike): the ring, cleared at
    /// the discontinuity, waits for good and every tick skips, so the last
    /// thumbnail, the previous input's, stays up. Once it has stayed up the
    /// freeze window it is flagged `frozen`, its reason in `last_error`,
    /// counted once, and the next picture clears both. It stayed up with no
    /// alarm and no error for as long as that input was on air (edge#212);
    /// before the wait the ring kept the old pictures, and their identical
    /// captures raised `frozen`.
    #[test]
    fn a_thumbnail_a_switch_leaves_up_is_flagged_frozen_after_the_freeze_window() {
        use crate::engine::ts_test_fixtures::{
            packetize_sections, pat_packet, pes_packets, pmt_section, sine_aac_lc_frames,
        };
        let mut idr = vec![0, 0, 0, 1, 0x65];
        idr.resize(300, 0xA1);
        let mut state = LiveState::new(None);
        let mut cc = 0;
        let mut ts = pat_packet(&[(1, 0x100)], 0, 0).to_vec();
        let video = pmt_section(1, 0, 0x200, &[], &[(0x1B, 0x200, &[])]);
        ts.extend(packetize_sections(0x100, &[&video], 0)[0]);
        ts.extend(pes_packets(0x200, 0xE0, &idr, 900_000, &mut cc));
        ts.extend(pes_packets(0x200, 0xE0, &idr, 903_600, &mut cc));
        state.ingest(&ts);
        assert!(state.has_data() && !state.awaits_anchor(), "the old input's pictures");

        // The switch: the new input's PMT names its audio alone.
        let audio = pmt_section(1, 1, 0x201, &[], &[(0x0F, 0x201, &[])]);
        let mut ts = packetize_sections(0x100, &[&audio], 1)[0].to_vec();
        let mut audio_cc = 0;
        for (i, frame) in sine_aac_lc_frames().iter().take(8).enumerate() {
            ts.extend(pes_packets(0x201, 0xC0, frame, 5_000_000 + i as u64 * 1_920, &mut audio_cc));
        }
        state.ingest(&ts);
        assert!(state.awaits_anchor(), "the wait runs");
        assert_eq!(capture_gate(false, state.has_data(), false), CaptureGate::Skip);

        let stats = ThumbnailAccumulator::new();
        stats.store(Bytes::from_static(b"the old input's picture"));
        let captured = std::time::Instant::now();
        let window = Duration::from_secs(FREEZE_WINDOW_SECS);
        let mut flagged = None;
        let mut tick = |up_for: Duration| {
            flag_stale_after_discontinuity(&stats, state.awaits_anchor(), Some(captured), captured + up_for, &mut flagged)
        };
        tick(window - Duration::from_secs(1));
        assert_eq!(stats.current_alarm(), None, "within the freeze window");
        assert_eq!(stats.snapshot().capture_errors, 0);
        tick(window);
        assert_eq!(stats.current_alarm().as_deref(), Some("frozen"), "up for the freeze window");
        assert_eq!(stats.snapshot().last_error.as_deref(), Some(STALE_AFTER_DISCONTINUITY));
        tick(window * 2);
        assert_eq!(stats.current_alarm().as_deref(), Some("frozen"));
        assert_eq!(stats.snapshot().capture_errors, 1, "once a picture left up");

        let timing = resolve_thumbnail_timing(None);
        let (mut last_sample, mut last_frozen) = (Some(captured), false);
        let next = InternalThumbnailResult {
            jpeg: Bytes::from_static(b"the new input's picture"),
            luminance: 100.0,
        };
        process_capture(&stats, &timing, &next, captured + window * 2, &mut last_sample, &mut last_frozen);
        assert_eq!(stats.current_alarm(), None, "the next picture clears the alarm");
        assert_eq!(stats.snapshot().last_error, None, "and the reason");
    }

    /// What the flag leaves alone: a tick that skips with no discontinuity's
    /// wait running, and a generator that has published no thumbnail; and a
    /// black picture's alarm, which is kept, as a black picture's captures
    /// keep it, though the reason is given. A picture captured later is
    /// reported again once it too is left up.
    #[test]
    fn the_stale_thumbnail_flag_keeps_to_a_discontinuitys_wait() {
        let window = Duration::from_secs(FREEZE_WINDOW_SECS);
        let captured = std::time::Instant::now();
        let stats = ThumbnailAccumulator::new();
        let mut flagged = None;
        flag_stale_after_discontinuity(&stats, false, Some(captured), captured + window * 2, &mut flagged);
        flag_stale_after_discontinuity(&stats, true, None, captured + window * 2, &mut flagged);
        assert_eq!(stats.current_alarm(), None);
        assert_eq!(stats.snapshot().capture_errors, 0);

        stats.set_alarm(Some("black".to_string()));
        flag_stale_after_discontinuity(&stats, true, Some(captured), captured + window, &mut flagged);
        assert_eq!(stats.current_alarm().as_deref(), Some("black"), "a black picture stays black");
        assert_eq!(stats.snapshot().last_error.as_deref(), Some(STALE_AFTER_DISCONTINUITY));

        let later = captured + window;
        flag_stale_after_discontinuity(&stats, true, Some(later), later + window, &mut flagged);
        assert_eq!(stats.snapshot().capture_errors, 2, "a later picture left up is reported");
    }

    #[test]
    fn snapshot_anchors_at_latest_keyframe_when_recent() {
        let mut state = LiveState::new(None);
        state.codec = Some(video_codec::VideoCodec::H264);
        // Four frames: idr, non-kf, idr, non-kf — latest IDR is well
        // within the recent-window cap so the anchor lands on it.
        for (i, kind) in [
            (1, AnchorKind::Idr),
            (2, AnchorKind::None),
            (3, AnchorKind::Idr),
            (4, AnchorKind::None),
        ] {
            state.frames.push_back(ThumbnailFrame {
                annex_b: vec![i as u8],
                pts: i,
                anchor: kind,
            });
            state.frames_bytes += 1;
        }
        let (_headers, packets, _codec) = state.snapshot_for_decode(MAX_DECODE_FRAMES).unwrap();
        // Anchor at the second keyframe (index 2) → 2 packets remain.
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].1, 3);
        assert_eq!(packets[1].1, 4);
    }

    #[test]
    fn snapshot_keeps_anchor_but_bounds_send_count_for_long_gop() {
        // Long-GOP source (e.g. MP4 with 10 s GOP): IDR is at index 0
        // of a much longer ring. Anchor stays at the IDR so the decoder
        // has a real random-access point, but the send count is capped
        // at MAX_DECODE_FRAMES so we don't decode the whole GOP.
        let mut state = LiveState::new(None);
        state.codec = Some(video_codec::VideoCodec::H264);
        let total = MAX_DECODE_FRAMES + 50;
        for i in 1..=total {
            state.frames.push_back(ThumbnailFrame {
                annex_b: vec![(i & 0xFF) as u8],
                pts: i as i64,
                anchor: if i == 1 { AnchorKind::Idr } else { AnchorKind::None },
            });
            state.frames_bytes += 1;
        }
        let (_headers, packets, _codec) = state.snapshot_for_decode(MAX_DECODE_FRAMES).unwrap();
        assert_eq!(packets.len(), MAX_DECODE_FRAMES);
        assert_eq!(packets[0].1, 1);
        assert_eq!(packets.last().unwrap().1, MAX_DECODE_FRAMES as i64);
    }

    #[test]
    fn snapshot_prefers_idr_over_paramset_when_both_present() {
        // Broadcast contribution streams that re-emit SPS mid-GOP: the
        // most recent ParamSet AU is mid-GOP and would mis-decode if
        // chosen as anchor. Verify the snapshotter walks back to the
        // most recent IDR instead, even when ParamSet markers exist
        // closer to the live edge.
        let mut state = LiveState::new(None);
        state.codec = Some(video_codec::VideoCodec::H264);
        // Layout: [IDR, ..., ParamSet, ..., ParamSet, ...] with last
        // ParamSet at index 18 and last IDR at index 5.
        let total = 30;
        for i in 0..total {
            let kind = match i {
                5 => AnchorKind::Idr,
                12 | 18 => AnchorKind::ParamSet,
                _ => AnchorKind::None,
            };
            state.frames.push_back(ThumbnailFrame {
                annex_b: vec![(i & 0xFF) as u8],
                pts: i as i64,
                anchor: kind,
            });
            state.frames_bytes += 1;
        }
        let (_headers, packets, _codec) = state.snapshot_for_decode(MAX_DECODE_FRAMES).unwrap();
        // Must anchor at index 5 (the IDR), not at 18 (latest ParamSet).
        assert_eq!(packets[0].1, 5);
    }

    /// An I-frame-only MPEG-2 feed whose encoder repeats the sequence header
    /// on every other picture: the newest I-picture has none, and a fresh
    /// decoder started on it decodes nothing. The anchor is the newest
    /// I-picture that opens with one.
    #[test]
    fn mpeg2_anchors_on_an_i_picture_that_carries_a_sequence_header() {
        let with_seq = [0x00, 0x00, 0x01, 0xB3, 0x2D, 0x00, 0x00, 0x01, 0x00];
        let without = [0x00, 0x00, 0x01, 0x00, 0x00, 0x08];
        assert_eq!(mpeg2_anchor(&with_seq, true), AnchorKind::Idr);
        assert_eq!(mpeg2_anchor(&with_seq, false), AnchorKind::ParamSet);
        assert_eq!(mpeg2_anchor(&without, true), AnchorKind::None);
        assert_eq!(mpeg2_anchor(&without, false), AnchorKind::None);

        let mut state = LiveState::new(None);
        state.codec = Some(video_codec::VideoCodec::Mpeg2);
        for pts in 0..9i64 {
            let es = if pts % 2 == 0 { with_seq.to_vec() } else { without.to_vec() };
            let anchor = mpeg2_anchor(&es, true);
            state.push_frame(es, pts as u64, anchor);
        }
        let (headers, packets, _codec) = state.snapshot_for_decode(MAX_DECODE_FRAMES).unwrap();
        assert!(headers.is_empty(), "nothing to inject for MPEG-2");
        assert_eq!(packets[0].1, 8, "the newest I-picture with a sequence header");
        state.push_frame(without.to_vec(), 9, mpeg2_anchor(&without, true));
        let (_headers, packets, _codec) = state.snapshot_for_decode(MAX_DECODE_FRAMES).unwrap();
        assert_eq!(packets[0].1, 8, "not the newer one without");
        assert_eq!(packets.len(), 2);
    }

    #[test]
    fn snapshot_falls_back_to_paramset_when_no_idr() {
        // Pure open-GOP broadcast (e.g. SBS DVB-T): only ParamSet AUs.
        // Anchor lands on the most recent ParamSet — the only random-
        // access marker the decoder can lock onto.
        let mut state = LiveState::new(None);
        state.codec = Some(video_codec::VideoCodec::H264);
        let total = 100;
        let sps_idx = 20;
        for i in 0..total {
            let kind = if i == sps_idx { AnchorKind::ParamSet } else { AnchorKind::None };
            state.frames.push_back(ThumbnailFrame {
                annex_b: vec![(i & 0xFF) as u8],
                pts: i as i64,
                anchor: kind,
            });
            state.frames_bytes += 1;
        }
        let (_headers, packets, _codec) = state.snapshot_for_decode(MAX_DECODE_FRAMES).unwrap();
        assert_eq!(packets.len(), MAX_DECODE_FRAMES);
        assert_eq!(packets[0].1, sps_idx as i64);
        assert_eq!(packets.last().unwrap().1, (sps_idx + MAX_DECODE_FRAMES - 1) as i64);
    }

    #[test]
    fn snapshot_anchors_at_oldest_when_no_anchor_within_cap() {
        // Stream with no IDR or ParamSet markers ever surfaced. With
        // fewer frames in the ring than `MAX_DECODE_FRAMES`, the
        // fallback anchor is the oldest AU (full retained window).
        let mut state = LiveState::new(None);
        state.codec = Some(video_codec::VideoCodec::H264);
        for i in 1..=3 {
            state.frames.push_back(ThumbnailFrame {
                annex_b: vec![i as u8],
                pts: i as i64,
                anchor: AnchorKind::None,
            });
            state.frames_bytes += 1;
        }
        let (_headers, packets, _codec) = state.snapshot_for_decode(MAX_DECODE_FRAMES).unwrap();
        assert_eq!(packets.len(), 3);
        assert_eq!(packets[0].1, 1);
    }

    #[test]
    fn snapshot_caps_fallback_to_recent_window() {
        // Stream with a long retention but no anchor markers ever
        // surfaced: only the last `MAX_DECODE_FRAMES` AUs are sent.
        let mut state = LiveState::new(None);
        state.codec = Some(video_codec::VideoCodec::H264);
        let total = MAX_DECODE_FRAMES + 50;
        for i in 1..=total {
            state.frames.push_back(ThumbnailFrame {
                annex_b: vec![(i & 0xFF) as u8],
                pts: i as i64,
                anchor: AnchorKind::None,
            });
            state.frames_bytes += 1;
        }
        let (_headers, packets, _codec) = state.snapshot_for_decode(MAX_DECODE_FRAMES).unwrap();
        assert_eq!(packets.len(), MAX_DECODE_FRAMES);
        assert_eq!(packets[0].1, (total - MAX_DECODE_FRAMES + 1) as i64);
        assert_eq!(packets.last().unwrap().1, total as i64);
    }

    #[test]
    fn snapshot_returns_none_when_codec_unknown() {
        let state = LiveState::new(None);
        assert!(state.snapshot_for_decode(MAX_DECODE_FRAMES).is_none());
    }

    #[test]
    fn ring_evicts_oldest_when_byte_budget_exceeded() {
        let mut state = LiveState::new(None);
        state.codec = Some(video_codec::VideoCodec::H264);
        // Push frames totalling > MAX_AU_BUFFER_BYTES via a single
        // oversized synthetic AU — easier than spinning up real ones.
        let big = vec![0u8; MAX_AU_BUFFER_BYTES / 2 + 1];
        state.push_frame(big.clone(), 1, AnchorKind::None);
        state.push_frame(big.clone(), 2, AnchorKind::None);
        state.push_frame(big, 3, AnchorKind::None);
        // Oldest two should have been evicted; only the last remains.
        assert_eq!(state.frames.len(), 1);
        assert_eq!(state.frames[0].pts, 3);
        assert!(state.frames_bytes <= MAX_AU_BUFFER_BYTES);
    }
}
