// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use arc_swap::{ArcSwap, ArcSwapOption};
use dashmap::DashMap;
use tokio::sync::watch;

use super::models::*;
use super::throughput::ThroughputEstimator;

// Note: `Mutex` is still imported for `Tr101290State`, `MediaAnalysisState`,
// and `ThumbnailAccumulator` (non-hot-path, 1/sec snapshot reads).
// `ThroughputEstimator` is now fully lock-free (atomic-based).

/// Per-output atomic counters for a single output leg.
///
/// Tracks `packets_sent`, `bytes_sent`, `packets_dropped`, and
/// `fec_packets_sent` as lock-free [`AtomicU64`] values. The hot
/// data-plane path increments these with `Relaxed` ordering; the
/// stats snapshot path reads them to produce an [`OutputStats`].
pub struct OutputStatsAccumulator {
    pub output_id: String,
    pub output_name: String,
    pub output_type: String,
    pub packets_sent: AtomicU64,
    pub bytes_sent: AtomicU64,
    pub packets_dropped: AtomicU64,
    pub fec_packets_sent: AtomicU64,
    /// Consecutive failed connection attempts on a caller-mode output.
    /// Reset to 0 on every successful connect.
    ///
    /// The output twin of [`PerInputCounters::connect_failures`]. Without it
    /// an output whose peer is gone reports `idle` — the *same* state the
    /// manager substitutes for an output whose flow is simply stopped, which
    /// it renders as "STOPPED". So a dead feed and a deliberately stopped one
    /// were indistinguishable in the UI (issue #100). Crossing
    /// [`crate::srt::connection::CONNECT_FAILED_THRESHOLD`] promotes the state
    /// to `connect_failed`, which the manager already renders red as
    /// "CONNECT FAILED" — the vocabulary exists, the output side just never
    /// spoke it.
    pub connect_failures: AtomicU32,
    throughput: ThroughputEstimator,
    /// Cached SRT stats for primary leg, updated by the SRT output polling task
    /// via a lock-free watch channel. Read via `borrow()`, write via `send()`.
    pub srt_stats_cache: Arc<watch::Sender<Option<SrtLegStats>>>,
    /// Cached SRT stats for redundancy leg, updated by the SRT output polling task
    /// via a lock-free watch channel.
    pub srt_leg2_stats_cache: Arc<watch::Sender<Option<SrtLegStats>>>,
    /// Cached native-libsrt bonding stats (aggregate + per-member) for an
    /// SRT output whose config has a `bonding` block. Lock-free watch
    /// channel, populated by `spawn_srt_group_stats_poller`.
    pub srt_bonding_stats_cache: Arc<watch::Sender<Option<crate::stats::models::SrtBondingStats>>>,
    /// Shared RIST connection-level counters for the primary output leg.
    /// Stored as an `Arc` handle because the `RistSocket` sender task owns
    /// and mutates the counters directly — snapshotting is a cheap atomic
    /// load.
    rist_stats_handle: OnceLock<Arc<rist_transport::RistConnStats>>,
    /// Shared RIST counters for the SMPTE 2022-7 leg 2 output (when redundancy
    /// is configured).
    rist_leg2_stats_handle: OnceLock<Arc<rist_transport::RistConnStats>>,
    /// Shared bond stats handle — aggregate `BondConnStats` plus
    /// per-path `PathStats`. Populated by
    /// `engine::output_bonded::spawn_bonded_output` after the
    /// `BondSocket` is built.
    bond_stats_handle: OnceLock<BondStatsHandle>,
    /// Optional handle to a per-output PCM transcoder's stats counters.
    /// Set once at output startup by `run_st2110_audio_output` (and any other
    /// output that runs a TranscodeStage). Reading is a single atomic load.
    transcode_stats: OnceLock<Arc<crate::engine::audio_transcode::TranscodeStats>>,
    /// Optional handle to the per-output AAC decode counters plus the
    /// descriptors the UI needs to label the stage. Set once at output
    /// startup by outputs that build an `engine::audio_decode::AacDecoder`.
    audio_decode_stats: OnceLock<AudioDecodeStatsHandle>,
    /// Optional handle to the per-output audio encode counters plus the
    /// resolved target codec descriptors. Set once at output startup by
    /// outputs that spawn an `engine::audio_encode::AudioEncoder`.
    audio_encode_stats: OnceLock<AudioEncodeStatsHandle>,
    /// Optional handle to the per-output `TsAudioReplacer` source-PID
    /// counters. Set once at output startup by outputs that build a
    /// `TsAudioReplacer`. Surfaces `source_audio_pid` /
    /// `source_audio_stream_type` on `AudioEncodeStatsSnapshot` so the
    /// manager UI can show "(from PID 0x0101)" on the audio-transcode
    /// badge.
    audio_replacer_stats: OnceLock<Arc<crate::engine::ts_audio_replace::TsAudioReplacerStats>>,
    /// Optional handle to the per-output video encode counters plus the
    /// resolved target codec / geometry descriptors. Set once at output
    /// startup by outputs that build an
    /// `engine::ts_video_replace::TsVideoReplacer`.
    video_encode_stats: OnceLock<VideoEncodeStatsHandle>,
    /// Optional handle to the per-output video decode counters plus the
    /// resolved source codec / geometry descriptors. Set once at output
    /// startup by outputs that drive a `video_engine::VideoDecoder` —
    /// either inside `engine::ts_video_replace::TsVideoReplacer` (true
    /// transcode, paired with [`Self::video_encode_stats`]) or as the
    /// terminal decoder in `engine::output_display` (decode-only).
    video_decode_stats: OnceLock<VideoDecodeStatsHandle>,
    /// Optional handle to the per-output local-display task's counters +
    /// chosen-mode descriptors. Set once at output startup by
    /// `engine::output_display`. Read by the snapshot path to populate
    /// [`crate::stats::models::DisplayStats`].
    display_stats: OnceLock<DisplayStatsHandle>,
    /// Optional handle to the per-output SDI playout worker's counters. Set
    /// once at output startup by `engine::output_sdi`. Read by the snapshot
    /// path to populate [`crate::stats::models::SdiOutputStats`].
    sdi_playout_stats: OnceLock<Arc<SdiPlayoutStats>>,
    /// Optional snapshot-time descriptors used to build
    /// [`crate::stats::models::EgressMediaSummary`]. Set once at output
    /// startup with everything that doesn't change at runtime — the dynamic
    /// passthrough fields are merged in at `FlowStatsAccumulator::snapshot()`.
    egress_static: OnceLock<EgressMediaSummaryStatic>,

    // ── End-to-end latency tracking ──────────────────────────────────
    // Windowed min/avg/max, reset on each snapshot (1s).
    latency_min_us: AtomicU64,
    latency_max_us: AtomicU64,
    latency_sum_us: AtomicU64,
    latency_count: AtomicU64,

    // ── PID-bus Phase 8: per-output PCR accuracy trust metric ────────
    // Fed inline by the output's send task whenever it forwards a
    // PCR-bearing TS packet. Cheap — one Mutex + VecDeque push per PCR
    // (~25/sec typical). Lifetime-cumulative percentiles across a
    // rotating reservoir (last 4096 samples).
    pcr_trust: crate::stats::pcr_trust::PcrTrustSampler,

    // ── Per-output egress A/V mux-interleave metric ─────────────────
    // Fed inline by the output's send task for every 188-byte TS packet.
    // Self-bootstrapping: tracks PAT/PMT inline to discover video/audio
    // PIDs, then measures V−A PTS mux offset. Same reservoir pattern as
    // pcr_trust but signed ms values. NOT lip-sync — see stats::av_skew.
    av_interleave: crate::stats::av_interleave::AvInterleaveSampler,

    // ── Per-output edge-added A/V skew (output-local transcode) ─────
    // Set once by transcode_chain::build_for_output when this output
    // carries its own audio/video re-encode stages. Absent on plain
    // passthrough outputs (flow-level av_skew covers those).
    av_skew: std::sync::OnceLock<std::sync::Arc<crate::stats::av_skew::AvSkewReporter>>,

    // ── Per-output transcode PCR stage (`engine::ts_pcr_remux`) ──────
    // Set once by transcode_chain::build_for_output when this output
    // re-encodes audio and/or video. Absent on plain passthrough outputs.
    transcode_pcr: std::sync::OnceLock<std::sync::Arc<crate::engine::ts_pcr_remux::PcrRemuxStats>>,

    // ── Wire pacing: tier + late-drop counter ────────────────────────
    // The active release-path tier for this output. Set once at output
    // startup by `engine::wire_emit::spawn_wire_emitter`. One of:
    //   "so_txtime" — Linux SO_TXTIME, kernel-paced
    //   "clock_nanosleep_fifo" — userspace SCHED_FIFO + clock_nanosleep
    //   "clock_nanosleep" — userspace SCHED_OTHER (no rt grant)
    //   "unpaced" — no pacing (probe-fail at high rates)
    pub wire_pacing_tier: OnceLock<String>,
    /// The egress pacing mode this output actually runs, resolved at
    /// spawn time. Explicit operator values report the bare mode
    /// ("forward" / "pcr" / "servo"); an unset (auto) field reports
    /// "auto (pcr)" / "auto (forward)" so an operator diagnosing a
    /// post-upgrade latency change can see what auto resolved to —
    /// the resolution depends on whether the flow had a bonded input
    /// at spawn. Only set on UDP/RTP-family outputs (the knob exists
    /// only there).
    pub egress_pacing_effective: OnceLock<String>,
    /// The same resolution, typed: the mode itself, without the
    /// "auto (…)" wrapping. Set together with
    /// [`Self::egress_pacing_effective`] (first wins for both), read by
    /// `engine::av_quality_watch` to tell a forward-paced output from a
    /// re-paced one.
    egress_pacing_mode: OnceLock<crate::config::models::EgressPacingMode>,
    /// EOVERFLOW count from the SO_TXTIME error queue: kernel rejected
    /// the datagram because its target tx time landed in the past.
    /// Incremented from the wire thread on each errqueue drain. This is a
    /// SO_TXTIME-path signal and stays 0 on the default `clock_nanosleep`
    /// release path.
    pub wire_pacing_late: AtomicU64,
    /// Epoch-locked egress: the configured offset in µs, registered once
    /// at output spawn. The presence of this value is what tells the
    /// manager the output is running epoch-locked at all.
    pub epoch_lock_offset_us: OnceLock<u64>,
    /// Operator group label for this epoch-locked output, if set. Purely
    /// a UI grouping aid — nodes align by arithmetic, not by sharing
    /// this string.
    pub epoch_lock_group: OnceLock<String>,
    /// Whether the analytic epoch anchor has been applied at least once.
    /// False while epoch lock is configured but no PCR has arrived yet —
    /// the difference between "warming up" and "silently doing nothing".
    pub epoch_lock_engaged: AtomicBool,
    /// Most recent epoch-lock shortfall in µs: how far the analytic
    /// target had already slipped into the past when it was computed.
    /// Non-zero means this node cannot honour the configured offset, so
    /// it is emitting as fast as it can and running behind its peers.
    pub epoch_lock_deficit_us: AtomicU64,
    /// High-water mark of the above since output start. A deficit that
    /// only spiked at startup reads very differently from one still
    /// happening, and a 1 Hz gauge alone cannot tell those apart.
    pub epoch_lock_deficit_max_us: AtomicU64,
    /// Times the analytic target was truncated by the future-lookahead
    /// ceiling — this node released EARLY relative to the group. The
    /// mirror image of a deficit, and it needs the opposite remedy
    /// (lower the offset / raise the ceiling, not speed the node up), so
    /// it is counted separately rather than folded into one "unhealthy".
    pub epoch_lock_clamped: AtomicU64,
    /// Times a derivation was rejected as implausible — the PCR being
    /// inverted is not on the group's timeline (foreign or free-running
    /// source, mis-latched MPTS program, stale anchor generation).
    pub epoch_lock_implausible: AtomicU64,
    /// True while the plausibility gate has this output OFF the analytic
    /// anchor and back on classic relative pacing. The single most
    /// important bit in this struct: it is the difference between
    /// "aligned" and "quietly pacing itself".
    pub epoch_lock_disengaged: AtomicBool,
    /// Mint observation: the most recent `(source PCR, wall instant at
    /// which this node had that content ready to release)`, published only
    /// while the output is **not yet armed** with a group anchor.
    ///
    /// This is what the manager mints from. It is sampled before the egress
    /// dwell begins — sampling after it (which is where `PcrTrust` samples)
    /// would fold the offset back into the anchor and double-count it.
    /// Once armed the pair stops updating, because a dwelling emitter's
    /// dequeue instant no longer answers "when did this node have it".
    pub epoch_mint_pcr_27mhz: AtomicU64,
    pub epoch_mint_unix_ns: AtomicI64,
    /// Hot-swappable home for this output's epoch-lock group anchor.
    ///
    /// Lives on the stats accumulator because that is already the one
    /// per-output object shared between the control plane (which can find
    /// it by output id through `StatsCollector`) and the wire thread
    /// (which is handed an `Arc` of it at spawn). Adding a second parallel
    /// registry keyed the same way would be pure duplication. The cell is
    /// a seqlock, so the SCHED_FIFO wire thread never blocks on a
    /// manager-side re-mint.
    pub epoch_anchor_cell: Arc<crate::engine::epoch_lock::EpochAnchorCell>,
    /// Generation of the group anchor currently in force. Two members
    /// reporting different generations are misaligned by the difference
    /// between their anchors, which no other field would reveal.
    pub epoch_lock_anchor_generation: AtomicU64,
    /// Datagrams dropped by a **partial `sendmmsg` short-write** (kernel
    /// accepted fewer messages than submitted, e.g. transient ENOBUFS / socket
    /// buffer pressure on the batch send path). Distinct from `wire_pacing_late`
    /// (SO_TXTIME EOVERFLOW) so a socket-backpressure event on the default path
    /// is not misread as a PCR/pacing-lateness alarm. Distinct from
    /// `egress_shed` (residence-cap latency shed) and `packets_dropped`
    /// (broadcast-channel lag, a full send queue, delay-buffer overflow).
    pub wire_short_write: AtomicU64,
    /// CPU index the wire-emit thread is pinned to via
    /// `pthread_setaffinity_np` (operator-configured via
    /// `BILBYCAST_WIRE_EMIT_CPUS`). `-1` means not pinned (the kernel
    /// scheduler may move it across cores). Surfaced on
    /// `OutputStatsSnapshot` so the manager UI can show one row per
    /// pacing thread with its core assignment.
    pub wire_pacing_pinned_cpu: AtomicI32,
    /// Egress de-jitter: count of datagrams **shed** by the residence cap
    /// (compressed / `WirePacingClass::Lossless` outputs only). When the
    /// internal wire queue's oldest datagram has waited longer than the
    /// de-jitter residence cap (default 250 ms — a source-rate-vs-wallclock
    /// mismatch or burst backing the queue up), the emitter drops the stale
    /// backlog and re-anchors, bounding end-to-end latency by construction.
    /// Distinct from `packets_dropped` (broadcast-channel lag, a full send
    /// queue, delay-buffer overflow) and
    /// `wire_pacing_late` (SO_TXTIME kernel EOVERFLOW). The companion
    /// residence value is already surfaced via the `latency.{avg,max}_us`
    /// metric (`record_latency` = `now − recv_time`). See
    /// `engine::wire_emit::DejitterConfig` + `docs/egress-dejitter-design.md`.
    pub egress_shed: AtomicU64,
    /// Handle to the wire-emit thread's live queue-depth gauge (shared
    /// `Arc<AtomicUsize>` with the `WireTxHandle`/`WireTxReceiver`).
    /// Registered once at output startup by `wire_emit::spawn_wire_emitter`.
    /// Read (single atomic load) on snapshot to surface `wire_emit_depth`.
    wire_emit_depth: OnceLock<Arc<std::sync::atomic::AtomicUsize>>,

    // ── Display-output liveness ──────────────────────────────────────
    // Prev-sample tracker over the cumulative `frames_displayed` counter
    // (the display analogue of the byte-delta bitrate estimator that
    // decays network outputs to `idle`). Sampled only from `snapshot()`
    // — never on the render path. Without it a panel frozen mid-run
    // (e.g. an `UpdateFlowAssembly` hot-swap onto a dead slot, which
    // does NOT restart outputs) would report `active` forever off the
    // lifetime counter.
    display_frames_fresh: crate::stats::throughput::CounterFreshness,
    // Same prev-sample tracker over the audio decode stage's cumulative
    // `output_blocks` counter. Catches AUDIO-ONLY death on a display
    // output (video keeps rendering, ALSA goes silent — e.g. the source
    // drops its audio PID, or the demux stops producing audio PES):
    // `audio_underruns` only counts inside a write attempt, so a starved
    // audio task that never reaches `writei` registers nothing at all.
    display_audio_fresh: crate::stats::throughput::CounterFreshness,
}

/// A display output whose `frames_displayed` counter has not advanced for
/// this long reads as `idle` instead of `active` in [`derive_output_state`].
const DISPLAY_FRAMES_STALL_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

/// Registered handle to a per-output decode stage's counters plus the
/// steady-state descriptors the snapshot path needs to build a
/// [`crate::stats::models::DecodeStatsSnapshot`]. `input_codec` is wrapped
/// in `Mutex` so display outputs can update the label as the source codec
/// changes mid-flow (an input switch can flip AAC → MP2 → AC-3) without
/// re-registering the handle.
pub struct AudioDecodeStatsHandle {
    pub stats: Arc<crate::engine::audio_decode::DecodeStats>,
    pub input_codec: std::sync::Mutex<String>,
    pub output_sample_rate_hz: std::sync::atomic::AtomicU32,
    pub output_channels: std::sync::atomic::AtomicU8,
}

impl AudioDecodeStatsHandle {
    pub fn new(
        stats: Arc<crate::engine::audio_decode::DecodeStats>,
        input_codec: impl Into<String>,
        output_sample_rate_hz: u32,
        output_channels: u8,
    ) -> Self {
        Self {
            stats,
            input_codec: std::sync::Mutex::new(input_codec.into()),
            output_sample_rate_hz: std::sync::atomic::AtomicU32::new(output_sample_rate_hz),
            output_channels: std::sync::atomic::AtomicU8::new(output_channels),
        }
    }

    pub fn set_input_codec(&self, codec: impl Into<String>) {
        if let Ok(mut g) = self.input_codec.lock() {
            *g = codec.into();
        }
    }

    pub fn set_output_shape(&self, sample_rate_hz: u32, channels: u8) {
        use std::sync::atomic::Ordering;
        self.output_sample_rate_hz
            .store(sample_rate_hz, Ordering::Relaxed);
        self.output_channels.store(channels, Ordering::Relaxed);
    }

    fn snapshot_input_codec(&self) -> String {
        self.input_codec
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

/// Registered handle to a per-output encode stage's counters plus the
/// resolved target codec / format descriptors. The rate and channel count
/// are atomics: a stage whose output follows the source registers 0 and
/// publishes the format once its first frame resolves it (the TS audio
/// replacer, [`Self::set_target_shape`]).
pub struct AudioEncodeStatsHandle {
    pub stats: Arc<crate::engine::audio_encode::EncodeStats>,
    pub output_codec: String,
    pub target_sample_rate_hz: std::sync::atomic::AtomicU32,
    pub target_channels: std::sync::atomic::AtomicU8,
    pub target_bitrate_kbps: u32,
}

impl AudioEncodeStatsHandle {
    pub fn new(
        stats: Arc<crate::engine::audio_encode::EncodeStats>,
        output_codec: impl Into<String>,
        target_sample_rate_hz: u32,
        target_channels: u8,
        target_bitrate_kbps: u32,
    ) -> Self {
        Self {
            stats,
            output_codec: output_codec.into(),
            target_sample_rate_hz: std::sync::atomic::AtomicU32::new(target_sample_rate_hz),
            target_channels: std::sync::atomic::AtomicU8::new(target_channels),
            target_bitrate_kbps,
        }
    }

    /// The encoder's resolved output format.
    pub fn set_target_shape(&self, sample_rate_hz: u32, channels: u8) {
        use std::sync::atomic::Ordering;
        self.target_sample_rate_hz.store(sample_rate_hz, Ordering::Relaxed);
        self.target_channels.store(channels, Ordering::Relaxed);
    }
}

/// Registered handle to a per-output video encode stage's counters plus the
/// resolved target codec / geometry descriptors. The atomic counters live in
/// `crate::engine::ts_video_replace::VideoEncodeStats`; everything else is
/// fixed at output startup.
pub struct VideoEncodeStatsHandle {
    pub stats: Arc<crate::engine::ts_video_replace::VideoEncodeStats>,
    pub input_codec: String,
    pub output_codec: String,
    pub output_width: u32,
    pub output_height: u32,
    pub output_fps: f32,
    pub output_bitrate_kbps: u32,
    pub encoder_backend: String,
}

/// Registered handle to a per-input/output video decode stage's counters
/// plus the source codec + decoded geometry descriptors. The atomic
/// counters live in [`crate::engine::video_decode_stats::VideoDecodeStats`];
/// the descriptors are wrapped in `Mutex<...>` so the registering task can
/// update them when the source codec / resolution / frame rate changes
/// mid-flow (e.g. an input switch on a Display output).
pub struct VideoDecodeStatsHandle {
    pub stats: Arc<crate::engine::video_decode_stats::VideoDecodeStats>,
    pub input_codec: std::sync::Mutex<String>,
    pub output_width: std::sync::atomic::AtomicU32,
    pub output_height: std::sync::atomic::AtomicU32,
    /// Frame rate stored as IEEE-754 bits via [`AtomicU32`] — same trick
    /// used by `engine::ts_video_replace::VideoEncodeStats` for atomic
    /// reads of a float.
    pub output_fps_bits: std::sync::atomic::AtomicU32,
}

impl VideoDecodeStatsHandle {
    pub fn new(stats: Arc<crate::engine::video_decode_stats::VideoDecodeStats>) -> Self {
        use std::sync::atomic::AtomicU32;
        Self {
            stats,
            input_codec: std::sync::Mutex::new(String::new()),
            output_width: AtomicU32::new(0),
            output_height: AtomicU32::new(0),
            output_fps_bits: AtomicU32::new(0),
        }
    }

    pub fn set_input_codec(&self, codec: impl Into<String>) {
        if let Ok(mut g) = self.input_codec.lock() {
            *g = codec.into();
        }
    }

    pub fn set_geometry(&self, width: u32, height: u32, fps: f32) {
        use std::sync::atomic::Ordering;
        self.output_width.store(width, Ordering::Relaxed);
        self.output_height.store(height, Ordering::Relaxed);
        self.output_fps_bits.store(fps.to_bits(), Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> crate::stats::models::VideoDecodeStatsSnapshot {
        use std::sync::atomic::Ordering;
        let input_codec = self
            .input_codec
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        crate::stats::models::VideoDecodeStatsSnapshot {
            input_frames: self.stats.input_frames.load(Ordering::Relaxed),
            output_frames: self.stats.output_frames.load(Ordering::Relaxed),
            decode_errors: self.stats.decode_errors.load(Ordering::Relaxed),
            input_codec,
            output_width: self.output_width.load(Ordering::Relaxed),
            output_height: self.output_height.load(Ordering::Relaxed),
            output_fps: f32::from_bits(self.output_fps_bits.load(Ordering::Relaxed)),
        }
    }
}

/// Discriminant table for the lock-free `video_codec_label` /
/// `audio_codec_label` atomics on [`DisplayStatsCounters`]. Stored as
/// `u8` so the demux + display tasks (separate threads) can update the
/// label without any locking, and the snapshot path can map it back to
/// the `&'static str` the manager expects without allocation.
#[allow(dead_code)]
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DisplayCodecLabel {
    Unknown = 0,
    /// Audio-only sentinel: output has no `audio_device`, so audio is
    /// permanently silent by configuration (not a missing-codec bug).
    None = 1,
    H264 = 2,
    Hevc = 3,
    Mpeg2Video = 4,
    Aac = 5,
    Mp2 = 6,
    Ac3 = 7,
    Eac3 = 8,
    Opus = 9,
    /// Dolby AC-4. Surfaces on display outputs whose source is AC-4
    /// (ATSC 3.0 / DVB AC-4) so the manager UI labels the codec
    /// correctly. AC-4 has no open-source decoder; the display path
    /// renders video and silences audio (see
    /// [`crate::engine::ts_demux::SYNTHETIC_STREAM_TYPE_AC4`]).
    Ac4 = 10,
}

#[allow(dead_code)]
impl DisplayCodecLabel {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::None,
            2 => Self::H264,
            3 => Self::Hevc,
            4 => Self::Mpeg2Video,
            5 => Self::Aac,
            6 => Self::Mp2,
            7 => Self::Ac3,
            8 => Self::Eac3,
            9 => Self::Opus,
            10 => Self::Ac4,
            _ => Self::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::None => "none",
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Mpeg2Video => "mpeg2",
            Self::Aac => "aac",
            Self::Mp2 => "mp2",
            Self::Ac3 => "ac3",
            Self::Eac3 => "eac3",
            Self::Opus => "opus",
            Self::Ac4 => "ac4",
        }
    }
}

/// Discriminant table for the lock-free `active_decoder_label` atomic on
/// [`DisplayStatsCounters`] — the decoder backend **actually** decoding
/// right now, as opposed to the one the resolver picked at startup.
///
/// The `decoder_kind` string on the [`DisplayStatsHandle`] is set once at
/// output registration and freezes, so it silently lies whenever the live
/// path diverges from the resolved one: the MPEG-2 CPU pin decodes on CPU
/// while the handle still reads `vaapi-zerocopy`, and a runtime HW→CPU
/// demote likewise leaves the HW label frozen. Both misled diagnostics
/// this session and, worse, kept the manager's Resources card showing a
/// HW decoder session that was no longer in use. `engine::output_display`
/// updates this atomic every time it actually opens or demotes a decoder
/// (`open_video_decoder_with_retry`, `force_cpu_fallback`), and the
/// snapshot path prefers it over the frozen handle label whenever it is
/// set — exactly the fix already applied to the panel-mode fields above.
#[allow(dead_code)]
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DisplayDecoderLabel {
    /// No decoder opened yet — snapshot falls back to the handle label.
    Unset = 0,
    /// Software libavcodec: operator-chosen, or the per-source MPEG-2 pin
    /// decoding on CPU while HW stays available for other codecs. Not a
    /// failure — just "CPU is what's running".
    Cpu = 1,
    /// Software libavcodec because HW was wanted but is unavailable: the
    /// startup soft-fallback (host can't do the chosen backend) or a
    /// runtime demotion after HW decode failed mid-flight. Distinct from
    /// `Cpu` so the UI can still explain *why* it isn't on hardware.
    CpuHwUnavailable = 2,
    Nvdec = 3,
    Qsv = 4,
    VaapiZeroCopy = 5,
    RkmppZeroCopy = 6,
}

#[allow(dead_code)]
impl DisplayDecoderLabel {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Cpu,
            2 => Self::CpuHwUnavailable,
            3 => Self::Nvdec,
            4 => Self::Qsv,
            5 => Self::VaapiZeroCopy,
            6 => Self::RkmppZeroCopy,
            _ => Self::Unset,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unset => "unset",
            Self::Cpu => "cpu",
            Self::CpuHwUnavailable => "cpu (hw unavailable)",
            Self::Nvdec => "nvdec",
            Self::Qsv => "qsv",
            Self::VaapiZeroCopy => "vaapi-zerocopy",
            Self::RkmppZeroCopy => "rkmpp-zerocopy",
        }
    }
}

/// Lock-free counters that back [`crate::stats::models::DisplayStats`].
/// Owned by `engine::output_display`; the accumulator stores an `Arc`
/// to it so the snapshot path can sample without locking.
///
/// The constructors are only called under
/// `cfg(all(feature = "display", target_os = "linux"))`; allow dead
/// code so a feature-off `cargo build` on macOS stays clean.
#[allow(dead_code)]
#[derive(Debug, Default)]
pub struct DisplayStatsCounters {
    /// Live panel mode, updated on every auto-match / modeset. The
    /// snapshot path prefers these (when nonzero) over the
    /// `DisplayStatsHandle` strings — the handle is a set-once
    /// `OnceLock`, so its mode fields freeze at the FIRST registration
    /// and silently misreport every later mode change (a 4K→1080p
    /// auto-match kept showing "3840x2160" for the rest of the
    /// session, 2026-06-11).
    pub panel_width: AtomicU64,
    pub panel_height: AtomicU64,
    pub panel_refresh_hz: AtomicU64,
    pub frames_displayed: AtomicU64,
    pub frames_dropped_late: AtomicU64,
    pub frames_repeated: AtomicU64,
    pub audio_underruns: AtomicU64,
    /// `i32` stored in an `AtomicI32`-shaped `AtomicU64` cast — the
    /// snapshot path round-trips it via `to_be_bytes` to preserve the
    /// sign without needing AtomicI32 (which `Arc<...>` can't always
    /// give us across stable Rust versions cleanly). The display task
    /// writes via `store_av_offset_ms`; readers use `load_av_offset_ms`.
    pub av_offset_ms_packed: AtomicU64,

    // ── HW-decode lifecycle (Section 1 of the display playback fix) ──
    /// Cumulative count of `VideoDecoder::send_packet_with_pts` calls
    /// that returned `Err`. Bumped from `feed_video_decoder` for every
    /// rejected access unit. Stays low on a healthy stream — sustained
    /// growth signals the decoder is unhappy with the bitstream or the
    /// HW backend can't actually decode (e.g. QSV opens but every send
    /// returns EINVAL on a brand-new iGPU with stale driver). Drives
    /// the runtime HW→CPU demotion in `force_cpu_fallback`.
    pub send_packet_errors: AtomicU64,
    /// Number of times this display run flipped the active decoder from
    /// a HW backend to CPU mid-flight (open-time fallback in
    /// `open_video_decoder_with_retry`, runtime fallback after
    /// `consecutive_send_errors` cap, or watchdog-triggered fallback in
    /// `display_loop`). Single per-flow open + immediate switch counts
    /// once. Manager UI flags `>0` as "HW degraded to CPU on this output".
    pub decoder_demotions: AtomicU64,
    /// HW decoder reset+reopen cycles on the *same* backend, each one a
    /// wedged session recovered instead of demoted. Distinct from
    /// `decoder_demotions`, which counts only the terminal give-up — a
    /// backend that wedges and recovers indefinitely leaves that at 0
    /// forever, so without this counter a node stalling every 25 s is
    /// indistinguishable from a healthy one on every manager surface.
    pub decoder_resets: AtomicU64,
    /// Decoded frames pulled out of the active decoder since it was
    /// last opened. Reset to 0 by `force_cpu_fallback`. Watchdog reads
    /// this — `0` after `first_send_after_open` + 2.5 s while still on
    /// a HW backend means the decoder accepted packets but never
    /// produced a picture, so we demote.
    pub frames_received_since_open: AtomicU64,

    // ── Reolink + S4 4K diagnostics (Section 5) ──
    /// Times the demux loop detected a > 1 s PTS step and flushed the
    /// decoder. Bumped from the `pts_jump` arms in `demux_decode_loop`.
    /// Steady non-zero growth on Reolink (RTSP camera over SRT-FEC) is
    /// the canonical signal that FEC repair is producing out-of-order
    /// PTS that trip our flush heuristic — the targeted fix is a
    /// hysteresis on the jump detection.
    pub pts_jumps_observed: AtomicU64,
    /// Video access units the demux loop dropped because a decoder
    /// flush (startup, operator switch, broadcast Lagged, pts_jump) was
    /// pending and the AU was not a keyframe. A freshly-flushed decoder
    /// has no reference frames, so pre-IDR slices are guaranteed
    /// `send_packet` rejections — skipping them removes the
    /// AVERROR_INVALIDDATA warn-spam at every mid-GOP join AND the
    /// false HW→CPU demotion a long pre-IDR error run could trip.
    /// Steady growth bounded by one GOP per switch is healthy; sustained
    /// steady-state growth means the flush triggers are firing
    /// spuriously (audit `pts_jumps_observed` / `subscriber_lag_events`).
    pub aus_skipped_awaiting_keyframe: AtomicU64,
    /// Decoded frames whose `frame.pts()` was `None` (decoder didn't
    /// emit a display-order PTS), so the display loop fell back to the
    /// most recent input PTS. Bumped from `drain_video_frames`. Should
    /// stay near zero on B-frame-free sources; growth + degraded
    /// picture points at the B-frame display-PTS commit interacting
    /// badly with the source.
    pub frame_pts_fallbacks: AtomicU64,
    /// Decoded frames dropped because the decoder produced a pixel
    /// format the display path can't blit. Bumped per dropped frame in
    /// `drain_video_frames`. The 1-shot warning event still fires once
    /// (re-armed every 60 s by the periodic gate) but this counter
    /// gives the manager UI a per-second signal.
    pub frames_dropped_unsupported_pixfmt: AtomicU64,
    /// Times the broadcast subscriber returned `Lagged(n)` — bumped
    /// once per Lagged event, not per dropped packet. Sustained growth
    /// indicates the demux+decode child can't keep up with the input
    /// rate (heavy decode, slow scaler, etc.) and the broadcast bus's
    /// 2048-deep ring is overflowing.
    pub subscriber_lag_events: AtomicU64,

    /// Frames the demux+scale child dropped because the bounded
    /// `vtx` mpsc (display-feeder channel, currently 16 slots) was
    /// full when `try_send` ran. **This is the dominant signal that
    /// per-frame blit/present is too slow** — the demux side decoded
    /// the frame fine, the display side just didn't drain it in time.
    /// Distinguishes "decode is slow" (`subscriber_lag_events`) from
    /// "blit is slow" (this counter) from "frame arrived too late to
    /// show" (`frames_dropped_late`).
    pub frames_dropped_mpsc_full: AtomicU64,

    /// Decoded frames the display loop dropped because they were
    /// produced by the demux/decode child *before* the most recent
    /// switch / Lagged / pts_jump (the demux side bumps a shared
    /// `frame_gen` atomic in `flush_decoders_for_switch`; the display
    /// loop reads it on every recv). Distinct from
    /// `frames_dropped_mpsc_full` (queue-back-pressure → drop AT decode
    /// time) and `frames_dropped_late` (drift past audio clock → drop
    /// AT present time). Sustained growth around an operator-driven
    /// switch is healthy — that's the queued pre-switch frames being
    /// shed in microseconds instead of bleeding the previous stream's
    /// last second of decoded video onto the panel; sustained growth
    /// in steady state would indicate spurious flush triggers (audit
    /// the Lagged / pts_jump signals first).
    pub frames_dropped_stale_gen: AtomicU64,

    /// Audio blocks the demux+decode child dropped because the bounded
    /// `atx` mpsc (audio-task channel, `MPSC_AUDIO_DEPTH` slots) was
    /// full when `try_send` ran. Audio counterpart to
    /// `frames_dropped_mpsc_full`. Each silent drop is a hole in the
    /// audio timeline (~21 ms for AAC at 48 kHz, ~24 ms for MP2,
    /// ~32 ms for AC-3) that the `AudioClock` would otherwise advance
    /// over via the per-frame catch-up logic — but the catch-up only
    /// fires past `PTS_GAP_CATCHUP_MS` (50 ms by default), so single-
    /// frame drops accumulate as a slow positive `av_sync_offset_ms`
    /// (video drifting "ahead of" audio because audio_pts lags real
    /// time without ever crossing the catch-up threshold). Surfaced
    /// as a discrete signal so operators can distinguish "decode is
    /// fast and ALSA can't drain" from "audio decode is silently
    /// failing on some PIDs".
    pub audio_dropped_mpsc_full: AtomicU64,

    /// `true` when `KmsDisplay::enable_bars_overlay` succeeded at
    /// display-task startup. Without it the per-frame bars + header
    /// rasterise can never reach the panel: the bars + header live on
    /// a dedicated KMS overlay plane composed at vblank, and a host
    /// whose driver lacks a suitable plane (no atomic, no Overlay /
    /// Cursor plane on the CRTC, ARGB8888 unsupported, etc.) silently
    /// falls through with no overlay. Surfaced so an operator
    /// debugging "bars / overlay don't show up" can tell apart
    /// "rasterise produced nothing" from "compositor never saw
    /// anything to compose".
    pub bars_overlay_enabled: AtomicBool,

    /// Counts every `audio_meter::MeterPublisher::publish` — each one
    /// hands a fresh `Arc<MeterSnapshot>` to the display loop. Reads
    /// at zero mean the meter task is alive but never decoding any
    /// audio (broadcast Lagged, codec-decoder open failure, source
    /// stream type misclassified) — sustained zero with audio playing
    /// through ALSA fingers the meter as the broken side.
    pub meter_publishes: AtomicU64,

    /// Largest single `blit_and_present` duration since startup (µs).
    /// Includes libswscale colour-convert, optional HDR LUT, the
    /// audio-bars overlay, and the `kms.present()` vblank wait. On a
    /// 60 Hz panel a one-vblank flip is ~16 700 µs, so values north of
    /// ~33 000 µs mean we've missed a vblank slot at least once and
    /// are deferring the next iteration's pacing.
    pub blit_us_max: AtomicU64,
    /// Interval between successive page-flips, in microseconds — the only
    /// direct measure of what the panel actually shows. Every other counter
    /// here records a *loss*, and the stutter class in #104 loses nothing:
    /// the frames are all presented, just at irregular times, so none of the
    /// existing stats move. On a 25 fps source driving a 50 Hz panel each
    /// frame must hold exactly two vblanks (40 ms); one holding one or three
    /// is a visible hitch.
    pub present_interval_us_min: AtomicU64,
    pub present_interval_us_max: AtomicU64,
    /// Intervals at least half a vblank (>=10 ms) off the running frame
    /// period — frames that did not hold their expected vblank count.
    ///
    /// **Use this within one run, never to compare two.** Its reference is
    /// `frame_period_ms`, an EMA fed by the same frame-to-frame deltas being
    /// measured, so the threshold moves with the signal. That is not
    /// hypothetical: it scored one identical configuration at 1.4 % and then
    /// 34.6 %, and a fix claim was published off the low reading and
    /// retracted (#104). `present_bucket` exists because of this and is what
    /// any A/B must be read from.
    pub present_interval_outliers: AtomicU64,
    /// Present intervals in **fixed** microsecond buckets. Deliberately not
    /// keyed off `frame_period_ms`: that is an EMA fed by the same
    /// frame-to-frame deltas being measured, so a threshold derived from it
    /// moves with the signal and cannot support comparing one arm against
    /// another — which is how a lead-time experiment produced 1.4 % and 34.6 %
    /// at the same setting. These boundaries are constants, so runs compare.
    /// Bins (us): <10k, 10-20k, 20-30k, 30-38k, 38-42k (on target at 25 fps),
    /// 42-60k, 60-100k, >=100k.
    pub present_bucket: [AtomicU64; 8],
    /// Frames presented immediately because they arrived at or past their
    /// target, leaving no time to sleep. Separates "arrived late" from "slept
    /// but missed vblank" — the outlier count conflates the two, and they
    /// need different fixes.
    pub present_no_sleep: AtomicU64,
    /// Frames whose cadence hold differed from the nominal integer, i.e.
    /// the source/panel crystal difference accumulated past a whole vblank
    /// and was absorbed as one longer or shorter hold (#115). Expected, and
    /// periodic at the beat rate — a *rate* far above that means the two
    /// rates are not what the scheduler was told.
    pub cadence_drift_absorbed: AtomicU64,
    /// Cadence holds cut short because the driver stopped posting vblanks.
    /// Nonzero means frames are being shown for fewer vblanks than the
    /// cadence intended, so the panel is not receiving the pattern the
    /// scheduler computed.
    pub cadence_hold_aborted: AtomicU64,
    /// Times the runaway guard tore the cadence down (#115). Non-zero means
    /// the scheduler was consuming slower than the source and the picture
    /// reverted to wall-clock pacing — the feature did not hold on this host.
    pub cadence_disengaged: AtomicU64,
    /// Disengagements caused by the measured rates no longer matching the
    /// running scheduler (a mode change or a source rate change), as opposed
    /// to the runaway guard tripping. Kept separate because the two mean
    /// opposite things about the host.
    pub cadence_disengaged_stale: AtomicU64,
    /// Source frame period (µs) measured **upstream of the display queue**,
    /// in the decode task, immediately before each frame is offered to the
    /// mpsc (#115).
    ///
    /// The display loop's own `frame_period_ms` EMA is taken *after* the
    /// queue, so it only ever sees frames that survived it. That closed a
    /// positive feedback loop for the vblank cadence: holding too long shed
    /// frames, the survivors showed doubled PTS gaps, the estimate reported a
    /// slower source, and the cadence held longer still (bilby-nuc walked
    /// 2.0 -> 3.96 vblanks/frame and ended shedding 17 frames in 25). Measured
    /// here the estimate is immune, because it is taken before anything can be
    /// dropped.
    ///
    /// Recorded per *presented* frame, so bob-deinterlaced fields count
    /// individually and the value is the presentation rate the cadence needs,
    /// not the decoder's frame rate.
    ///
    /// Single-writer (the decode task); `Relaxed` throughout.
    pub upstream_frame_period_us: AtomicU64,
    /// Previous PTS seen by [`Self::upstream_frame_period_us`]; `0` means
    /// "none yet" (a genuine PTS of 0 merely costs one skipped sample, which
    /// is why this needs no custom `Default`). Decode task only.
    pub upstream_last_pts_90k: AtomicU64,
    /// Time spent in `download_to_sysmem` (µs, running total) and the number
    /// of downloads, so the GPU->CPU copy can be separated from decode itself.
    ///
    /// Exists to answer one question before any work is done to remove the
    /// copy: on a host that cannot scan out the decoder's format, is the copy
    /// actually the cost, or is the decoder simply slower? bilby-nuc's
    /// `decode_us` is 5x bilby-bite's, but an isolated benchmark put the copy
    /// at only ~0.4 ms — which would make the copy a minor term and a GPU-side
    /// format conversion largely pointless. Measure, then decide.
    pub download_us_total: AtomicU64,
    pub download_count: AtomicU64,
    /// Denominator for the above.
    pub present_interval_count: AtomicU64,
    /// Sum of `blit_and_present` durations since startup (µs). Read
    /// against `blit_count` for an average; the manager UI doesn't
    /// reset these mid-run.
    pub blit_us_total: AtomicU64,
    /// Count of `blit_and_present` invocations whose timing fed
    /// `blit_us_total`.
    pub blit_count: AtomicU64,

    /// Largest single decode-AU duration since startup, in µs. Wraps
    /// `send_packet_with_pts` + `drain_video_frames` (the synchronous
    /// libavcodec call plus the loop that pulls every reorder-buffer
    /// frame the AU made available, plus the YUV plane copies that
    /// move data out of the decoder's lifetime). Sustained values
    /// above the source frame period (40 ms at 25 fps) are the
    /// signature of "decode is slower than real-time on this content"
    /// — the failure mode that produces motion-heavy stutter even
    /// when blit and queue depth are healthy.
    pub decode_us_max: AtomicU64,
    /// Sum of decode-AU durations since startup (µs).
    pub decode_us_total: AtomicU64,
    /// Count of decode-AU invocations whose timing fed
    /// `decode_us_total`.
    pub decode_count: AtomicU64,
    /// Source frame period the display thread is currently presenting at,
    /// in µs — its own EMA-smoothed PTS-delta estimate, republished here
    /// once per presented frame. `0` until the first frame lands.
    ///
    /// Written by the display thread, read by the demux+decode child: it
    /// is the frame *budget* against which
    /// `output_display::cpu_decode_has_headroom` judges whether CPU decode
    /// is comfortably keeping up, which in turn decides whether a
    /// hardware re-promotion probe is worth the ~1-2 s of disturbed
    /// picture it costs. Not on the wire — internal to the display path.
    ///
    /// It is the *presented* period, so an interlaced source publishes the
    /// field period (20 ms for 1080i50) rather than the coded-frame
    /// period. That is the stricter of the two readings and only ever
    /// makes the headroom gate probe more readily.
    pub source_frame_period_us: AtomicU64,

    /// Largest single `avcodec_receive_frame` call duration since
    /// startup, in µs — the raw decoder-library frame fetch, diagnostic
    /// companion to `decode_us_max` that excludes our own
    /// post-processing (RKMPP's DRM_PRIME→sysmem transfer below, plane
    /// copies, etc.). Temporary instrumentation added while
    /// investigating RKMPP display-output stutter — isolates "MPP
    /// itself stalled" from "our transfer stalled".
    pub receive_frame_us_max: AtomicU64,
    pub receive_frame_us_total: AtomicU64,
    pub receive_frame_count: AtomicU64,
    /// Largest single RKMPP DRM_PRIME→sysmem `av_hwframe_transfer_data`
    /// call duration since startup, in µs. Only incremented on frames
    /// that actually took the RKMPP transfer path — `receive_frame_*`
    /// above covers every backend, this is RKMPP-only.
    pub rkmpp_transfer_us_max: AtomicU64,
    pub rkmpp_transfer_us_total: AtomicU64,
    pub rkmpp_transfer_count: AtomicU64,

    /// Latest video codec the demuxer surfaced on this output, encoded
    /// as a `DisplayCodecLabel` discriminant. Updated on every received
    /// video frame so a mid-stream input switch (H.264 → HEVC) refreshes
    /// the manager-visible label without re-creating the stats handle.
    /// `0` (Unknown) until the first frame lands.
    pub video_codec_label: AtomicU8,
    /// Latest audio codec the demuxer surfaced on this output (or
    /// `None` when the output has no audio device configured). Same
    /// shape as `video_codec_label`.
    pub audio_codec_label: AtomicU8,
    /// Decoder backend **actually** decoding right now, as a
    /// [`DisplayDecoderLabel`] discriminant. `0` (Unset) until the first
    /// decoder opens, after which `open_video_decoder_with_retry` and
    /// `force_cpu_fallback` keep it current across the MPEG-2 CPU pin and
    /// runtime HW→CPU demotions. The snapshot path prefers it over the
    /// frozen `DisplayStatsHandle::decoder_kind` string whenever it is set.
    pub active_decoder_label: AtomicU8,
}

#[allow(dead_code)]
impl DisplayStatsCounters {
    pub fn store_av_offset_ms(&self, ms: i32) {
        self.av_offset_ms_packed
            .store(ms as i64 as u64, Ordering::Relaxed);
    }
    pub fn load_av_offset_ms(&self) -> i32 {
        self.av_offset_ms_packed.load(Ordering::Relaxed) as i64 as i32
    }
    pub fn set_video_codec_label(&self, label: DisplayCodecLabel) {
        self.video_codec_label.store(label as u8, Ordering::Relaxed);
    }
    pub fn set_audio_codec_label(&self, label: DisplayCodecLabel) {
        self.audio_codec_label.store(label as u8, Ordering::Relaxed);
    }
    pub fn load_video_codec_label(&self) -> DisplayCodecLabel {
        DisplayCodecLabel::from_u8(self.video_codec_label.load(Ordering::Relaxed))
    }
    pub fn load_audio_codec_label(&self) -> DisplayCodecLabel {
        DisplayCodecLabel::from_u8(self.audio_codec_label.load(Ordering::Relaxed))
    }
    pub fn set_active_decoder_label(&self, label: DisplayDecoderLabel) {
        self.active_decoder_label.store(label as u8, Ordering::Relaxed);
    }
    pub fn load_active_decoder_label(&self) -> DisplayDecoderLabel {
        DisplayDecoderLabel::from_u8(self.active_decoder_label.load(Ordering::Relaxed))
    }
}

/// Registered handle to a per-output local-display task's counters plus
/// the steady-state descriptors (chosen mode) the snapshot path needs
/// to populate [`crate::stats::models::DisplayStats`]. Set once at
/// output startup. Codec labels live on `counters` so they can be
/// updated at runtime without re-creating the handle.
pub struct DisplayStatsHandle {
    pub counters: Arc<DisplayStatsCounters>,
    pub current_resolution: String,
    pub current_refresh_hz: u32,
    pub pixel_format: String,
    pub decoder_kind: String,
}

/// Static (set-once-at-output-startup) descriptors used to build the egress
/// media summary in the per-flow snapshot path. Anything that depends on live
/// stats (encode bitrate, decode codec, etc.) is layered in by the snapshot
/// path itself, so this struct only carries values that don't change while
/// the output is running.
#[derive(Debug, Clone, Default)]
pub struct EgressMediaSummaryStatic {
    /// `"ts"`, `"rtp"`, `"audio_302m"`, `"st2110-30"`, `"st2110-31"`,
    /// `"st2110-40"`, `"flv"`, `"hls"`, `"webrtc"`.
    pub transport_mode: Option<String>,
    /// `true` when the output forwards the input video unchanged (no
    /// `video_encode` block, no decode-and-remux).
    pub video_passthrough: bool,
    /// `true` when the output forwards the input audio unchanged (no
    /// `audio_encode`, no `audio_decode`, no PCM `transcode`).
    pub audio_passthrough: bool,
    /// `true` when this output produces no video essence (audio-only outputs).
    pub audio_only: bool,
    /// Configured video-encode target (operator intent, taken from the
    /// `video_encode` block at startup). Surfaced in the egress summary as a
    /// fallback for the codec / resolution / bitrate fields when the live
    /// `VideoEncodeStatsSnapshot` hasn't reported yet — or never reports
    /// because the encoder failed to open (e.g. NVENC on a host with no
    /// NVIDIA driver). The companion `Critical` `Video encoder failed`
    /// event explains the runtime failure mode in that case.
    pub video_target_codec: Option<String>,
    pub video_target_width: Option<u32>,
    pub video_target_height: Option<u32>,
    pub video_target_fps: Option<f32>,
    pub video_target_bitrate_kbps: Option<u32>,
    pub video_target_encoder_backend: Option<String>,
    /// Configured audio-encode target (operator intent, taken from the
    /// `audio_encode` block at startup). Same fallback semantics as the
    /// video target above.
    pub audio_target_codec: Option<String>,
    pub audio_target_sample_rate_hz: Option<u32>,
    pub audio_target_channels: Option<u8>,
    pub audio_target_bitrate_kbps: Option<u32>,
}

impl EgressMediaSummaryStatic {
    /// Populate the `video_target_*` fields from the operator's
    /// `video_encode` config block. Run at output startup so the egress
    /// summary always reflects the configured target — even if the encoder
    /// fails to open at runtime (e.g. NVENC on a host without the NVIDIA
    /// driver), the operator still sees what the output is *meant to do*.
    pub fn with_video_encode_target(
        mut self,
        enc: &crate::config::models::VideoEncodeConfig,
    ) -> Self {
        let target_codec = match enc.codec.as_str() {
            "x264" | "h264_nvenc" | "h264_qsv" | "h264_vaapi" => "h264",
            "x265" | "hevc_nvenc" | "hevc_qsv" | "hevc_vaapi" => "hevc",
            other => other,
        };
        let backend = match enc.codec.as_str() {
            "x264" | "x265" => enc.codec.clone(),
            "h264_nvenc" | "hevc_nvenc" => "nvenc".to_string(),
            "h264_qsv" | "hevc_qsv" => "qsv".to_string(),
            "h264_vaapi" | "hevc_vaapi" => "vaapi".to_string(),
            other => other.to_string(),
        };
        self.video_target_codec = Some(target_codec.to_string());
        self.video_target_width = enc.width;
        self.video_target_height = enc.height;
        self.video_target_fps = match (enc.fps_num, enc.fps_den) {
            (Some(n), Some(d)) if d > 0 => Some(n as f32 / d as f32),
            _ => None,
        };
        self.video_target_bitrate_kbps = enc.bitrate_kbps;
        self.video_target_encoder_backend = Some(backend);
        self
    }

    /// Populate the `audio_target_*` fields from the operator's
    /// `audio_encode` config block. Same intent-vs-runtime contract as the
    /// video helper above.
    pub fn with_audio_encode_target(
        mut self,
        enc: &crate::config::models::AudioEncodeConfig,
    ) -> Self {
        self.audio_target_codec = Some(enc.codec.clone());
        self.audio_target_sample_rate_hz = enc.sample_rate;
        self.audio_target_channels = enc.channels;
        self.audio_target_bitrate_kbps = enc.bitrate_kbps;
        self
    }
}

impl OutputStatsAccumulator {
    /// Create a new accumulator with all counters initialised to zero.
    pub fn new(output_id: String, output_name: String, output_type: String) -> Self {
        Self {
            output_id,
            output_name,
            output_type,
            packets_sent: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            packets_dropped: AtomicU64::new(0),
            fec_packets_sent: AtomicU64::new(0),
            connect_failures: AtomicU32::new(0),
            throughput: ThroughputEstimator::new(),
            srt_stats_cache: Arc::new(watch::channel(None).0),
            srt_leg2_stats_cache: Arc::new(watch::channel(None).0),
            srt_bonding_stats_cache: Arc::new(watch::channel(None).0),
            rist_stats_handle: OnceLock::new(),
            rist_leg2_stats_handle: OnceLock::new(),
            bond_stats_handle: OnceLock::new(),
            transcode_stats: OnceLock::new(),
            audio_decode_stats: OnceLock::new(),
            audio_encode_stats: OnceLock::new(),
            audio_replacer_stats: OnceLock::new(),
            video_encode_stats: OnceLock::new(),
            video_decode_stats: OnceLock::new(),
            display_stats: OnceLock::new(),
            sdi_playout_stats: OnceLock::new(),
            egress_static: OnceLock::new(),
            latency_min_us: AtomicU64::new(u64::MAX),
            latency_max_us: AtomicU64::new(0),
            latency_sum_us: AtomicU64::new(0),
            latency_count: AtomicU64::new(0),
            pcr_trust: crate::stats::pcr_trust::PcrTrustSampler::new(),
            av_interleave: crate::stats::av_interleave::AvInterleaveSampler::new(),
            av_skew: std::sync::OnceLock::new(),
            transcode_pcr: std::sync::OnceLock::new(),
            wire_pacing_tier: OnceLock::new(),
            egress_pacing_effective: OnceLock::new(),
            egress_pacing_mode: OnceLock::new(),
            wire_pacing_late: AtomicU64::new(0),
            epoch_lock_offset_us: OnceLock::new(),
            epoch_lock_group: OnceLock::new(),
            epoch_lock_engaged: AtomicBool::new(false),
            epoch_lock_deficit_us: AtomicU64::new(0),
            epoch_lock_deficit_max_us: AtomicU64::new(0),
            epoch_lock_clamped: AtomicU64::new(0),
            epoch_lock_implausible: AtomicU64::new(0),
            epoch_lock_disengaged: AtomicBool::new(false),
            epoch_lock_anchor_generation: AtomicU64::new(0),
            epoch_anchor_cell: Arc::new(crate::engine::epoch_lock::EpochAnchorCell::new()),
            epoch_mint_pcr_27mhz: AtomicU64::new(0),
            epoch_mint_unix_ns: AtomicI64::new(0),
            wire_short_write: AtomicU64::new(0),
            wire_pacing_pinned_cpu: AtomicI32::new(-1),
            egress_shed: AtomicU64::new(0),
            wire_emit_depth: OnceLock::new(),
            display_frames_fresh: crate::stats::throughput::CounterFreshness::new(),
            display_audio_fresh: crate::stats::throughput::CounterFreshness::new(),
        }
    }

    /// Register epoch-locked egress for this output. Called once at
    /// spawn by `engine::wire_emit`; the registered offset is what makes
    /// epoch lock visible in telemetry at all.
    pub fn set_epoch_lock(&self, offset_us: u64, group: Option<&str>) {
        let _ = self.epoch_lock_offset_us.set(offset_us);
        if let Some(g) = group {
            let _ = self.epoch_lock_group.set(g.to_string());
        }
    }

    /// Record the outcome of one analytic epoch anchor.
    ///
    /// Called from the wire thread once per **PCR-bearing** datagram (not
    /// per datagram — the values only change when an anchor is derived,
    /// and at multi-gigabit the difference is ~950k lock-prefixed RMWs per
    /// second versus ~25-50). Relaxed stores plus conditional max updates:
    /// no allocation, no lock, no syscall.
    ///
    /// `engaged` is driven from the caller rather than latched, so an
    /// output that disengages stops claiming to be aligned. Latching it
    /// would leave a node that lost its source hours ago still reporting
    /// `engaged: true, deficit: 0`.
    /// Publish a mint observation. See the field docs for why this is only
    /// meaningful before the group anchor arrives.
    #[inline]
    pub fn record_epoch_mint_observation(&self, pcr_27mhz: u64, unix_ns: i64) {
        self.epoch_mint_pcr_27mhz.store(pcr_27mhz, Ordering::Relaxed);
        self.epoch_mint_unix_ns.store(unix_ns, Ordering::Relaxed);
    }

    /// Retire the mint observation once the group anchor is in force.
    ///
    /// Called from the wire thread on every PCR-bearing datagram while
    /// armed, so it loads before it stores: the steady state is a single
    /// relaxed load and a not-taken branch, and the pair of stores happens
    /// once per arm rather than ~25-50 times a second.
    #[inline]
    pub fn clear_epoch_mint_observation(&self) {
        if self.epoch_mint_pcr_27mhz.load(Ordering::Relaxed) != 0
            || self.epoch_mint_unix_ns.load(Ordering::Relaxed) != 0
        {
            self.epoch_mint_pcr_27mhz.store(0, Ordering::Relaxed);
            self.epoch_mint_unix_ns.store(0, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_epoch_lock_anchor(
        &self,
        engaged: bool,
        deficit_us: u64,
        clamped: u64,
        implausible: u64,
        disengaged: bool,
        anchor_generation: u32,
    ) {
        self.epoch_lock_engaged.store(engaged, Ordering::Relaxed);
        self.epoch_lock_disengaged
            .store(disengaged, Ordering::Relaxed);
        self.epoch_lock_deficit_us
            .store(deficit_us, Ordering::Relaxed);
        if deficit_us > 0 {
            self.epoch_lock_deficit_max_us
                .fetch_max(deficit_us, Ordering::Relaxed);
        }
        self.epoch_lock_clamped.store(clamped, Ordering::Relaxed);
        self.epoch_lock_implausible
            .store(implausible, Ordering::Relaxed);
        self.epoch_lock_anchor_generation
            .store(anchor_generation as u64, Ordering::Relaxed);
    }

    /// Register the active wire-pacing tier for this output. Called
    /// once at output startup by `engine::wire_emit`. Subsequent calls
    /// are no-ops (first wins).
    pub fn set_wire_pacing_tier(&self, tier: &'static str) {
        let _ = self.wire_pacing_tier.set(tier.to_string());
    }

    /// Register the resolved egress pacing mode for this output.
    /// Called once at output spawn by `engine::flow::start_output`
    /// (UDP/RTP-family only). `auto` is whether the config field was
    /// unset: the label then reads "auto (forward)" / "auto (pcr)", and
    /// the bare mode otherwise — the manager prints it verbatim. Subsequent calls are
    /// no-ops (first wins), for the label and the typed mode alike: the
    /// mode is set only when the label was, so the two never disagree.
    pub fn set_egress_pacing_effective(
        &self,
        mode: crate::config::models::EgressPacingMode,
        auto: bool,
    ) {
        let label = if auto {
            format!("auto ({})", mode.as_str())
        } else {
            mode.as_str().to_string()
        };
        if self.egress_pacing_effective.set(label).is_ok() {
            let _ = self.egress_pacing_mode.set(mode);
        }
    }

    /// The egress pacing mode this output runs, resolved at spawn.
    /// `Some` only on UDP/RTP-family outputs — the only ones whose wire
    /// emitter the knob drives — and only once
    /// [`Self::set_egress_pacing_effective`] has run.
    pub fn egress_pacing_mode(&self) -> Option<crate::config::models::EgressPacingMode> {
        self.egress_pacing_mode.get().copied()
    }

    /// Whether this output re-encodes video: its TS video replacer was
    /// actually built (`transcode_chain::build_for_output` registers its
    /// stats only then). A `video_encode` whose chain failed to build
    /// runs as passthrough and reads `false`. RTMP and WebRTC outputs
    /// set the same handle for their own re-encoders.
    pub fn reencodes_video(&self) -> bool {
        self.video_encode_stats.get().is_some()
    }

    /// Register the wire-emit queue-depth gauge so the snapshot path can
    /// surface live egress buffer occupancy (`wire_emit_depth`). Called
    /// once at output startup by `engine::wire_emit::spawn_wire_emitter`.
    pub fn set_wire_emit_depth_handle(&self, depth: Arc<std::sync::atomic::AtomicUsize>) {
        let _ = self.wire_emit_depth.set(depth);
    }

    /// Record the CPU index the wire-emit thread was pinned to (or
    /// `None` if the operator did not configure pinning, or pinning
    /// failed). Called once at thread spawn by `engine::wire_emit`.
    pub fn set_wire_pacing_pinned_cpu(&self, cpu: Option<u32>) {
        // i32::MAX is unreachable as a real CPU index; use -1 sentinel
        // for "not pinned" so snapshot consumers can distinguish from
        // a real pinning to CPU 0.
        let v = match cpu {
            Some(c) => c as i32,
            None => -1,
        };
        self.wire_pacing_pinned_cpu.store(v, Ordering::Relaxed);
    }

    /// Record one PCR observation at egress. Called inline by the output's
    /// send task for every PCR-bearing TS packet it forwards. `pcr_27mhz`
    /// is reconstructed from the adaptation field; `now_us` is the
    /// monotonic wall clock at forward time.
    ///
    /// PID-bus Phase 8: this is the sampling point for the per-output
    /// PCR accuracy trust metric. See `stats::pcr_trust` for the
    /// reservoir design.
    #[inline]
    pub fn record_pcr_egress(&self, pcr_27mhz: u64, now_us: u64) {
        self.pcr_trust.record(pcr_27mhz, now_us);
    }

    /// Borrow the PCR trust sampler — used by the flow-level snapshot
    /// path to compute `FlowStats.pcr_trust_flow` as a roll-up across
    /// all outputs.
    pub fn pcr_trust_sampler(&self) -> &crate::stats::pcr_trust::PcrTrustSampler {
        &self.pcr_trust
    }

    /// Feed one 188-byte TS packet at egress for A/V mux-interleave
    /// measurement. The sampler internally tracks PAT/PMT to discover
    /// video/audio PIDs, then measures V−A PTS mux offset. Call once per
    /// TS packet in the output's send loop.
    #[inline]
    pub fn observe_av_interleave_packet(&self, pkt: &[u8]) {
        self.av_interleave.observe_packet(pkt);
    }

    /// Borrow the A/V interleave sampler for flow-level rollup / reset.
    pub fn av_interleave_sampler(&self) -> &crate::stats::av_interleave::AvInterleaveSampler {
        &self.av_interleave
    }

    /// Register the output-local edge-added A/V skew reporter (set by
    /// `transcode_chain::build_for_output` when this output re-encodes
    /// audio and/or video). First call wins.
    pub fn set_av_skew_reporter(&self, r: std::sync::Arc<crate::stats::av_skew::AvSkewReporter>) {
        let _ = self.av_skew.set(r);
    }

    /// This output's own edge-added A/V skew (its transcode stages), `None`
    /// when it re-encodes nothing.
    pub fn av_skew_snapshot(&self) -> Option<crate::stats::models::AvSkewStats> {
        self.av_skew.get().map(|r| r.snapshot())
    }

    /// This output's transcode PCR stage counters, when it has one.
    pub fn transcode_pcr_snapshot(&self) -> Option<TranscodePcrStats> {
        self.transcode_pcr.get().map(|s| s.snapshot())
    }

    /// Register this output's transcode PCR stage counters (set by
    /// `transcode_chain::build_for_output`). First call wins.
    pub fn set_transcode_pcr_stats(
        &self,
        s: std::sync::Arc<crate::engine::ts_pcr_remux::PcrRemuxStats>,
    ) {
        let _ = self.transcode_pcr.set(s);
    }

    /// Register the per-output transcoder stats handle. Called once at
    /// output startup. Subsequent calls are no-ops (first wins).
    pub fn set_transcode_stats(&self, stats: Arc<crate::engine::audio_transcode::TranscodeStats>) {
        let _ = self.transcode_stats.set(stats);
    }

    /// Register the primary RIST socket's shared stats handle. Called once
    /// after the `RistSocket` is built for this output. Subsequent calls are
    /// no-ops so a later `set_rist_leg2_stats` never overwrites leg 1.
    pub fn set_rist_stats(&self, stats: Arc<rist_transport::RistConnStats>) {
        let _ = self.rist_stats_handle.set(stats);
    }

    /// Register the SMPTE 2022-7 second-leg RIST socket's stats handle.
    pub fn set_rist_leg2_stats(&self, stats: Arc<rist_transport::RistConnStats>) {
        let _ = self.rist_leg2_stats_handle.set(stats);
    }

    /// Register the bond stats handle for a bonded output. Called
    /// once after the `BondSocket::sender` is built. Subsequent
    /// calls are no-ops (first wins).
    pub fn set_bond_stats(&self, handle: BondStatsHandle) {
        let _ = self.bond_stats_handle.set(handle);
    }

    /// Register the per-output audio decode stats handle. Called once at
    /// output startup by outputs that instantiate an AAC decoder. Subsequent
    /// calls are no-ops (first wins).
    pub fn set_decode_stats(
        &self,
        stats: Arc<crate::engine::audio_decode::DecodeStats>,
        input_codec: impl Into<String>,
        output_sample_rate_hz: u32,
        output_channels: u8,
    ) -> &AudioDecodeStatsHandle {
        let handle = self.audio_decode_stats.get_or_init(|| {
            AudioDecodeStatsHandle::new(
                stats,
                input_codec.into(),
                output_sample_rate_hz,
                output_channels,
            )
        });
        // If the handle was already registered (e.g. a display output
        // re-registering on a codec switch), keep the live counters but
        // refresh the descriptors so the manager UI tracks reality.
        handle.set_output_shape(output_sample_rate_hz, output_channels);
        handle
    }

    /// Borrow the registered audio-decode handle, if any. Used by
    /// long-lived tasks (Display output) that need to update the source
    /// codec / output PCM shape whenever the upstream changes mid-flow.
    pub fn audio_decode_stats_handle(&self) -> Option<&AudioDecodeStatsHandle> {
        self.audio_decode_stats.get()
    }

    /// The registered audio encode stats handle, if any: a stage whose
    /// output format follows the source publishes it here once resolved.
    pub fn audio_encode_stats_handle(&self) -> Option<&AudioEncodeStatsHandle> {
        self.audio_encode_stats.get()
    }

    /// Register the per-output audio encode stats handle. Called once at
    /// output startup by outputs that spawn an [`crate::engine::audio_encode::AudioEncoder`].
    /// Subsequent calls are no-ops (first wins).
    pub fn set_encode_stats(
        &self,
        stats: Arc<crate::engine::audio_encode::EncodeStats>,
        output_codec: impl Into<String>,
        target_sample_rate_hz: u32,
        target_channels: u8,
        target_bitrate_kbps: u32,
    ) {
        let _ = self.audio_encode_stats.set(AudioEncodeStatsHandle::new(
            stats,
            output_codec,
            target_sample_rate_hz,
            target_channels,
            target_bitrate_kbps,
        ));
    }

    /// Register the per-output `TsAudioReplacer` source-PID stats
    /// handle. Surfaces `source_audio_pid` + `source_audio_stream_type`
    /// on the audio_encode snapshot so the manager UI can show
    /// "(from PID 0x0101)" on the audio-transcode badge.
    pub fn set_audio_replacer_stats(
        &self,
        stats: Arc<crate::engine::ts_audio_replace::TsAudioReplacerStats>,
    ) {
        let _ = self.audio_replacer_stats.set(stats);
    }

    /// Register the per-output video encode stats handle. Called once at
    /// output startup by outputs that build a
    /// [`crate::engine::ts_video_replace::TsVideoReplacer`]. Subsequent calls
    /// are no-ops (first wins).
    #[allow(clippy::too_many_arguments)]
    pub fn set_video_encode_stats(
        &self,
        stats: Arc<crate::engine::ts_video_replace::VideoEncodeStats>,
        input_codec: impl Into<String>,
        output_codec: impl Into<String>,
        output_width: u32,
        output_height: u32,
        output_fps: f32,
        output_bitrate_kbps: u32,
        encoder_backend: impl Into<String>,
    ) {
        let _ = self.video_encode_stats.set(VideoEncodeStatsHandle {
            stats,
            input_codec: input_codec.into(),
            output_codec: output_codec.into(),
            output_width,
            output_height,
            output_fps,
            output_bitrate_kbps,
            encoder_backend: encoder_backend.into(),
        });
    }

    /// Register the per-output video decode stats handle. Called once at
    /// output startup by outputs that drive a `video_engine::VideoDecoder` —
    /// either `engine::ts_video_replace::TsVideoReplacer` (true transcode)
    /// or `engine::output_display` (decode-only). Subsequent calls return
    /// the existing handle so the caller can keep updating the source-codec
    /// label and geometry on input switches without re-registering.
    pub fn set_video_decode_stats(
        &self,
        stats: Arc<crate::engine::video_decode_stats::VideoDecodeStats>,
        input_codec: impl Into<String>,
        output_width: u32,
        output_height: u32,
        output_fps: f32,
    ) -> &VideoDecodeStatsHandle {
        let handle = self
            .video_decode_stats
            .get_or_init(|| VideoDecodeStatsHandle::new(stats));
        handle.set_input_codec(input_codec);
        handle.set_geometry(output_width, output_height, output_fps);
        handle
    }

    /// Borrow the registered video decode handle, if any. Used by long-lived
    /// tasks (Display output) that need to update the source-codec / geometry
    /// fields whenever the upstream stream changes mid-flow.
    #[cfg(all(feature = "display", target_os = "linux"))]
    pub fn video_decode_stats_handle(&self) -> Option<&VideoDecodeStatsHandle> {
        self.video_decode_stats.get()
    }

    /// Register the per-output local-display counters + mode descriptors.
    /// Called once at startup by `engine::output_display::run` after
    /// modeset succeeds. Subsequent calls are no-ops (first wins).
    /// Codec labels are read live off `counters` (see
    /// `DisplayStatsCounters::set_{video,audio}_codec_label`) — they are
    /// not snapshotted into the handle.
    #[allow(dead_code)]
    pub fn set_display_stats(
        &self,
        counters: Arc<DisplayStatsCounters>,
        current_resolution: impl Into<String>,
        current_refresh_hz: u32,
        pixel_format: impl Into<String>,
        decoder_kind: impl Into<String>,
    ) {
        // The handle itself is set-once (the counters Arc + static
        // descriptors), but the panel mode changes at runtime
        // (auto-match modesets) — mirror it onto the counters atomics
        // so the snapshot path reports the LIVE mode, not the mode at
        // first registration.
        let resolution = current_resolution.into();
        if let Some((w, h)) = resolution
            .split_once('x')
            .and_then(|(w, h)| Some((w.parse::<u64>().ok()?, h.parse::<u64>().ok()?)))
        {
            counters.panel_width.store(w, Ordering::Relaxed);
            counters.panel_height.store(h, Ordering::Relaxed);
        }
        counters
            .panel_refresh_hz
            .store(current_refresh_hz as u64, Ordering::Relaxed);
        let _ = self.display_stats.set(DisplayStatsHandle {
            counters,
            current_resolution: resolution,
            current_refresh_hz,
            pixel_format: pixel_format.into(),
            decoder_kind: decoder_kind.into(),
        });
    }

    /// Borrow the registered display-stats handle (used by the snapshot
    /// path to populate `OutputStats.display_stats`).
    #[allow(dead_code)]
    pub fn display_stats_handle(&self) -> Option<&DisplayStatsHandle> {
        self.display_stats.get()
    }

    /// Register the SDI playout worker's lock-free counters. Set once at output
    /// startup; the snapshot path reads them into `OutputStats.sdi_stats`.
    #[allow(dead_code)]
    pub fn set_sdi_playout_stats(&self, stats: Arc<SdiPlayoutStats>) {
        let _ = self.sdi_playout_stats.set(stats);
    }

    /// Register the static portion of this output's egress media summary.
    /// Called once at output startup with values that don't change at
    /// runtime; the dynamic codec/format fields are merged in at snapshot
    /// time by [`FlowStatsAccumulator::snapshot`].
    pub fn set_egress_static(&self, descriptor: EgressMediaSummaryStatic) {
        let _ = self.egress_static.set(descriptor);
    }

    /// Borrow the static egress descriptor (used by the per-flow snapshot
    /// path to build [`crate::stats::models::EgressMediaSummary`]).
    pub fn egress_static(&self) -> Option<&EgressMediaSummaryStatic> {
        self.egress_static.get()
    }

    /// Record an end-to-end latency sample. Called on the hot path after
    /// each successful output send. `recv_time_us` is the monotonic receive
    /// time stamped on the packet at the flow's input.
    #[inline]
    pub fn record_latency(&self, recv_time_us: u64) {
        let now = crate::util::time::now_us();
        let latency = now.saturating_sub(recv_time_us);

        // Update min (CAS loop — converges fast, few updates after first packets)
        let mut cur = self.latency_min_us.load(Ordering::Relaxed);
        while latency < cur {
            match self.latency_min_us.compare_exchange_weak(
                cur,
                latency,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }

        // Update max (CAS loop)
        let mut cur = self.latency_max_us.load(Ordering::Relaxed);
        while latency > cur {
            match self.latency_max_us.compare_exchange_weak(
                cur,
                latency,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }

        self.latency_sum_us.fetch_add(latency, Ordering::Relaxed);
        self.latency_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Take a point-in-time snapshot of all atomic counters and return an
    /// [`OutputStats`] value suitable for JSON serialisation.
    pub fn snapshot(&self) -> OutputStats {
        let bytes = self.bytes_sent.load(Ordering::Relaxed);
        let bitrate_bps = self.throughput.sample(bytes);
        let transcode_stats =
            self.transcode_stats
                .get()
                .map(|t| crate::stats::models::TranscodeStatsSnapshot {
                    input_packets: t.input_packets.load(Ordering::Relaxed),
                    output_packets: t.output_packets.load(Ordering::Relaxed),
                    dropped: t.dropped.load(Ordering::Relaxed),
                    format_resets: t.format_resets.load(Ordering::Relaxed),
                    last_latency_us: t.last_latency_us.load(Ordering::Relaxed),
                });
        let audio_decode_stats =
            self.audio_decode_stats
                .get()
                .map(|h| crate::stats::models::DecodeStatsSnapshot {
                    input_frames: h.stats.input_frames.load(Ordering::Relaxed),
                    output_blocks: h.stats.output_blocks.load(Ordering::Relaxed),
                    decode_errors: h.stats.decode_errors.load(Ordering::Relaxed),
                    dropped_uninit: h.stats.dropped_uninit.load(Ordering::Relaxed),
                    input_codec: h.snapshot_input_codec(),
                    output_sample_rate_hz: h.output_sample_rate_hz.load(Ordering::Relaxed),
                    output_channels: h.output_channels.load(Ordering::Relaxed),
                });
        let audio_encode_stats = self.audio_encode_stats.get().map(|h| {
            // Source-PID telemetry comes from the TsAudioReplacer handle
            // when present. Subprocess-AudioEncoder outputs leave these
            // as 0 (no replacer in their data path); the snapshot's
            // serde-skip_serializing_if_zero handlers hide them in JSON
            // so the manager UI just sees `source_pid: undefined`.
            let replacer = self.audio_replacer_stats.get();
            let load = |f: fn(&crate::engine::ts_audio_replace::TsAudioReplacerStats) -> u64| {
                replacer.map_or(0, |s| f(s))
            };
            let (src_pid, src_stream_type) = replacer
                .map(|s| {
                    (
                        s.source_pid.load(Ordering::Relaxed),
                        s.source_stream_type.load(Ordering::Relaxed),
                    )
                })
                .unwrap_or((0, 0));
            crate::stats::models::EncodeStatsSnapshot {
                pcm_frames_submitted: h.stats.pcm_frames_submitted.load(Ordering::Relaxed),
                pcm_frames_dropped: h.stats.pcm_frames_dropped.load(Ordering::Relaxed),
                encoded_frames_out: h.stats.encoded_frames_out.load(Ordering::Relaxed),
                supervisor_restarts: h.stats.supervisor_restarts.load(Ordering::Relaxed),
                output_codec: h.output_codec.clone(),
                target_sample_rate_hz: h.target_sample_rate_hz.load(Ordering::Relaxed),
                target_channels: h.target_channels.load(Ordering::Relaxed),
                target_bitrate_kbps: h.target_bitrate_kbps,
                source_pid: src_pid,
                source_stream_type: src_stream_type,
                pre_pmt_dropped_packets: load(|s| s.pre_pmt_dropped_packets.load(Ordering::Relaxed)),
                timeline_corrections: load(|s| s.timeline_corrections.load(Ordering::Relaxed)),
                silence_inserted_samples: load(|s| s.silence_inserted_samples.load(Ordering::Relaxed)),
                dropped_samples: load(|s| s.dropped_samples.load(Ordering::Relaxed)),
            }
        });
        let video_decode_stats = self.video_decode_stats.get().map(|h| h.snapshot());
        let video_encode_stats = self.video_encode_stats.get().map(|h| {
            // Prefer the actually-opened backend (after Auto-chain
            // demote) over the requested-codec label captured at
            // output start. `None` until the encoder lazy-opens.
            let encoder_backend = h
                .stats
                .resolved_backend
                .label()
                .map(str::to_owned)
                .unwrap_or_else(|| h.encoder_backend.clone());
            crate::stats::models::VideoEncodeStatsSnapshot {
                input_frames: h.stats.input_frames.load(Ordering::Relaxed),
                output_frames: h.stats.output_frames.load(Ordering::Relaxed),
                dropped_frames: h.stats.dropped_frames.load(Ordering::Relaxed),
                input_codec: h.input_codec.clone(),
                output_codec: h.output_codec.clone(),
                output_width: h.output_width,
                output_height: h.output_height,
                output_fps: h.output_fps,
                output_bitrate_kbps: h.output_bitrate_kbps,
                encoder_backend,
                last_latency_us: h.stats.last_latency_us.load(Ordering::Relaxed),
                supervisor_restarts: h.stats.supervisor_restarts.load(Ordering::Relaxed),
                source_pid: h.stats.source_pid.load(Ordering::Relaxed),
                source_stream_type: h.stats.source_stream_type.load(Ordering::Relaxed),
                non_monotonic_frames_dropped: h
                    .stats
                    .non_monotonic_frames_dropped
                    .load(Ordering::Relaxed),
                pre_pmt_dropped_packets: h.stats.pre_pmt_dropped_packets.load(Ordering::Relaxed),
                coded_scan: h.stats.resolved_backend.coded_scan().map(str::to_owned),
            }
        });
        // Audio-only stall on a display output: the decode stage delivered
        // blocks at some point, then the counter froze for the stall
        // window. The `> 0` guard keeps a legitimately video-only source
        // from reading as stalled (it never had audio to lose).
        let display_audio_blocks = audio_decode_stats
            .as_ref()
            .map(|a| a.output_blocks)
            .unwrap_or(0);
        let display_audio_stalled = display_audio_blocks > 0
            && !self
                .display_audio_fresh
                .advanced_within(display_audio_blocks, DISPLAY_FRAMES_STALL_WINDOW);
        let display_stats = self
            .display_stats
            .get()
            .map(|h| crate::stats::models::DisplayStats {
                frames_displayed: h.counters.frames_displayed.load(Ordering::Relaxed),
                frames_dropped_late: h.counters.frames_dropped_late.load(Ordering::Relaxed),
                frames_repeated: h.counters.frames_repeated.load(Ordering::Relaxed),
                audio_underruns: h.counters.audio_underruns.load(Ordering::Relaxed),
                audio_stalled: display_audio_stalled,
                av_sync_offset_ms: h.counters.load_av_offset_ms(),
                current_resolution: {
                    let w = h.counters.panel_width.load(Ordering::Relaxed);
                    let ph = h.counters.panel_height.load(Ordering::Relaxed);
                    if w > 0 && ph > 0 {
                        format!("{w}x{ph}")
                    } else {
                        h.current_resolution.clone()
                    }
                },
                current_refresh_hz: {
                    let hz = h.counters.panel_refresh_hz.load(Ordering::Relaxed);
                    if hz > 0 {
                        hz as u32
                    } else {
                        h.current_refresh_hz
                    }
                },
                pixel_format: h.pixel_format.clone(),
                // Prefer the live `active_decoder_label` atomic — kept
                // current across the MPEG-2 CPU pin and runtime demotes —
                // over the frozen handle string, which only reflects the
                // decoder the resolver picked at startup. Falls back to
                // the handle label before the first decoder opens (Unset).
                decoder_kind: match h.counters.load_active_decoder_label() {
                    crate::stats::collector::DisplayDecoderLabel::Unset => {
                        h.decoder_kind.clone()
                    }
                    live => live.as_str().to_string(),
                },
                video_codec: h.counters.load_video_codec_label().as_str().to_string(),
                audio_codec: h.counters.load_audio_codec_label().as_str().to_string(),
                send_packet_errors: h.counters.send_packet_errors.load(Ordering::Relaxed),
                decoder_demotions: h.counters.decoder_demotions.load(Ordering::Relaxed),
                decoder_resets: h.counters.decoder_resets.load(Ordering::Relaxed),
                frames_received_since_open: h
                    .counters
                    .frames_received_since_open
                    .load(Ordering::Relaxed),
                pts_jumps_observed: h.counters.pts_jumps_observed.load(Ordering::Relaxed),
                aus_skipped_awaiting_keyframe: h
                    .counters
                    .aus_skipped_awaiting_keyframe
                    .load(Ordering::Relaxed),
                frame_pts_fallbacks: h.counters.frame_pts_fallbacks.load(Ordering::Relaxed),
                frames_dropped_unsupported_pixfmt: h
                    .counters
                    .frames_dropped_unsupported_pixfmt
                    .load(Ordering::Relaxed),
                subscriber_lag_events: h.counters.subscriber_lag_events.load(Ordering::Relaxed),
                frames_dropped_mpsc_full: h
                    .counters
                    .frames_dropped_mpsc_full
                    .load(Ordering::Relaxed),
                frames_dropped_stale_gen: h
                    .counters
                    .frames_dropped_stale_gen
                    .load(Ordering::Relaxed),
                audio_dropped_mpsc_full: h.counters.audio_dropped_mpsc_full.load(Ordering::Relaxed),
                bars_overlay_enabled: h.counters.bars_overlay_enabled.load(Ordering::Relaxed),
                meter_publishes: h.counters.meter_publishes.load(Ordering::Relaxed),
                blit_us_max: h.counters.blit_us_max.load(Ordering::Relaxed),
                present_interval_us_min: h
                    .counters
                    .present_interval_us_min
                    .load(Ordering::Relaxed),
                present_interval_us_max: h
                    .counters
                    .present_interval_us_max
                    .load(Ordering::Relaxed),
                present_interval_outliers: h
                    .counters
                    .present_interval_outliers
                    .load(Ordering::Relaxed),
                present_bucket: std::array::from_fn(|i| {
                    h.counters.present_bucket[i].load(Ordering::Relaxed)
                }),
                present_no_sleep: h.counters.present_no_sleep.load(Ordering::Relaxed),
                cadence_drift_absorbed: h
                    .counters
                    .cadence_drift_absorbed
                    .load(Ordering::Relaxed),
                cadence_hold_aborted: h.counters.cadence_hold_aborted.load(Ordering::Relaxed),
                cadence_disengaged: h.counters.cadence_disengaged.load(Ordering::Relaxed),
                cadence_disengaged_stale: h
                    .counters
                    .cadence_disengaged_stale
                    .load(Ordering::Relaxed),
                upstream_frame_period_us: h
                    .counters
                    .upstream_frame_period_us
                    .load(Ordering::Relaxed),
                download_us_avg: {
                    let n = h.counters.download_count.load(Ordering::Relaxed);
                    if n == 0 {
                        0
                    } else {
                        h.counters.download_us_total.load(Ordering::Relaxed) / n
                    }
                },
                download_count: h.counters.download_count.load(Ordering::Relaxed),
                present_interval_count: h
                    .counters
                    .present_interval_count
                    .load(Ordering::Relaxed),
                blit_us_avg: {
                    let total = h.counters.blit_us_total.load(Ordering::Relaxed);
                    let count = h.counters.blit_count.load(Ordering::Relaxed);
                    if count == 0 { 0 } else { total / count }
                },
                decode_us_max: h.counters.decode_us_max.load(Ordering::Relaxed),
                decode_us_avg: {
                    let total = h.counters.decode_us_total.load(Ordering::Relaxed);
                    let count = h.counters.decode_count.load(Ordering::Relaxed);
                    if count == 0 { 0 } else { total / count }
                },
                receive_frame_us_max: h.counters.receive_frame_us_max.load(Ordering::Relaxed),
                receive_frame_us_avg: {
                    let total = h.counters.receive_frame_us_total.load(Ordering::Relaxed);
                    let count = h.counters.receive_frame_count.load(Ordering::Relaxed);
                    if count == 0 { 0 } else { total / count }
                },
                rkmpp_transfer_us_max: h.counters.rkmpp_transfer_us_max.load(Ordering::Relaxed),
                rkmpp_transfer_us_avg: {
                    let total = h.counters.rkmpp_transfer_us_total.load(Ordering::Relaxed);
                    let count = h.counters.rkmpp_transfer_count.load(Ordering::Relaxed);
                    if count == 0 { 0 } else { total / count }
                },
            });

        // Swap latency window and compute min/avg/max.
        let lat_count = self.latency_count.swap(0, Ordering::Relaxed);
        let latency = if lat_count > 0 {
            let lat_min = self.latency_min_us.swap(u64::MAX, Ordering::Relaxed);
            let lat_max = self.latency_max_us.swap(0, Ordering::Relaxed);
            let lat_sum = self.latency_sum_us.swap(0, Ordering::Relaxed);
            Some(OutputLatencyStats {
                min_us: lat_min,
                avg_us: lat_sum / lat_count,
                max_us: lat_max,
                latency_frames: None, // injected by FlowStatsAccumulator::snapshot()
            })
        } else {
            // Reset min even if no samples (keeps it primed for the next window).
            self.latency_min_us.store(u64::MAX, Ordering::Relaxed);
            None
        };

        let packets_sent = self.packets_sent.load(Ordering::Relaxed);
        let packets_dropped = self.packets_dropped.load(Ordering::Relaxed);
        let display_frames_displayed = display_stats
            .as_ref()
            .map(|d| d.frames_displayed)
            .unwrap_or(0);
        // Frames flipped recently — the display "bitrate". The `> 0` guard
        // keeps the tracker's startup window (last_advance = construction
        // time) from reading a never-displayed output as fresh.
        let display_frames_advancing = display_frames_displayed > 0
            && self
                .display_frames_fresh
                .advanced_within(display_frames_displayed, DISPLAY_FRAMES_STALL_WINDOW);

        OutputStats {
            output_id: self.output_id.clone(),
            output_name: self.output_name.clone(),
            output_type: self.output_type.clone(),
            state: derive_output_state(
                bitrate_bps,
                packets_sent,
                packets_dropped,
                display_frames_displayed,
                display_frames_advancing,
                self.connect_failures.load(Ordering::Relaxed)
                    >= crate::srt::connection::CONNECT_FAILED_THRESHOLD,
            ),
            mode: None,
            remote_addr: None,
            dest_addr: None,
            dest_url: None,
            ingest_url: None,
            whip_url: None,
            local_addr: None,
            program_number: None,
            packets_sent,
            bytes_sent: bytes,
            bitrate_bps,
            packets_dropped,
            fec_packets_sent: self.fec_packets_sent.load(Ordering::Relaxed),
            srt_stats: self.srt_stats_cache.borrow().clone(),
            srt_leg2_stats: self.srt_leg2_stats_cache.borrow().clone(),
            srt_bonding_stats: self.srt_bonding_stats_cache.borrow().clone(),
            rist_stats: self
                .rist_stats_handle
                .get()
                .map(|h| rist_conn_to_leg_stats(h.as_ref(), packets_sent > 0)),
            rist_leg2_stats: self
                .rist_leg2_stats_handle
                .get()
                .map(|h| rist_conn_to_leg_stats(h.as_ref(), packets_sent > 0)),
            bond_stats: self.bond_stats_handle.get().map(bond_handle_to_leg_stats),
            transcode_stats,
            audio_decode_stats,
            audio_encode_stats,
            video_encode_stats,
            video_decode_stats,
            latency,
            // Filled in by `FlowStatsAccumulator::snapshot()` so it can merge
            // the flow's input MediaAnalysis with this output's per-stage
            // stats. Leaving as None here keeps the per-output snapshot
            // self-contained.
            egress_summary: None,
            pcr_trust: self.pcr_trust.snapshot(),
            av_interleave: self.av_interleave.snapshot(),
            av_skew: self.av_skew.get().map(|r| r.snapshot()),
            transcode_pcr: self.transcode_pcr.get().map(|s| s.snapshot()),
            display_stats,
            sdi_stats: self.sdi_playout_stats.get().map(|h| h.snapshot()),
            wire_pacing_tier: self.wire_pacing_tier.get().cloned(),
            egress_pacing_effective: self.egress_pacing_effective.get().cloned(),
            wire_pacing_late: self.wire_pacing_late.load(Ordering::Relaxed),
            epoch_lock: self.epoch_lock_offset_us.get().map(|off| EpochLockStats {
                group_label: self.epoch_lock_group.get().cloned(),
                egress_offset_us: *off,
                engaged: self.epoch_lock_engaged.load(Ordering::Relaxed),
                deficit_us: self.epoch_lock_deficit_us.load(Ordering::Relaxed),
                deficit_max_us: self.epoch_lock_deficit_max_us.load(Ordering::Relaxed),
                clamped: self.epoch_lock_clamped.load(Ordering::Relaxed),
                implausible: self.epoch_lock_implausible.load(Ordering::Relaxed),
                disengaged: self.epoch_lock_disengaged.load(Ordering::Relaxed),
                anchor_generation: self
                    .epoch_lock_anchor_generation
                    .load(Ordering::Relaxed) as u32,
                mint_pcr_27mhz: self.epoch_mint_pcr_27mhz.load(Ordering::Relaxed),
                mint_unix_ns: self.epoch_mint_unix_ns.load(Ordering::Relaxed),
            }),
            wire_short_write: self.wire_short_write.load(Ordering::Relaxed),
            wire_pacing_pinned_cpu: {
                let v = self.wire_pacing_pinned_cpu.load(Ordering::Relaxed);
                if v < 0 { None } else { Some(v as u32) }
            },
            egress_shed: self.egress_shed.load(Ordering::Relaxed),
            wire_emit_depth: self
                .wire_emit_depth
                .get()
                .map(|d| d.load(Ordering::Relaxed) as u64),
        }
    }
}

// ── TR-101290 Accumulator ──────────────────────────────────────────────────

/// Internal per-PID PCR tracking state.
pub struct PcrState {
    /// Last PCR value in 27 MHz ticks.
    pub last_pcr_value: u64,
    /// The last PCR unwrapped: the first PCR of the window plus every step
    /// since, so the regression's line runs on across the wrap (2^33 × 300
    /// ticks, every 26.5 h) and across a forward step under 500 ms, instead
    /// of fitting a value that fell back by the whole modulus.
    pub ext_pcr: u64,
    /// Wall-clock time when the last PCR was received.
    pub last_pcr_wall_time: Instant,
    /// Sliding window of (unwrapped pcr_27mhz, wall_us_since_anchor) samples for the
    /// regression-based PCR accuracy check. The first sample's wall time is
    /// the anchor (stored as the first element with wall_us_since_anchor=0).
    /// Capped at PCR_HISTORY_LEN entries; oldest sample is dropped on insert.
    pub history: std::collections::VecDeque<(u64, u64)>,
    /// Anchor wall-time for the regression window. All wall_us values in
    /// `history` are deltas relative to this anchor (avoids u64 overflow on
    /// long-running streams when squaring wall_us during regression).
    pub history_anchor: Instant,
}

/// Internal mutable state for stateful TR-101290 checks.
///
/// Only accessed by the single analyzer task (writes) and the 1/sec
/// snapshot path (brief read lock). Contention is negligible.
pub struct Tr101290State {
    /// Per-PID last continuity counter value.
    pub cc_tracker: HashMap<u16, u8>,
    /// Last time PID 0x0000 (PAT) was seen.
    pub last_pat_time: Option<Instant>,
    /// Whether we have ever received a PAT (to avoid false alarms on startup).
    pub pat_seen: bool,
    /// PMT PIDs discovered from PAT, mapped to their last-seen time.
    pub pmt_pids: HashMap<u16, Option<Instant>>,
    /// A/V elementary stream PIDs discovered from PMT, mapped to their
    /// last-seen time. Used for PID error detection (P1): ES PIDs that
    /// stop appearing within `PAT_PMT_TIMEOUT`. Data-only stream types
    /// (DSM-CC carousels, private sections) are excluded — they live in
    /// `pmt_referenced_data_pids` so they don't fire false-positive
    /// pid_errors / pts_errors but still count as PMT-referenced for
    /// the unreferenced-PID check.
    pub es_pids: HashMap<u16, Option<Instant>>,
    /// Data-only PIDs referenced by a PMT (DSM-CC carousels, private
    /// sections — see `engine::tr101290::is_data_only_stream_type`).
    /// Tracked separately from `es_pids` so they don't fire false-positive
    /// `pid_error` / `pts_error` alarms designed for A/V QoS, but still
    /// excused from the unreferenced-PID check (they ARE in the PMT;
    /// TR 101 290 just doesn't apply A/V timeout semantics to them).
    pub pmt_referenced_data_pids: std::collections::HashSet<u16>,
    /// Per-PID PCR tracking for discontinuity and accuracy checks.
    pub pcr_tracker: HashMap<u16, PcrState>,
    /// Whether the stream is currently in sync.
    pub in_sync: bool,
    /// Consecutive TS packets with correct sync byte.
    pub sync_consecutive_good: u32,
    /// Consecutive TS packets with incorrect sync byte.
    pub sync_consecutive_bad: u32,
    // ── IAT / PDV tracking (RP 2129 U2, M2, M3) ──
    /// Last RTP packet receive time in microseconds.
    pub last_recv_time_us: Option<u64>,
    /// Last RTP timestamp for jitter calculation.
    pub last_rtp_timestamp: Option<u32>,
    /// RFC 3550 jitter estimator (in timestamp units, scaled to microseconds).
    pub jitter_us: f64,
    /// IAT running stats for the current window.
    pub iat_min_us: f64,
    pub iat_max_us: f64,
    pub iat_sum_us: f64,
    pub iat_count: u64,
    // ── VSF TR-07 detection ──
    /// Whether JPEG XS (stream type 0x61) has been detected in any PMT.
    pub jpeg_xs_detected: bool,
    /// PID of the JPEG XS elementary stream, if detected.
    pub jpeg_xs_pid: Option<u16>,
    // ── TR 101 290 P2-extended / P3 SI-table tracking ──
    // The "ever observed" trick mirrors `pat_seen` so a contribution feed
    // missing optional SI tables doesn't paint the dashboard amber. Once
    // the table is seen, repetition timeouts start counting.
    pub cat_seen: bool,
    pub last_cat_time: Option<Instant>,
    pub sdt_seen: bool,
    pub last_sdt_time: Option<Instant>,
    pub nit_seen: bool,
    pub last_nit_time: Option<Instant>,
    pub eit_seen: bool,
    pub last_eit_time: Option<Instant>,
    pub tdt_seen: bool,
    pub last_tdt_time: Option<Instant>,
    pub rst_seen: bool,
    pub last_rst_time: Option<Instant>,
    /// PIDs that were seen on the wire but do not appear in any PMT, the
    /// PAT, the NIT slot, or the reserved 0x1FFF null. Population is
    /// lazy — once a PID is observed and not classified, it lands here.
    pub unreferenced_pids: HashMap<u16, ()>,
    /// Last PTS observed per PES PID and the wallclock at observation.
    /// Used for `pts_error` (no PTS within 700 ms when video/audio carry
    /// PES with a PTS field).
    pub pts_tracker: HashMap<u16, (u64, Instant)>,
    /// Last PCR observation wallclock per PCR-bearing PID. Splitting
    /// repetition (no PCR within 100 ms) from discontinuity (PCR jump
    /// > 100 ms or backwards) — both used to live in
    /// `pcr_discontinuity_errors`. Repetition reads via this map; the
    /// existing `pcr_tracker` keeps the value-vs-wall comparison.
    pub pcr_repetition_tracker: HashMap<u16, Instant>,
    /// Latch of PMT PIDs that have already been counted as timed-out so the
    /// 500 ms sweep doesn't re-fire one error per PID per tick forever
    /// (legacy bug — `pmt_errors` accumulated ~2 errors/sec/orphan).
    /// Cleared when the PID is seen on the wire again or removed from PAT.
    pub pmt_errored: std::collections::HashSet<u16>,
    /// Same latch but for ES PIDs. See `pmt_errored`.
    pub es_errored: std::collections::HashSet<u16>,
    /// Per-ES-PID continuous-media flag from the PMT (stream_type +
    /// descriptor classification — 0x06 counts only when descriptor-tagged
    /// as DVB audio). Only continuous PIDs feed the persistent
    /// `missing_continuous_pids` gauge: sparse essences (teletext,
    /// subtitles, SCTE-35) latch `es_errored` for the one-shot counter but
    /// must never hold flow health in Error. Pruned in lockstep with
    /// `es_pids`.
    pub es_pid_continuous: HashMap<u16, bool>,
    /// Latch for `pcr_repetition_errors` — same one-fire-per-stall semantic.
    pub pcr_repetition_errored: std::collections::HashSet<u16>,
    /// Latch for `pts_errors` — same one-fire-per-stall semantic.
    pub pts_errored: std::collections::HashSet<u16>,
    /// First time the PAT was observed. Used as the anchor for the
    /// startup-grace window: PMT/ES `None`-state entries don't count as
    /// errors until at least PAT_PMT_TIMEOUT × 2 has elapsed since the
    /// PAT first arrived, so a freshly-discovered PMT entry isn't tagged
    /// just because it hasn't shown up yet.
    pub first_pat_time: Option<Instant>,
}

impl Default for Tr101290State {
    fn default() -> Self {
        Self {
            cc_tracker: HashMap::new(),
            last_pat_time: None,
            pat_seen: false,
            pmt_pids: HashMap::new(),
            es_pids: HashMap::new(),
            pmt_referenced_data_pids: std::collections::HashSet::new(),
            pcr_tracker: HashMap::new(),
            in_sync: true,
            sync_consecutive_good: 0,
            sync_consecutive_bad: 0,
            last_recv_time_us: None,
            last_rtp_timestamp: None,
            jitter_us: 0.0,
            iat_min_us: f64::MAX,
            iat_max_us: 0.0,
            iat_sum_us: 0.0,
            iat_count: 0,
            jpeg_xs_detected: false,
            jpeg_xs_pid: None,
            cat_seen: false,
            last_cat_time: None,
            sdt_seen: false,
            last_sdt_time: None,
            nit_seen: false,
            last_nit_time: None,
            eit_seen: false,
            last_eit_time: None,
            tdt_seen: false,
            last_tdt_time: None,
            rst_seen: false,
            last_rst_time: None,
            unreferenced_pids: HashMap::new(),
            pts_tracker: HashMap::new(),
            pcr_repetition_tracker: HashMap::new(),
            pmt_errored: std::collections::HashSet::new(),
            es_errored: std::collections::HashSet::new(),
            pcr_repetition_errored: std::collections::HashSet::new(),
            pts_errored: std::collections::HashSet::new(),
            first_pat_time: None,
            es_pid_continuous: HashMap::new(),
        }
    }
}

/// Lock-free TR-101290 statistics accumulator.
///
/// Atomic counters are incremented by the analyzer task with `Relaxed`
/// ordering. The `state` mutex holds per-PID tracking data and is only
/// contended between the analyzer task and the rare 1/sec snapshot.
pub struct Tr101290Accumulator {
    // ── Cumulative counters (monotonically increasing, lifetime of the flow) ──
    // Informational
    pub ts_packets_analyzed: AtomicU64,
    pub pat_count: AtomicU64,
    pub pmt_count: AtomicU64,
    // Priority 1
    pub sync_loss_count: AtomicU64,
    pub sync_byte_errors: AtomicU64,
    pub cc_errors: AtomicU64,
    pub pat_errors: AtomicU64,
    pub pmt_errors: AtomicU64,
    pub pid_errors: AtomicU64,
    // Priority 2
    pub tei_errors: AtomicU64,
    pub crc_errors: AtomicU64,
    pub pcr_discontinuity_errors: AtomicU64,
    pub pcr_accuracy_errors: AtomicU64,
    // Priority 2 extended (TR 101 290 §5.2 — PTS / CAT / PCR repetition split)
    pub pts_errors: AtomicU64,
    pub cat_errors: AtomicU64,
    pub pcr_repetition_errors: AtomicU64,
    // Priority 3 (TR 101 290 §5.3 — application-specific)
    pub nit_errors: AtomicU64,
    pub si_repetition_errors: AtomicU64,
    pub unreferenced_pid_errors: AtomicU64,
    pub sdt_errors: AtomicU64,
    pub eit_errors: AtomicU64,
    pub rst_errors: AtomicU64,
    pub tdt_errors: AtomicU64,

    // ── Windowed counters (reset each snapshot, "errors since last report") ──
    pub window_cc_errors: AtomicU64,
    pub window_pat_errors: AtomicU64,
    pub window_pmt_errors: AtomicU64,
    pub window_pid_errors: AtomicU64,
    pub window_tei_errors: AtomicU64,
    pub window_crc_errors: AtomicU64,
    pub window_pcr_discontinuity_errors: AtomicU64,
    pub window_pcr_accuracy_errors: AtomicU64,
    pub window_pts_errors: AtomicU64,
    pub window_cat_errors: AtomicU64,
    pub window_pcr_repetition_errors: AtomicU64,
    pub window_nit_errors: AtomicU64,
    pub window_si_repetition_errors: AtomicU64,
    pub window_unreferenced_pid_errors: AtomicU64,
    pub window_sdt_errors: AtomicU64,
    pub window_eit_errors: AtomicU64,
    pub window_rst_errors: AtomicU64,
    pub window_tdt_errors: AtomicU64,

    // ── Gauges (current state, not counters) ──
    /// Number of PMT-referenced CONTINUOUS-media PIDs (video/audio,
    /// descriptor-classified for 0x06) currently latched missing in
    /// `es_errored`. Unlike the windowed `pid_errors` counter — which
    /// fires once per stall and lets `priority1_ok` recover within one
    /// snapshot — this gauge holds while the PID stays absent, so a flow
    /// whose advertised video/audio never arrives (PSI-only assembled
    /// output, dead passthrough PID) reads Error persistently instead of
    /// flickering for ~1 s. Sparse essences are excluded by construction.
    pub missing_continuous_pids: AtomicU64,

    // Internal state
    pub state: Mutex<Tr101290State>,
}

impl Tr101290Accumulator {
    pub fn new() -> Self {
        Self {
            ts_packets_analyzed: AtomicU64::new(0),
            pat_count: AtomicU64::new(0),
            pmt_count: AtomicU64::new(0),
            sync_loss_count: AtomicU64::new(0),
            sync_byte_errors: AtomicU64::new(0),
            cc_errors: AtomicU64::new(0),
            pat_errors: AtomicU64::new(0),
            pmt_errors: AtomicU64::new(0),
            pid_errors: AtomicU64::new(0),
            tei_errors: AtomicU64::new(0),
            crc_errors: AtomicU64::new(0),
            pcr_discontinuity_errors: AtomicU64::new(0),
            pcr_accuracy_errors: AtomicU64::new(0),
            pts_errors: AtomicU64::new(0),
            cat_errors: AtomicU64::new(0),
            pcr_repetition_errors: AtomicU64::new(0),
            nit_errors: AtomicU64::new(0),
            si_repetition_errors: AtomicU64::new(0),
            unreferenced_pid_errors: AtomicU64::new(0),
            sdt_errors: AtomicU64::new(0),
            eit_errors: AtomicU64::new(0),
            rst_errors: AtomicU64::new(0),
            tdt_errors: AtomicU64::new(0),
            window_cc_errors: AtomicU64::new(0),
            window_pat_errors: AtomicU64::new(0),
            window_pmt_errors: AtomicU64::new(0),
            window_pid_errors: AtomicU64::new(0),
            window_tei_errors: AtomicU64::new(0),
            window_crc_errors: AtomicU64::new(0),
            window_pcr_discontinuity_errors: AtomicU64::new(0),
            window_pcr_accuracy_errors: AtomicU64::new(0),
            window_pts_errors: AtomicU64::new(0),
            window_cat_errors: AtomicU64::new(0),
            window_pcr_repetition_errors: AtomicU64::new(0),
            window_nit_errors: AtomicU64::new(0),
            window_si_repetition_errors: AtomicU64::new(0),
            window_unreferenced_pid_errors: AtomicU64::new(0),
            window_sdt_errors: AtomicU64::new(0),
            window_eit_errors: AtomicU64::new(0),
            window_rst_errors: AtomicU64::new(0),
            window_tdt_errors: AtomicU64::new(0),
            missing_continuous_pids: AtomicU64::new(0),
            state: Mutex::new(Tr101290State::default()),
        }
    }

    /// Take a point-in-time snapshot of all TR-101290 counters.
    ///
    /// Cumulative counters are always-increasing totals. Windowed counters are
    /// atomically swapped to zero on each snapshot, providing "errors since last
    /// report" for operational dashboards. `priority1_ok` / `priority2_ok` are
    /// derived from the **windowed** counters so they reflect current stream
    /// health, not historical errors.
    /// Roll the 1-second windows as part of the read. The **owner** of the
    /// window is the 1 Hz WS publisher; every other reader must pass
    /// `false`.
    ///
    /// The windows are per-interval by design — `priority1_ok` /
    /// `priority2_ok` mean "clean since the last tick", not "clean ever" —
    /// so reading them destructively is correct for exactly one caller.
    /// It was not: `GET /api/v1/stats`, `GET /api/v1/stats/{id}` and
    /// `GET /metrics` all rolled it too, and the edge dashboard polls the
    /// first of those. A transport error landing between the publisher's
    /// tick and an HTTP read was consumed by the reader and the operator
    /// never saw the flag drop. Rolling is now owned rather than
    /// time-guarded: no constant, no lock, no interval coupling.
    pub fn snapshot(&self) -> Tr101290Stats {
        self.snapshot_with(true)
    }

    /// Non-rolling read for observers. See [`Self::snapshot`].
    pub fn snapshot_read_only(&self) -> Tr101290Stats {
        self.snapshot_with(false)
    }

    fn snapshot_with(&self, roll_window: bool) -> Tr101290Stats {
        // Read a window counter, rolling it to zero only for the owner.
        let take = |c: &std::sync::atomic::AtomicU64| -> u64 {
            if roll_window {
                c.swap(0, Ordering::Relaxed)
            } else {
                c.load(Ordering::Relaxed)
            }
        };
        // Cumulative totals
        let sync_loss = self.sync_loss_count.load(Ordering::Relaxed);
        let sync_byte = self.sync_byte_errors.load(Ordering::Relaxed);
        let cc = self.cc_errors.load(Ordering::Relaxed);
        let pat = self.pat_errors.load(Ordering::Relaxed);
        let pmt = self.pmt_errors.load(Ordering::Relaxed);
        let pid = self.pid_errors.load(Ordering::Relaxed);
        let tei = self.tei_errors.load(Ordering::Relaxed);
        let crc = self.crc_errors.load(Ordering::Relaxed);
        let pcr_disc = self.pcr_discontinuity_errors.load(Ordering::Relaxed);
        let pcr_acc = self.pcr_accuracy_errors.load(Ordering::Relaxed);

        // P2-extended + P3 cumulative
        let pts = self.pts_errors.load(Ordering::Relaxed);
        let cat = self.cat_errors.load(Ordering::Relaxed);
        let pcr_rep = self.pcr_repetition_errors.load(Ordering::Relaxed);
        let nit = self.nit_errors.load(Ordering::Relaxed);
        let si_rep = self.si_repetition_errors.load(Ordering::Relaxed);
        let unref_pid = self.unreferenced_pid_errors.load(Ordering::Relaxed);
        let sdt = self.sdt_errors.load(Ordering::Relaxed);
        let eit = self.eit_errors.load(Ordering::Relaxed);
        let rst = self.rst_errors.load(Ordering::Relaxed);
        let tdt = self.tdt_errors.load(Ordering::Relaxed);

        // Windowed counters — swap to zero atomically
        let w_cc = take(&self.window_cc_errors);
        let w_pat = take(&self.window_pat_errors);
        let w_pmt = take(&self.window_pmt_errors);
        let w_pid = take(&self.window_pid_errors);
        let w_tei = take(&self.window_tei_errors);
        let w_crc = take(&self.window_crc_errors);
        let w_pcr_disc = take(&self.window_pcr_discontinuity_errors);
        let w_pcr_acc = take(&self.window_pcr_accuracy_errors);
        let w_pts = take(&self.window_pts_errors);
        let w_cat = take(&self.window_cat_errors);
        let w_pcr_rep = take(&self.window_pcr_repetition_errors);
        let w_nit = take(&self.window_nit_errors);
        let w_si_rep = take(&self.window_si_repetition_errors);
        let w_unref = take(&self.window_unreferenced_pid_errors);
        let w_sdt = take(&self.window_sdt_errors);
        let w_eit = take(&self.window_eit_errors);
        let w_rst = take(&self.window_rst_errors);
        let w_tdt = take(&self.window_tdt_errors);

        // Priority flags based on windowed counters (current health, not historical)
        let in_sync = { self.state.lock().unwrap().in_sync };
        // `missing_continuous_pids` is a GAUGE, not a windowed counter: it
        // holds priority1_ok false for as long as an advertised video/audio
        // PID stays absent (TR 101 290 P1 PID_error is a state, not an
        // edge). Without it, the one-shot latched `pid_errors` lets P1
        // recover within one snapshot while the PID is still missing.
        let missing_continuous = self.missing_continuous_pids.load(Ordering::Relaxed);
        let priority1_ok = in_sync
            && w_cc == 0
            && w_pat == 0
            && w_pmt == 0
            && w_pid == 0
            && missing_continuous == 0;
        let priority2_ok = w_tei == 0
            && w_crc == 0
            && w_pcr_disc == 0
            && w_pcr_acc == 0
            && w_pts == 0
            && w_cat == 0
            && w_pcr_rep == 0;
        let priority3_ok = Some(
            w_nit == 0
                && w_si_rep == 0
                && w_unref == 0
                && w_sdt == 0
                && w_eit == 0
                && w_rst == 0
                && w_tdt == 0,
        );

        // Read TR-07 state from the state mutex
        let (jpeg_xs_detected, jpeg_xs_pid) = {
            let state = self.state.lock().unwrap();
            (state.jpeg_xs_detected, state.jpeg_xs_pid)
        };

        Tr101290Stats {
            ts_packets_analyzed: self.ts_packets_analyzed.load(Ordering::Relaxed),
            pat_count: self.pat_count.load(Ordering::Relaxed),
            pmt_count: self.pmt_count.load(Ordering::Relaxed),
            sync_loss_count: sync_loss,
            sync_byte_errors: sync_byte,
            cc_errors: cc,
            pat_errors: pat,
            pmt_errors: pmt,
            pid_errors: pid,
            tei_errors: tei,
            crc_errors: crc,
            pcr_discontinuity_errors: pcr_disc,
            pcr_accuracy_errors: pcr_acc,
            window_cc_errors: w_cc,
            window_pat_errors: w_pat,
            window_pmt_errors: w_pmt,
            window_pid_errors: w_pid,
            window_tei_errors: w_tei,
            window_crc_errors: w_crc,
            window_pcr_discontinuity_errors: w_pcr_disc,
            window_pcr_accuracy_errors: w_pcr_acc,
            priority1_ok,
            missing_continuous_pids: missing_continuous,
            priority2_ok,
            priority3_ok,
            pts_errors: pts,
            cat_errors: cat,
            pcr_repetition_errors: pcr_rep,
            nit_errors: nit,
            si_repetition_errors: si_rep,
            unreferenced_pid_errors: unref_pid,
            sdt_errors: sdt,
            eit_errors: eit,
            rst_errors: rst,
            tdt_errors: tdt,
            window_pts_errors: w_pts,
            window_cat_errors: w_cat,
            window_pcr_repetition_errors: w_pcr_rep,
            window_nit_errors: w_nit,
            window_si_repetition_errors: w_si_rep,
            window_unreferenced_pid_errors: w_unref,
            window_sdt_errors: w_sdt,
            window_eit_errors: w_eit,
            window_rst_errors: w_rst,
            window_tdt_errors: w_tdt,
            tr07_compliant: jpeg_xs_detected,
            jpeg_xs_pid,
        }
    }

    pub fn reset_counters(&self) {
        self.ts_packets_analyzed.store(0, Ordering::Relaxed);
        self.pat_count.store(0, Ordering::Relaxed);
        self.pmt_count.store(0, Ordering::Relaxed);
        self.sync_loss_count.store(0, Ordering::Relaxed);
        self.sync_byte_errors.store(0, Ordering::Relaxed);
        self.cc_errors.store(0, Ordering::Relaxed);
        self.pat_errors.store(0, Ordering::Relaxed);
        self.pmt_errors.store(0, Ordering::Relaxed);
        self.pid_errors.store(0, Ordering::Relaxed);
        self.tei_errors.store(0, Ordering::Relaxed);
        self.crc_errors.store(0, Ordering::Relaxed);
        self.pcr_discontinuity_errors.store(0, Ordering::Relaxed);
        self.pcr_accuracy_errors.store(0, Ordering::Relaxed);
        self.pts_errors.store(0, Ordering::Relaxed);
        self.cat_errors.store(0, Ordering::Relaxed);
        self.pcr_repetition_errors.store(0, Ordering::Relaxed);
        self.nit_errors.store(0, Ordering::Relaxed);
        self.si_repetition_errors.store(0, Ordering::Relaxed);
        self.unreferenced_pid_errors.store(0, Ordering::Relaxed);
        self.sdt_errors.store(0, Ordering::Relaxed);
        self.eit_errors.store(0, Ordering::Relaxed);
        self.rst_errors.store(0, Ordering::Relaxed);
        self.tdt_errors.store(0, Ordering::Relaxed);
        self.window_cc_errors.store(0, Ordering::Relaxed);
        self.window_pat_errors.store(0, Ordering::Relaxed);
        self.window_pmt_errors.store(0, Ordering::Relaxed);
        self.window_pid_errors.store(0, Ordering::Relaxed);
        self.window_tei_errors.store(0, Ordering::Relaxed);
        self.window_crc_errors.store(0, Ordering::Relaxed);
        self.window_pcr_discontinuity_errors
            .store(0, Ordering::Relaxed);
        self.window_pcr_accuracy_errors.store(0, Ordering::Relaxed);
        self.window_pts_errors.store(0, Ordering::Relaxed);
        self.window_cat_errors.store(0, Ordering::Relaxed);
        self.window_pcr_repetition_errors
            .store(0, Ordering::Relaxed);
        self.window_nit_errors.store(0, Ordering::Relaxed);
        self.window_si_repetition_errors.store(0, Ordering::Relaxed);
        self.window_unreferenced_pid_errors
            .store(0, Ordering::Relaxed);
        self.window_sdt_errors.store(0, Ordering::Relaxed);
        self.window_eit_errors.store(0, Ordering::Relaxed);
        self.window_rst_errors.store(0, Ordering::Relaxed);
        self.window_tdt_errors.store(0, Ordering::Relaxed);
        *self.state.lock().unwrap() = Tr101290State::default();
    }
}

// ── Media Analysis Accumulator ────────────────────────────────────────────

/// Internal state for media content analysis.
pub struct MediaAnalysisState {
    // Transport (set once from config)
    pub protocol: String,
    pub payload_format: String,
    pub fec_enabled: bool,
    pub fec_type: Option<String>,
    pub redundancy_enabled: bool,
    pub redundancy_type: Option<String>,
    // Parsed from stream — one entry per MPEG-TS program (PMT) found in the PAT.
    pub programs: Vec<ProgramState>,
    // Per-PID byte counters for bitrate estimation
    pub pid_bytes: HashMap<u16, u64>,
    pub last_bitrate_calc: Instant,
    pub pid_bitrates: HashMap<u16, u64>,
    pub total_bitrate_bps: u64,
}

/// Internal state for one MPEG-TS program (one PMT).
pub struct ProgramState {
    pub program_number: u16,
    pub pmt_pid: u16,
    pub last_pmt_version: Option<u8>,
    pub video_streams: Vec<VideoStreamState>,
    pub audio_streams: Vec<AudioStreamState>,
}

/// Internal state for a detected video stream.
pub struct VideoStreamState {
    pub pid: u16,
    pub codec: String,
    pub stream_type: u8,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub frame_rate: Option<f64>,
    pub profile: Option<String>,
    pub level: Option<String>,
    /// The SPS (MPEG-2: the sequence header) is looked for no more: one has
    /// been read, or the codec has none. Never set for HEVC, each SPS of
    /// which is read.
    pub sps_detected: bool,
    /// `frame_rate` is the one the bitstream states (VUI timing, an MPEG-2
    /// sequence header) rather than [`Self::ts_rate`]'s measurement.
    pub rate_from_bitstream: bool,
    /// The frame rate measured from PES timestamps, for a stream whose
    /// bitstream does not state one.
    pub ts_rate: crate::engine::media_analysis::TimestampFrameRate,
}

/// Internal state for a detected audio stream.
pub struct AudioStreamState {
    pub pid: u16,
    pub codec: String,
    pub stream_type: u8,
    pub sample_rate_hz: Option<u32>,
    pub channels: Option<u8>,
    pub language: Option<String>,
    pub header_detected: bool,
    /// Cached LATM `StreamMuxConfig` for AAC-LATM PIDs (`stream_type 0x11`).
    /// Latched from the first PES with `useSameStreamMux=0` and reused on
    /// subsequent frames where `useSameStreamMux=1` (the dominant case in
    /// real broadcasts — full config is only re-emitted on multiplexer
    /// reconfiguration). Without this, the detector would keep returning
    /// "detecting…" because real LATM streams almost never carry the full
    /// config in every frame.
    pub latm_cached: Option<LatmCachedConfig>,
}

/// Cached LATM `StreamMuxConfig` payload — only the fields the dashboard
/// surfaces are kept (sample_rate / channels / profile_name).
#[derive(Clone, Debug)]
pub struct LatmCachedConfig {
    pub sample_rate: u32,
    pub channels: u8,
    pub profile_name: String,
}

/// Media analysis accumulator. The single analyzer task writes to `state`;
/// the 1/sec snapshot path reads it briefly.
pub struct MediaAnalysisAccumulator {
    pub state: Mutex<MediaAnalysisState>,
}

impl MediaAnalysisAccumulator {
    pub fn new(
        protocol: String,
        payload_format: String,
        fec_enabled: bool,
        fec_type: Option<String>,
        redundancy_enabled: bool,
        redundancy_type: Option<String>,
    ) -> Self {
        Self {
            state: Mutex::new(MediaAnalysisState {
                protocol,
                payload_format,
                fec_enabled,
                fec_type,
                redundancy_enabled,
                redundancy_type,
                programs: Vec::new(),
                pid_bytes: HashMap::new(),
                last_bitrate_calc: Instant::now(),
                pid_bitrates: HashMap::new(),
                total_bitrate_bps: 0,
            }),
        }
    }

    /// Reset all accumulated state. Called when the flow's active input
    /// switches so the analyzer starts fresh for the new input.
    pub fn reset_state(&self) {
        let mut state = self.state.lock().unwrap();
        state.programs.clear();
        state.pid_bytes.clear();
        state.pid_bitrates.clear();
        state.total_bitrate_bps = 0;
        state.last_bitrate_calc = Instant::now();
        state.protocol = String::new();
        state.payload_format = String::new();
        state.fec_enabled = false;
        state.fec_type = None;
        state.redundancy_enabled = false;
        state.redundancy_type = None;
    }

    /// Take a point-in-time snapshot for JSON serialisation.
    pub fn snapshot(&self) -> MediaAnalysisStats {
        let state = self.state.lock().unwrap();
        MediaAnalysisStats {
            protocol: state.protocol.clone(),
            payload_format: state.payload_format.clone(),
            fec: if state.fec_enabled {
                // Parse fec_type string for L/D params
                Some(FecInfo {
                    standard: "SMPTE 2022-1".to_string(),
                    columns: 0, // filled from config string
                    rows: 0,
                })
            } else {
                None
            }
            .or_else(|| {
                // Try to parse from fec_type
                state.fec_type.as_ref().map(|ft| {
                    // Format: "SMPTE 2022-1 (L=5, D=5)"
                    let mut cols = 0u8;
                    let mut rows = 0u8;
                    if let Some(l_start) = ft.find("L=")
                        && let Some(end) = ft[l_start + 2..].find(|c: char| !c.is_ascii_digit()) {
                            cols = ft[l_start + 2..l_start + 2 + end].parse().unwrap_or(0);
                        }
                    if let Some(d_start) = ft.find("D=")
                        && let Some(end) = ft[d_start + 2..].find(|c: char| !c.is_ascii_digit()) {
                            rows = ft[d_start + 2..d_start + 2 + end].parse().unwrap_or(0);
                        }
                    FecInfo {
                        standard: "SMPTE 2022-1".to_string(),
                        columns: cols,
                        rows,
                    }
                })
            }),
            redundancy: if state.redundancy_enabled {
                Some(RedundancyInfo {
                    standard: state
                        .redundancy_type
                        .clone()
                        .unwrap_or_else(|| "SMPTE 2022-7".to_string()),
                })
            } else {
                None
            },
            program_count: state.programs.len() as u16,
            programs: state
                .programs
                .iter()
                .map(|p| {
                    let video_streams: Vec<VideoStreamInfo> = p
                        .video_streams
                        .iter()
                        .map(|v| {
                            let bitrate = state.pid_bitrates.get(&v.pid).copied().unwrap_or(0);
                            VideoStreamInfo {
                                pid: v.pid,
                                codec: v.codec.clone(),
                                stream_type: v.stream_type,
                                resolution: match (v.width, v.height) {
                                    (Some(w), Some(h)) => Some(format!("{}x{}", w, h)),
                                    _ => None,
                                },
                                frame_rate: v.frame_rate,
                                profile: v.profile.clone(),
                                level: v.level.clone(),
                                bitrate_bps: bitrate,
                            }
                        })
                        .collect();
                    let audio_streams: Vec<AudioStreamInfo> = p
                        .audio_streams
                        .iter()
                        .map(|a| {
                            let bitrate = state.pid_bitrates.get(&a.pid).copied().unwrap_or(0);
                            AudioStreamInfo {
                                pid: a.pid,
                                codec: a.codec.clone(),
                                stream_type: a.stream_type,
                                sample_rate_hz: a.sample_rate_hz,
                                channels: a.channels,
                                language: a.language.clone(),
                                bitrate_bps: bitrate,
                            }
                        })
                        .collect();
                    let total_bitrate_bps: u64 =
                        video_streams.iter().map(|v| v.bitrate_bps).sum::<u64>()
                            + audio_streams.iter().map(|a| a.bitrate_bps).sum::<u64>();
                    ProgramInfo {
                        program_number: p.program_number,
                        pmt_pid: p.pmt_pid,
                        video_streams,
                        audio_streams,
                        total_bitrate_bps,
                    }
                })
                .collect(),
            // Backward-compat flat union of all programs' streams.
            video_streams: state
                .programs
                .iter()
                .flat_map(|p| p.video_streams.iter())
                .map(|v| {
                    let bitrate = state.pid_bitrates.get(&v.pid).copied().unwrap_or(0);
                    VideoStreamInfo {
                        pid: v.pid,
                        codec: v.codec.clone(),
                        stream_type: v.stream_type,
                        resolution: match (v.width, v.height) {
                            (Some(w), Some(h)) => Some(format!("{}x{}", w, h)),
                            _ => None,
                        },
                        frame_rate: v.frame_rate,
                        profile: v.profile.clone(),
                        level: v.level.clone(),
                        bitrate_bps: bitrate,
                    }
                })
                .collect(),
            audio_streams: state
                .programs
                .iter()
                .flat_map(|p| p.audio_streams.iter())
                .map(|a| {
                    let bitrate = state.pid_bitrates.get(&a.pid).copied().unwrap_or(0);
                    AudioStreamInfo {
                        pid: a.pid,
                        codec: a.codec.clone(),
                        stream_type: a.stream_type,
                        sample_rate_hz: a.sample_rate_hz,
                        channels: a.channels,
                        language: a.language.clone(),
                        bitrate_bps: bitrate,
                    }
                })
                .collect(),
            total_bitrate_bps: state.total_bitrate_bps,
        }
    }
}

// ── Thumbnail Accumulator ─────────────────────────────────────────────────

/// Thumbnail generation accumulator. The thumbnail task writes the latest
/// JPEG bytes; the 1/sec snapshot path reads the counters.
pub struct ThumbnailAccumulator {
    /// Latest captured JPEG thumbnail data and capture timestamp.
    pub latest_jpeg: Mutex<Option<(bytes::Bytes, Instant)>>,
    /// Monotonically increasing generation counter. Incremented each time a
    /// new thumbnail is captured, so consumers can detect changes.
    pub generation: AtomicU64,
    /// Total thumbnails successfully captured.
    pub total_captured: AtomicU64,
    /// Total capture errors (ffmpeg failures, timeouts).
    pub capture_errors: AtomicU64,
    /// Most recent capture-failure reason. Replaced (not accumulated) on
    /// every error so the snapshot always reflects the *latest* failure
    /// mode. Cleared on the next successful capture so a transient failure
    /// doesn't linger across recovery. Surfaced on `ThumbnailStats` so
    /// operators can tell "no buffered frames" from "decoder rejected the
    /// AU" without enabling debug logging.
    last_error: Mutex<Option<String>>,
    /// Hash of the previously captured JPEG for freeze-frame comparison.
    prev_jpeg_hash: Mutex<Option<u64>>,
    /// How many consecutive captures produced an identical JPEG hash.
    freeze_count: AtomicU64,
    /// Current thumbnail alarm: `"black"`, `"frozen"`, or `None`.
    alarm: Mutex<Option<String>>,
    /// External trigger for out-of-cycle captures. The per-input thumbnail
    /// loop awaits this in addition to its 5s interval so events like "this
    /// input just became active via a switch" can force an immediate
    /// capture rather than waiting up to a full interval. The loop enforces
    /// its own cooldown so floods are harmless.
    pub refresh_trigger: Arc<tokio::sync::Notify>,
    /// Shared notifier fired from `store()`. Cloned from the collector-wide
    /// `thumbnail_update_notify` at construction time so the manager WS
    /// client wakes and forwards the new JPEG immediately — without this
    /// hook the WS send loop polls and can sit up to 5s on a stale frame
    /// after an input switch or signal-state change.
    update_notify: Option<Arc<tokio::sync::Notify>>,
    /// Live-configurable capture cadence (seconds). `0` == use the generator's
    /// spawn-time default; `1..=60` == an operator override applied without a
    /// respawn. The thumbnail loop re-reads this each iteration and rebuilds
    /// its interval when it changes (see `engine::thumbnail::thumbnail_loop`),
    /// so changing the cadence on a running flow takes effect immediately
    /// rather than at the next flow restart.
    configured_interval_secs: AtomicU32,
}

impl ThumbnailAccumulator {
    pub fn new() -> Self {
        Self {
            latest_jpeg: Mutex::new(None),
            generation: AtomicU64::new(0),
            configured_interval_secs: AtomicU32::new(0),
            total_captured: AtomicU64::new(0),
            capture_errors: AtomicU64::new(0),
            last_error: Mutex::new(None),
            prev_jpeg_hash: Mutex::new(None),
            freeze_count: AtomicU64::new(0),
            alarm: Mutex::new(None),
            refresh_trigger: Arc::new(tokio::sync::Notify::new()),
            update_notify: None,
        }
    }

    /// Same as `new()` but wires a collector-wide update notifier so every
    /// `store()` wakes the manager WS client for an out-of-cycle push.
    pub fn new_with_update_notify(notify: Arc<tokio::sync::Notify>) -> Self {
        let mut acc = Self::new();
        acc.update_notify = Some(notify);
        acc
    }

    /// Ask the thumbnail loop to capture a fresh frame at its next opportunity,
    /// out-of-cycle from the 5s interval. Safe to call from any task; the loop
    /// enforces a short cooldown so repeated calls do not overwhelm the
    /// decoder.
    pub fn request_refresh(&self) {
        self.refresh_trigger.notify_one();
    }

    fn encode_interval(secs: Option<u32>) -> u32 {
        secs.map(|s| s.clamp(1, 60)).unwrap_or(0)
    }

    /// Seed the live cadence to the generator's spawn-time value **without**
    /// waking the loop. Called once at loop start so the first re-read matches.
    pub fn init_configured_interval(&self, secs: Option<u32>) {
        self.configured_interval_secs
            .store(Self::encode_interval(secs), Ordering::Relaxed);
    }

    /// Change the live capture cadence and wake the generator so it applies
    /// immediately rather than on the next (possibly slow) tick. `None` resets
    /// to the spawn-time default. Safe to call from any task.
    pub fn set_configured_interval(&self, secs: Option<u32>) {
        self.configured_interval_secs
            .store(Self::encode_interval(secs), Ordering::Relaxed);
        self.refresh_trigger.notify_one();
    }

    /// The current live cadence — `None` means the spawn-time default.
    pub fn configured_interval(&self) -> Option<u32> {
        match self.configured_interval_secs.load(Ordering::Relaxed) {
            0 => None,
            n => Some(n),
        }
    }

    /// Store a newly captured thumbnail.
    pub fn store(&self, jpeg_data: bytes::Bytes) {
        *self.latest_jpeg.lock().unwrap() = Some((jpeg_data, Instant::now()));
        // A successful capture clears any lingering error reason so the
        // snapshot doesn't show "no video frames buffered" forever after
        // a transient warm-up gap.
        *self.last_error.lock().unwrap() = None;
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.total_captured.fetch_add(1, Ordering::Relaxed);
        if let Some(n) = &self.update_notify {
            n.notify_one();
        }
    }

    /// Record a capture error and replace the last-error reason.
    pub fn record_error(&self, reason: impl Into<String>) {
        self.capture_errors.fetch_add(1, Ordering::Relaxed);
        *self.last_error.lock().unwrap() = Some(reason.into());
    }

    /// Check whether the current JPEG hash matches the previous one and
    /// update the freeze counter accordingly. Returns `true` when the
    /// frame has been identical for `threshold` consecutive captures. The
    /// caller derives `threshold` from the configured capture cadence (see
    /// `engine::thumbnail::resolve_thumbnail_timing`) so "frozen" fires at a
    /// consistent ~30 s wall-clock window regardless of interval.
    pub fn check_freeze(&self, jpeg_hash: u64, threshold: u64) -> bool {
        let mut prev = self.prev_jpeg_hash.lock().unwrap();
        if *prev == Some(jpeg_hash) {
            let count = self.freeze_count.fetch_add(1, Ordering::Relaxed) + 1;
            count >= threshold
        } else {
            *prev = Some(jpeg_hash);
            self.freeze_count.store(1, Ordering::Relaxed);
            false
        }
    }

    /// Set or clear the current thumbnail alarm.
    pub fn set_alarm(&self, value: Option<String>) {
        *self.alarm.lock().unwrap() = value;
    }

    /// Reset the freeze-detection state (cleared alarm + zero counter +
    /// forgotten previous hash). Called when the capture path can no longer
    /// observe the stream — e.g. the input went idle and the TS ring is
    /// empty, or the decoder errored out. Without this the alarm remains
    /// "sticky frozen" indefinitely after a capture gap, and the next
    /// successful capture would immediately re-flag frozen if it happened
    /// to hash to the last stored value.
    pub fn reset_freeze(&self) {
        *self.alarm.lock().unwrap() = None;
        *self.prev_jpeg_hash.lock().unwrap() = None;
        self.freeze_count.store(0, Ordering::Relaxed);
    }

    /// Read the current thumbnail alarm state (cloned `Option<String>`).
    pub fn current_alarm(&self) -> Option<String> {
        self.alarm.lock().unwrap().clone()
    }

    /// Take a point-in-time snapshot for JSON serialisation.
    pub fn snapshot(&self) -> ThumbnailStats {
        let has_thumbnail = self.latest_jpeg.lock().unwrap().is_some();
        let alarm = self.alarm.lock().unwrap().clone();
        let last_error = self.last_error.lock().unwrap().clone();
        ThumbnailStats {
            enabled: true,
            total_captured: self.total_captured.load(Ordering::Relaxed),
            capture_errors: self.capture_errors.load(Ordering::Relaxed),
            has_thumbnail,
            alarm,
            last_error,
        }
    }
}

/// Per-input atomic counters for a single input leg within a flow.
///
/// Each input owns its own byte/packet counters plus a private
/// [`ThroughputEstimator`], so a multi-input flow can report whether each
/// configured source is currently receiving a feed independently of which
/// one is switched live. Incremented from the shared per-input forwarder
/// in `engine::flow::spawn_input_forwarder` on every packet that arrives
/// on the input's dedicated broadcast channel — active or passive.
///
/// Registered via
/// [`FlowStatsAccumulator::register_input_counters_with_psi_catalog`].
pub struct PerInputCounters {
    pub input_type: String,
    pub bytes: AtomicU64,
    pub packets: AtomicU64,
    pub throughput: ThroughputEstimator,
    /// Consecutive failed connect attempts on the input's caller-mode
    /// connection (SRT caller today). `Arc` so the input task's retry
    /// observer can hold the counter directly; written from the retry
    /// loop (once per back-off tick), read by the 1 Hz snapshot — never
    /// on the packet path. At or above
    /// [`crate::srt::connection::CONNECT_FAILED_THRESHOLD`] the input's
    /// reported state becomes `"connect_failed"`; reset to 0 on a
    /// successful connect.
    pub connect_failures: Arc<AtomicU32>,
    /// Per-input topology/address metadata, captured at registration so
    /// the snapshot path can fill `PerInputLive.{mode, local_addr, ...}`
    /// for every configured input — not only the single active one.
    /// Immutable for the life of the input; a config-driven input edit
    /// rebuilds the flow and re-registers counters.
    pub meta: InputConfigMeta,
    /// Lightweight PAT/PMT catalogue for this input, maintained by
    /// [`crate::engine::ts_psi_catalog`]. `None` on non-TS inputs
    /// (RTMP / WebRTC / RTP-ES / ST 2110-30/-40) where there is no
    /// PSI to parse; the observer is not spawned for those.
    pub psi_catalog: Arc<crate::engine::ts_psi_catalog::PsiCatalogStore>,
    /// Deep-clone cache for the catalogue, keyed by the store's update
    /// tick. `(0, None)` until the observer publishes its first PAT+PMT.
    /// The snapshot path refreshes this only when `PsiCatalogStore::tick`
    /// advances — steady-state PSI is stable, so the expensive deep clone
    /// happens once per PAT/PMT update instead of once per snapshot.
    psi_catalog_cache: std::sync::Mutex<(u64, Option<crate::engine::ts_psi_catalog::PsiCatalog>)>,
}

impl PerInputCounters {
    pub fn new(input_type: String, meta: InputConfigMeta) -> Self {
        Self::with_psi_catalog(
            input_type,
            meta,
            Arc::new(crate::engine::ts_psi_catalog::PsiCatalogStore::new()),
        )
    }

    /// Build a [`PerInputCounters`] backed by an externally-supplied
    /// catalogue store. Used by `FlowRuntime::start` so the per-input
    /// PSI catalogue lives on the node-wide [`crate::engine::manager::FlowManager`]
    /// publisher entry — and is therefore reachable by sibling flows'
    /// Essence-slot resolvers via
    /// [`crate::engine::manager::FlowManager::psi_catalog_for_input`]
    /// (PES Switch Phase 2.2b). The owning flow's PSI observer task
    /// still writes to the same `Arc`; both the snapshot path and any
    /// foreign resolver read identical contents.
    pub fn with_psi_catalog(
        input_type: String,
        meta: InputConfigMeta,
        psi_catalog: Arc<crate::engine::ts_psi_catalog::PsiCatalogStore>,
    ) -> Self {
        Self {
            input_type,
            bytes: AtomicU64::new(0),
            packets: AtomicU64::new(0),
            throughput: ThroughputEstimator::new(),
            connect_failures: Arc::new(AtomicU32::new(0)),
            meta,
            psi_catalog,
            psi_catalog_cache: std::sync::Mutex::new((0, None)),
        }
    }

    /// Whether this input has crossed the consecutive-connect-failure
    /// threshold — the snapshot path maps `true` to state
    /// `"connect_failed"`.
    pub fn connect_failed(&self) -> bool {
        self.connect_failures.load(Ordering::Relaxed)
            >= crate::srt::connection::CONNECT_FAILED_THRESHOLD
    }

    /// Snapshot the catalogue with tick-based drop-equal caching. Returns
    /// `(catalog_clone, tick)` where the clone is reused from the cache
    /// whenever the store's tick hasn't advanced since the last snapshot.
    /// `tick == 0` means no PSI has ever been observed.
    pub fn psi_catalog_snapshot(&self) -> (Option<crate::engine::ts_psi_catalog::PsiCatalog>, u64) {
        let tick = self.psi_catalog.tick();
        if tick == 0 {
            return (None, 0);
        }
        let mut cache = match self.psi_catalog_cache.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if cache.0 != tick {
            let fresh = self.psi_catalog.load().map(|arc| (*arc).clone());
            *cache = (tick, fresh);
        }
        (cache.1.clone(), tick)
    }
}

// ── Content Analysis Accumulator ───────────────────────────────────────────

/// Per-flow accumulator for the in-depth content-analysis subsystem.
///
/// Each tier (Lite / Audio Full / Video Full) is updated by a single task
/// that subscribes to the flow's broadcast channel as an independent
/// consumer. The task owns all running state; only the wire-shaped
/// snapshot crosses the lock boundary, so the snapshot path is a cheap
/// `Mutex.lock().clone()` once per second.
///
/// **Hot path is never touched.** Tier tasks are subscribers — they cannot
/// add jitter or block the producer. If a task lags behind, it receives
/// `RecvError::Lagged(n)` and bumps the matching `*_drops` counter.
pub struct ContentAnalysisAccumulator {
    /// Lifetime broadcast-lag drops for the Lite analyser.
    pub lite_drops: AtomicU64,
    /// Lifetime broadcast-lag drops for the Audio Full analyser
    /// (Phase 2 — kept here so the wire shape stays stable).
    #[allow(dead_code)]
    pub audio_full_drops: AtomicU64,
    /// Lifetime broadcast-lag drops for the Video Full analyser
    /// (Phase 3 — kept here so the wire shape stays stable).
    #[allow(dead_code)]
    pub video_full_drops: AtomicU64,
    /// Most recent Lite-tier wire snapshot. The analyser task replaces
    /// this on every sample interval (~250 ms). `None` until the first
    /// sample interval completes, so the manager UI can render an
    /// "analysing…" state distinguishable from "tier off".
    pub lite: Mutex<Option<crate::stats::models::ContentAnalysisLiteStats>>,
    /// Phase 2 placeholder.
    pub audio_full: Mutex<Option<serde_json::Value>>,
    /// Phase 3 placeholder.
    pub video_full: Mutex<Option<serde_json::Value>>,
    /// Operator-initiated reset. Analyser tasks poll this at the top of
    /// each sample interval; when true, they reinitialise internal state
    /// and flip it back to false.
    pub reset_requested: AtomicBool,
}

impl ContentAnalysisAccumulator {
    pub fn new() -> Self {
        Self {
            lite_drops: AtomicU64::new(0),
            audio_full_drops: AtomicU64::new(0),
            video_full_drops: AtomicU64::new(0),
            lite: Mutex::new(None),
            audio_full: Mutex::new(None),
            video_full: Mutex::new(None),
            reset_requested: AtomicBool::new(false),
        }
    }

    /// Build a snapshot for [`crate::stats::models::FlowStats::content_analysis`].
    ///
    /// Returns `None` only when no tier has produced any data yet AND no
    /// drops have been recorded — otherwise the accumulator's mere presence
    /// means at least one tier is enabled, and we want the UI to render
    /// the "analysing…" state.
    pub fn snapshot(&self) -> crate::stats::models::ContentAnalysisStats {
        let mut lite = self.lite.lock().unwrap().clone();
        if let Some(ref mut l) = lite {
            l.analyser_drops = self.lite_drops.load(Ordering::Relaxed);
        }
        crate::stats::models::ContentAnalysisStats {
            lite,
            audio_full: self.audio_full.lock().unwrap().clone(),
            video_full: self.video_full.lock().unwrap().clone(),
        }
    }

    /// Replace the Lite-tier snapshot. Called from the lite analyser task
    /// at the end of each sample interval. The analyser owns the running
    /// state and rebuilds the wire-shaped struct to publish here.
    pub fn publish_lite(&self, snap: crate::stats::models::ContentAnalysisLiteStats) {
        *self.lite.lock().unwrap() = Some(snap);
    }

    pub fn reset_counters(&self) {
        self.lite_drops.store(0, Ordering::Relaxed);
        self.audio_full_drops.store(0, Ordering::Relaxed);
        self.video_full_drops.store(0, Ordering::Relaxed);
        *self.lite.lock().unwrap() = None;
        *self.audio_full.lock().unwrap() = None;
        *self.video_full.lock().unwrap() = None;
        self.reset_requested.store(true, Ordering::Relaxed);
    }
}

impl Default for ContentAnalysisAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

// ── Per-flow Accumulator ───────────────────────────────────────────────────

/// Lock-free SDI capture telemetry for one input, written by the capture
/// thread and read by the snapshot path.
///
/// Deliberately holds no DeckLink types, so it compiles without the
/// `sdi-decklink` feature and the collector needs no `cfg` gates.
#[derive(Debug, Default)]
pub struct SdiCaptureStats {
    /// Card is locked to an input signal (`!bmdFrameHasNoInputSource`).
    /// Starts `false` — an input that has never received a frame is not
    /// locked, and reporting `true` before the first frame would be a lie.
    pub signal_present: AtomicBool,
    /// Cumulative signal-loss transitions.
    pub signal_losses: AtomicU64,
    /// Cumulative frames dropped in the capture shim (consumer fell behind).
    pub frames_dropped: AtomicU64,
    /// Capture sessions opened (raster change / device re-open increments).
    pub sessions: AtomicU64,
    /// Cues successfully translated and emitted into the transport stream.
    pub scte35_cues_emitted: AtomicU64,
    /// Latest decoded SMPTE 12M-2 VANC timecode, bit-packed for lock-free
    /// capture-thread writes. Layout (LSB first): hours:5, minutes:6,
    /// seconds:6, frames:6, drop_frame:1, color_frame:1, present:1 (bit 25 —
    /// distinguishes "no ATC packet seen yet" from a genuine all-zero
    /// timecode). See [`Self::store_timecode`]/[`Self::load_timecode`].
    pub timecode_packed: AtomicU32,
    /// CEA-608 captions detected this capture session (sticky — set once
    /// seen, no "lost" transition; captions are legitimately intermittent
    /// even on a healthy source).
    pub captions_cea608_present: AtomicBool,
    /// CEA-708 captions detected this capture session (sticky, same rule).
    pub captions_cea708_present: AtomicBool,
}

/// Bit 25 of [`SdiCaptureStats::timecode_packed`] — set only when a real ATC
/// packet has been decoded; distinguishes "unset" from a genuine 00:00:00:00.
const TIMECODE_PRESENT_BIT: u32 = 1 << 25;

impl SdiCaptureStats {
    /// Store the latest decoded timecode (or clear it with `None`) for the
    /// next stats snapshot to pick up. Lock-free — safe to call from the
    /// blocking SDI capture thread on every frame.
    // Called only by the SDI VANC timecode-extraction path (`engine::sdi_io`,
    // `#[cfg(feature = "sdi-decklink")]`) + unit tests.
    #[cfg_attr(not(feature = "sdi-decklink"), allow(dead_code))]
    pub fn store_timecode(&self, tc: Option<crate::engine::st2110::timecode::Timecode>) {
        let packed = match tc {
            None => 0,
            Some(tc) => {
                (tc.hours as u32 & 0x1F)
                    | ((tc.minutes as u32 & 0x3F) << 5)
                    | ((tc.seconds as u32 & 0x3F) << 11)
                    | ((tc.frames as u32 & 0x3F) << 17)
                    | ((tc.drop_frame as u32) << 23)
                    | ((tc.color_frame as u32) << 24)
                    | TIMECODE_PRESENT_BIT
            }
        };
        self.timecode_packed.store(packed, Ordering::Relaxed);
    }

    /// Decode the packed timecode, or `None` if no ATC packet has been seen
    /// (this session or ever).
    pub fn load_timecode(&self) -> Option<crate::engine::st2110::timecode::Timecode> {
        let packed = self.timecode_packed.load(Ordering::Relaxed);
        if packed & TIMECODE_PRESENT_BIT == 0 {
            return None;
        }
        Some(crate::engine::st2110::timecode::Timecode {
            hours: (packed & 0x1F) as u8,
            minutes: ((packed >> 5) & 0x3F) as u8,
            seconds: ((packed >> 11) & 0x3F) as u8,
            frames: ((packed >> 17) & 0x3F) as u8,
            drop_frame: (packed >> 23) & 1 != 0,
            color_frame: (packed >> 24) & 1 != 0,
        })
    }

    /// Update the sticky per-type caption presence flags. Called with the
    /// caller's own cumulative-for-this-session view (not just the type of
    /// the packet just decoded), so a CEA-708-only source doesn't get its
    /// CEA-608 flag flapped back to `false` by an unrelated packet.
    // Called only by the SDI VANC caption-detection path (`engine::sdi_io`,
    // `#[cfg(feature = "sdi-decklink")]`) + unit tests.
    #[cfg_attr(not(feature = "sdi-decklink"), allow(dead_code))]
    pub fn set_captions_present(&self, cea608: bool, cea708: bool) {
        self.captions_cea608_present.store(cea608, Ordering::Relaxed);
        self.captions_cea708_present.store(cea708, Ordering::Relaxed);
    }

    /// Snapshot into the serialisable form the manager sees.
    pub fn snapshot(&self) -> SdiInputStats {
        SdiInputStats {
            signal_present: self.signal_present.load(Ordering::Relaxed),
            signal_losses: self.signal_losses.load(Ordering::Relaxed),
            frames_dropped: self.frames_dropped.load(Ordering::Relaxed),
            sessions: self.sessions.load(Ordering::Relaxed),
            scte35_cues_emitted: self.scte35_cues_emitted.load(Ordering::Relaxed),
            timecode: self.load_timecode().map(|tc| tc.to_string()),
            captions_cea608_present: self.captions_cea608_present.load(Ordering::Relaxed),
            captions_cea708_present: self.captions_cea708_present.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod sdi_capture_stats_tests {
    use super::*;
    use crate::engine::st2110::timecode::Timecode;

    #[test]
    fn timecode_round_trips_including_boundary_values() {
        let stats = SdiCaptureStats::default();
        assert_eq!(stats.load_timecode(), None, "unset must be None, not 00:00:00:00");

        let tc = Timecode {
            hours: 23,
            minutes: 59,
            seconds: 59,
            frames: 29,
            drop_frame: true,
            color_frame: true,
        };
        stats.store_timecode(Some(tc));
        assert_eq!(stats.load_timecode(), Some(tc));
    }

    #[test]
    fn timecode_all_zero_is_distinguishable_from_unset() {
        let stats = SdiCaptureStats::default();
        let zero = Timecode {
            hours: 0,
            minutes: 0,
            seconds: 0,
            frames: 0,
            drop_frame: false,
            color_frame: false,
        };
        stats.store_timecode(Some(zero));
        assert_eq!(
            stats.load_timecode(),
            Some(zero),
            "a genuine 00:00:00:00 must round-trip as Some, not be confused with unset"
        );
    }

    #[test]
    fn timecode_can_be_cleared_back_to_none() {
        let stats = SdiCaptureStats::default();
        stats.store_timecode(Some(Timecode {
            hours: 1,
            minutes: 2,
            seconds: 3,
            frames: 4,
            drop_frame: false,
            color_frame: false,
        }));
        assert!(stats.load_timecode().is_some());
        stats.store_timecode(None);
        assert_eq!(stats.load_timecode(), None);
    }

    #[test]
    fn captions_present_flags_are_independent() {
        let stats = SdiCaptureStats::default();
        stats.set_captions_present(true, false);
        let snap = stats.snapshot();
        assert!(snap.captions_cea608_present);
        assert!(!snap.captions_cea708_present);

        stats.set_captions_present(true, true);
        let snap = stats.snapshot();
        assert!(snap.captions_cea608_present);
        assert!(snap.captions_cea708_present);
    }

    #[test]
    fn snapshot_formats_timecode_via_the_shared_to_string() {
        let stats = SdiCaptureStats::default();
        assert_eq!(stats.snapshot().timecode, None);
        stats.store_timecode(Some(Timecode {
            hours: 10,
            minutes: 30,
            seconds: 45,
            frames: 12,
            drop_frame: false,
            color_frame: false,
        }));
        assert_eq!(stats.snapshot().timecode, Some("10:30:45:12".to_string()));
    }
}

/// Lock-free SDI playout telemetry for one output, written by the playout
/// worker and read by the snapshot path. Like [`SdiCaptureStats`], it holds no
/// DeckLink types so the collector needs no `cfg` gate.
#[derive(Debug, Default)]
pub struct SdiPlayoutStats {
    /// Video frames successfully scheduled onto the card.
    pub frames_sent: AtomicU64,
    /// Frames the card displayed late (soft — presented behind their slot).
    pub frames_late: AtomicU64,
    /// Frames dropped — never presented (hard loss).
    pub frames_dropped: AtomicU64,
    /// SCTE-35 cues translated and injected as SCTE-104 VANC.
    pub scte35_cues_injected: AtomicU64,
}

impl SdiPlayoutStats {
    /// Snapshot into the serialisable form the manager sees.
    pub fn snapshot(&self) -> crate::stats::models::SdiOutputStats {
        crate::stats::models::SdiOutputStats {
            frames_sent: self.frames_sent.load(Ordering::Relaxed),
            frames_late: self.frames_late.load(Ordering::Relaxed),
            frames_dropped: self.frames_dropped.load(Ordering::Relaxed),
            scte35_cues_injected: self.scte35_cues_injected.load(Ordering::Relaxed),
        }
    }
}

/// Playback-progress code for [`MediaPlayerStats::state`]. `u8` (not an enum)
/// so the hot path can `store`/`load` it with a plain `AtomicU8` — converted
/// to a string only at snapshot time.
pub mod media_player_state {
    pub const STARTING: u8 = 0;
    pub const PLAYING: u8 = 1;
    pub const STALLED: u8 = 2;
    pub const FAILED: u8 = 3;
    pub const EXHAUSTED: u8 = 4;

    pub fn as_str(code: u8) -> &'static str {
        match code {
            PLAYING => "playing",
            STALLED => "stalled",
            FAILED => "failed",
            EXHAUSTED => "exhausted",
            _ => "starting",
        }
    }
}

/// Which reader path is driving the currently-playing source (Phase 4 follow-up
/// telemetry). Lets the manager UI show whole-file vs bounded-incremental MP4 at
/// a glance, and which source kind is on air.
pub mod media_player_reader_mode {
    pub const TS: u8 = 1;
    pub const MP4_WHOLE_FILE: u8 = 2;
    pub const MP4_INCREMENTAL: u8 = 3;
    pub const IMAGE: u8 = 4;

    pub fn as_str(code: u8) -> &'static str {
        match code {
            TS => "ts",
            MP4_WHOLE_FILE => "mp4_whole_file",
            MP4_INCREMENTAL => "mp4_incremental",
            IMAGE => "image",
            // Code 0 is the zero-initialised value of `reader_mode`, so it
            // is what a player reports before its first source starts — and
            // what the legacy loop reports throughout, since it never stamps
            // the field. Any other value is a code this build doesn't know.
            _ => "unknown",
        }
    }
}

/// Lock-free media-player playout telemetry for one input, written by the
/// `ts` / `mp4` / `image` per-format players and read by the snapshot path.
///
/// Exists because the media player synthesises its own MPEG-TS from a local
/// file — `play_source()` returning `Ok(())` only means the demuxer/muxer
/// didn't error, not that usable video ever reached the wire (see
/// `docs/events-and-alarms.md` "Media Player Input"). `pacer_lateness_*`
/// is the closest signal the player itself can observe for "am I keeping up
/// with the file's own timeline": the input side is architecturally never
/// blocked by a slow downstream broadcast subscriber (see root `CLAUDE.md`
/// "Backpressure rule"), so this cannot see receiver-side decode stalls —
/// only whether the player's own OS-thread pacer (`run_paced_emitter`) is
/// falling behind the byte-rate schedule it computed for the file, which is
/// exactly what a bursty large-sample source (oversized IDR, VBR spike)
/// produces.
#[derive(Debug, Default)]
pub struct MediaPlayerStats {
    /// One of the [`media_player_state`] codes.
    pub state: AtomicU8,
    /// Index of the source currently (or most recently) playing within the
    /// input's playlist.
    pub current_source_index: AtomicU64,
    /// Video access units read from the container / muxed onto the wire.
    pub video_samples_read: AtomicU64,
    pub video_samples_emitted: AtomicU64,
    /// Audio access units read from the container / muxed onto the wire.
    pub audio_samples_read: AtomicU64,
    pub audio_samples_emitted: AtomicU64,
    /// Largest single compressed video access unit observed (bytes, pre-Annex-B
    /// expansion). The `MEDIA_PLAYER_BURSTY_MP4_ISSUE` failure mode correlates
    /// directly with this — a healthy 24 fps H.264 file's IDR is ~1 KB; the
    /// file that silently failed playout had a ~512 KB IDR.
    pub largest_video_sample_bytes: AtomicU64,
    /// Wall-clock millisecond timestamp ([`crate::util::time::now_us`] / 1000)
    /// of the last video / audio sample muxed onto the wire. `0` = none yet.
    pub last_video_emit_ms: AtomicU64,
    pub last_audio_emit_ms: AtomicU64,
    /// Current occupancy of the OS-thread pacer's bounded hand-off queue
    /// (`PACER_QUEUE_CAP`). Sustained values at capacity mean the producer
    /// is generating bundles faster than the pacer can drain them at the
    /// paced bitrate — the signature of a burst.
    pub pacer_queue_depth: AtomicU64,
    /// How far behind its computed wall-clock deadline the pacer's most
    /// recently emitted bundle was, in milliseconds. `0` when on schedule or
    /// running ahead.
    pub pacer_lateness_current_ms: AtomicU64,
    /// High-water-mark of [`Self::pacer_lateness_current_ms`] since the
    /// input started (or since the last `reset_peak`).
    pub pacer_lateness_max_ms: AtomicU64,
    /// Latch: is the pacer currently considered lagging (crossed the warn
    /// threshold and hasn't yet recovered below the clear threshold)? Mirrors
    /// the `signal_present` transition-latch shape used by `sdi_io`'s
    /// `sdi_signal_lost` / `sdi_signal_restored` pair.
    pub pacer_lagging: AtomicBool,
    /// Playback generation (Phase 3b). Increments once per committed
    /// transition (natural EOS, loop, or operator Next). The manager reads
    /// this to send a correct `expected_generation` on a `Next` command so a
    /// stale double-click is rejected rather than skipping twice. Stays 0
    /// under the legacy loop (which doesn't run the controller).
    pub generation: AtomicU64,
    /// Phase 5 transport: wall-clock millisecond timestamp
    /// ([`crate::util::time::now_us`] / 1000) at which the current source began
    /// playing. `0` before the first source starts. The snapshot derives
    /// elapsed-in-source from `now - this`, giving the UI a progress head that
    /// works for every source kind (elapsed is wall-based, not PTS-based).
    pub current_source_started_ms: AtomicU64,
    /// Phase 5 transport: total duration of the current source in milliseconds
    /// when known (MP4/MOV — read from the movie header at open). `0` = unknown
    /// (live TS, still image), which the UI renders as an indeterminate bar.
    pub current_source_duration_ms: AtomicU64,
    /// Phase 5 transport: readiness of the NEXT playlist item, evaluated when
    /// the current source starts. `0` = unknown / no next (tail of a
    /// non-looping playlist), `1` = ready (resolves + on disk), `2` = not ready
    /// (missing / unresolvable → a cut would hit dead air). Lets the UI warn
    /// before an operator `Next`.
    pub next_source_ready: AtomicU8,
    /// Phase 4 follow-up: which reader path drives the current source — see
    /// [`media_player_reader_mode`]. Stamped at each MP4 source start (whole-file
    /// vs incremental) and by the TS / image players.
    pub reader_mode: AtomicU8,
    /// Phase 7 audio-only: video presence of the current source. `0` = unknown
    /// (reset at each source start; the TS path leaves it here since it doesn't
    /// pre-parse), `1` = has video, `2` = audio-only (no video PID). Lets the
    /// UI badge an audio-only source and suppress video-progress expectations.
    pub current_source_has_video: AtomicU8,
    /// Phase 4 follow-up cache telemetry (MP4 only). Total cached items
    /// (whole-file demuxes + warm incremental readers), resident whole-file
    /// sample bytes, the byte budget (for a pressure %), and cumulative
    /// hits / misses across both caches. A looping file drives `cache_hits`
    /// upward each loop — the visible proof the loop-head prewarm is working.
    pub cache_entries: AtomicU64,
    pub cache_resident_bytes: AtomicU64,
    pub cache_max_bytes: AtomicU64,
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
}

impl MediaPlayerStats {
    /// Record a fresh pacer-lateness observation, updating the running
    /// high-water-mark. Called from the OS-thread pacer (`run_paced_emitter`)
    /// after every emitted bundle.
    pub fn record_pacer_lateness_ms(&self, late_ms: u64) {
        self.pacer_lateness_current_ms.store(late_ms, Ordering::Relaxed);
        self.pacer_lateness_max_ms.fetch_max(late_ms, Ordering::Relaxed);
    }

    /// Snapshot into the serialisable form the manager sees.
    pub fn snapshot(&self) -> crate::stats::models::MediaPlayerInputStats {
        let last_video_emit_ms = self.last_video_emit_ms.load(Ordering::Relaxed);
        let seconds_since_video = if last_video_emit_ms == 0 {
            None
        } else {
            let now_ms = crate::util::time::now_us() / 1000;
            Some(now_ms.saturating_sub(last_video_emit_ms) as f64 / 1000.0)
        };
        // Phase 5 transport: wall-based elapsed-in-source, known duration, and
        // next-source readiness. Elapsed is `now - started` so it advances for
        // every source kind; duration is `Some` only when the source told us.
        let started_ms = self.current_source_started_ms.load(Ordering::Relaxed);
        let current_source_elapsed_ms = if started_ms == 0 {
            None
        } else {
            let now_ms = crate::util::time::now_us() / 1000;
            Some(now_ms.saturating_sub(started_ms))
        };
        let dur_ms = self.current_source_duration_ms.load(Ordering::Relaxed);
        let current_source_duration_ms = (dur_ms != 0).then_some(dur_ms);
        let next_source_ready = match self.next_source_ready.load(Ordering::Relaxed) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        };
        let reader_mode =
            media_player_reader_mode::as_str(self.reader_mode.load(Ordering::Relaxed)).to_string();
        let current_source_has_video = match self.current_source_has_video.load(Ordering::Relaxed) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        };
        crate::stats::models::MediaPlayerInputStats {
            state: media_player_state::as_str(self.state.load(Ordering::Relaxed)).to_string(),
            current_source_index: self.current_source_index.load(Ordering::Relaxed),
            video_samples_read: self.video_samples_read.load(Ordering::Relaxed),
            video_samples_emitted: self.video_samples_emitted.load(Ordering::Relaxed),
            audio_samples_read: self.audio_samples_read.load(Ordering::Relaxed),
            audio_samples_emitted: self.audio_samples_emitted.load(Ordering::Relaxed),
            largest_video_sample_bytes: self.largest_video_sample_bytes.load(Ordering::Relaxed),
            seconds_since_video,
            pacer_queue_depth: self.pacer_queue_depth.load(Ordering::Relaxed),
            pacer_lateness_current_ms: self.pacer_lateness_current_ms.load(Ordering::Relaxed),
            pacer_lateness_max_ms: self.pacer_lateness_max_ms.load(Ordering::Relaxed),
            pacer_lagging: self.pacer_lagging.load(Ordering::Relaxed),
            generation: self.generation.load(Ordering::Relaxed),
            current_source_elapsed_ms,
            current_source_duration_ms,
            next_source_ready,
            reader_mode,
            current_source_has_video,
            cache_entries: self.cache_entries.load(Ordering::Relaxed),
            cache_resident_bytes: self.cache_resident_bytes.load(Ordering::Relaxed),
            cache_max_bytes: self.cache_max_bytes.load(Ordering::Relaxed),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod media_player_stats_tests {
    use super::*;

    #[test]
    fn record_pacer_lateness_tracks_high_water_mark() {
        let stats = MediaPlayerStats::default();
        stats.record_pacer_lateness_ms(10);
        stats.record_pacer_lateness_ms(300);
        stats.record_pacer_lateness_ms(50);
        let snap = stats.snapshot();
        assert_eq!(snap.pacer_lateness_current_ms, 50, "current tracks the latest observation");
        assert_eq!(snap.pacer_lateness_max_ms, 300, "max is the high-water-mark, not the latest");
    }

    #[test]
    fn seconds_since_video_is_none_before_first_emit() {
        let stats = MediaPlayerStats::default();
        assert_eq!(stats.snapshot().seconds_since_video, None);
    }

    #[test]
    fn seconds_since_video_is_some_after_first_emit() {
        // `now_us()` reads a `OnceLock` epoch that only `main()` initializes;
        // the test binary never calls it, so `now_us()` is otherwise always
        // 0 here (harmless in production — `main()` sets it before anything
        // else runs). Idempotent, so safe alongside other tests. A short
        // real sleep after init guarantees a non-zero elapsed reading —
        // otherwise `now_us()` could legitimately still be 0 microseconds
        // after `init_epoch()`, colliding with the "unset" sentinel below.
        crate::util::time::init_epoch();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let stats = MediaPlayerStats::default();
        let now_ms = crate::util::time::now_us() / 1000;
        stats.last_video_emit_ms.store(now_ms, Ordering::Relaxed);
        let snap = stats.snapshot();
        assert!(snap.seconds_since_video.is_some());
        assert!(snap.seconds_since_video.unwrap() < 1.0, "should be near-zero right after emit");
    }

    #[test]
    fn state_round_trips_through_snapshot() {
        let stats = MediaPlayerStats::default();
        assert_eq!(stats.snapshot().state, "starting");
        stats.state.store(media_player_state::PLAYING, Ordering::Relaxed);
        assert_eq!(stats.snapshot().state, "playing");
        stats.state.store(media_player_state::STALLED, Ordering::Relaxed);
        assert_eq!(stats.snapshot().state, "stalled");
    }
}

/// The inputs a flow has on air: its active input, or on an assembled flow
/// every input its assembler plays from. Read by the flow's SRT stats
/// pollers, through [`SrtInputStats::count_recv_drops`], to tell whether a
/// drop is the flow's. Written on the control plane only — by
/// [`FlowStatsAccumulator::set_active_input_id`], by `FlowRuntime::start`
/// from the plan before the inputs start, and by the assembler
/// (`crate::engine::ts_assembler`) — and read without a lock.
#[derive(Default)]
pub struct OnAirInputs {
    /// The flow's active input; empty while it has none.
    active: ArcSwap<String>,
    /// What an assembled flow plays from. `None` on a passthrough flow,
    /// whose one input on air is `active`.
    assembled: ArcSwapOption<AssembledOnAir>,
}

/// What an assembled flow plays from, as its assembler publishes it on every
/// change to the plan or to a Switch slot's leg.
#[derive(Default)]
pub struct AssembledOnAir {
    /// Each Pid / Essence slot's source and each Switch slot's current leg
    /// (a Take, a PES-aligned commit, a splice timeout).
    pub inputs: BTreeSet<String>,
    /// The legs behind each Hitless slot. Only the one its merger is
    /// forwarding is on air, the primary or, after a failover, the backup:
    /// the other is a warm standby. A seq-aware merger keeps the primary on
    /// air while it merges, on `upstream_seq`, which no SRT input stamps —
    /// validation refuses SRT legs on such a slot, and should one reach it
    /// anyway the merger falls back to primary preference, and fails over
    /// like one.
    pub hitless: Vec<crate::engine::ts_assembler::HitlessLegs>,
}

impl OnAirInputs {
    pub fn contains(&self, input_id: &str) -> bool {
        match &*self.assembled.load() {
            Some(on_air) => {
                on_air.inputs.contains(input_id)
                    || on_air.hitless.iter().any(|legs| legs.on_air() == input_id)
            }
            None => self.active.load().as_str() == input_id,
        }
    }

    fn set_active(&self, input_id: &str) {
        self.active.store(Arc::new(input_id.to_string()));
    }

    pub fn set_assembled(&self, on_air: AssembledOnAir) {
        self.assembled.store(Some(Arc::new(on_air)));
    }
}

/// The SRT input loss a flow counts as its own, each packet polled while its
/// input was on air: the SRT too-late drops, split by whether the flow's
/// sequence-gap count (`input_loss`) has them too, and the sequence gaps of a
/// merged SMPTE 2022-7 pair that SRT did not drop. Shared by every
/// [`SrtInputStats`] of the flow. Every counter only grows for the life of
/// the flow, so neither a Take nor a removed input takes back a loss, and a
/// standby's earlier loss never arrives with a cut to it.
#[derive(Default)]
struct SrtOnAirDrops {
    /// Drops nothing else in the flow counts: a raw-TS input's, which carry no
    /// sequence the edge can see, and a SMPTE 2022-7 input's, whose merged
    /// stream is not gap-counted.
    gapless: AtomicU64,
    /// Drops on RTP-framed single-socket and bonded inputs. The recv loop
    /// counts each of these as an RTP sequence gap in `input_loss` as well.
    gapped: AtomicU64,
    /// Not SRT drops: what a merged SMPTE 2022-7 pair lost that its legs'
    /// drops do not explain — seqs missing from both legs upstream of SRT
    /// ([`SrtPair`]). Sequence-gap loss, reported like a single-socket
    /// input's `input_loss`; the pair's receive loop counts no gaps there.
    pair_gaps: AtomicU64,
}

/// Which socket of an SRT input a stats poller reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SrtInputSocket {
    /// The only socket of a single-socket input.
    Only,
    /// Leg 1 of a SMPTE 2022-7 input: the input's own config.
    Leg1,
    /// Leg 2 of a SMPTE 2022-7 input: its `redundancy` block.
    Leg2,
}

/// What a SMPTE 2022-7 SRT input's receive loop tells its stats pollers, so
/// they count the packets the pair lost rather than its legs' drops. A packet
/// one leg drops is no loss while the other leg delivers it.
///
/// When the legs merge ([`HitlessMerger`], or with `path_differential_ms` a
/// [`BufferedHitlessMerger`] holding each packet), the pair's loss is what
/// the merger counts, and the pollers name each lost packet's cause from the
/// legs' own too-late drops (`PairLedger`). Two kinds:
///
/// - seqs that left the merger's window with neither leg delivering them
///   ([`HitlessMerger::lost`]), and behind a hold the seqs a leg delivered
///   only once the hold had released past them: loss whatever caused it.
///   The part both legs' libsrt drop counters explain is SRT's, counted as
///   drops (`srt_recv_dropped`, whose remedy is more latency); the rest was
///   missing upstream of SRT on both legs, or came too late for the hold,
///   counted as sequence-gap loss (the generic `packet_loss`);
/// - seqs a re-anchor of the window jumped over ([`HitlessMerger::skipped`]):
///   a burst both legs lost, or nothing at all when the source restarted on
///   a new ISN, which the sequence numbers alone cannot tell apart. Counted
///   only as far as the legs' drops confirm them, as SRT's; the rest is no
///   loss.
///
/// A loss that leaves neither leg connected restarts the merger, which then
/// counts the seqs still unfilled in its window as lost — nothing will fill
/// them now — and the receive loop settles what waits for polls
/// ([`SrtInputStats::settle_pair_loss`]). A merger that goes with its input
/// (a stop, a removal, an edit applied in place) counts nothing of its
/// window: its legs were up, and the gaps there were still being filled.
///
/// [`HitlessMerger`]: crate::redundancy::merger::HitlessMerger
/// [`BufferedHitlessMerger`]: crate::redundancy::merger::BufferedHitlessMerger
/// [`HitlessMerger::lost`]: crate::redundancy::merger::HitlessMerger::lost
/// [`HitlessMerger::skipped`]: crate::redundancy::merger::HitlessMerger::skipped
#[derive(Default)]
pub struct SrtPair {
    /// Set while the payload is RTP: the legs then merge on the RTP sequence
    /// number, and what the pair lost is what neither leg delivered.
    merged: AtomicBool,
    /// Packets neither leg delivered, as the merger counted them, that no
    /// poll has taken yet.
    unpolled_lost: AtomicU64,
    /// Seqs re-anchors skipped, and the re-anchors, as the merger counted
    /// them, that no poll has taken yet: the re-anchors above
    /// [`SKIPPED_RESETS_SHIFT`], the seqs below. One atomic, so a poll takes
    /// a re-anchor and the seqs it skipped together.
    unpolled_skipped: AtomicU64,
    /// Raw TS carries no sequence the legs share, so they fail over instead
    /// of merging and what reaches air is one leg's packets: set while that
    /// is leg 2. Its drops are then the pair's.
    forwarding_leg2: AtomicBool,
    /// The legs' pollers' account of a merged pair's loss. Taken by those
    /// pollers once a second each, never by the receive loop, whose per-packet
    /// hand-off goes through the atomics above.
    ledger: Mutex<PairLedger>,
}

/// What of a merger's counts a receive loop has handed its [`SrtPair`] (see
/// [`SrtPair::hand_off`]).
#[derive(Default)]
pub struct MergerHandoff {
    lost: u64,
    skipped: u64,
    resets: u64,
}

impl SrtPair {
    /// Called on each detection of the payload format.
    pub fn set_merged(&self, merged: bool) {
        self.merged.store(merged, Ordering::Relaxed);
    }

    /// Hand the pair what `merger` counted since the previous call: seqs that
    /// left its window unfilled (and, behind a hold, seqs it could not
    /// release in order), seqs re-anchors skipped, and the re-anchors.
    /// Called per merged packet: three compares, and an atomic add only when
    /// a count moved, which is rare.
    #[inline]
    pub fn hand_off(
        &self,
        merger: &impl crate::redundancy::merger::LossCounts,
        handed: &mut MergerHandoff,
    ) {
        let lost = merger.lost();
        if lost != handed.lost {
            self.unpolled_lost.fetch_add(lost - handed.lost, Ordering::Relaxed);
            handed.lost = lost;
        }
        let (skipped, resets) = (merger.skipped(), merger.resets());
        if skipped != handed.skipped || resets != handed.resets {
            let packed = (skipped - handed.skipped)
                + ((resets - handed.resets) << SKIPPED_RESETS_SHIFT);
            self.unpolled_skipped.fetch_add(packed, Ordering::Relaxed);
            (handed.skipped, handed.resets) = (skipped, resets);
        }
    }

    /// Both legs are lost: count what the pair lost that waits for polls,
    /// as `(srt_drops, upstream_gaps)` ([`PairLedger::settle`]). Nothing
    /// unless the legs merged.
    fn settle(&self) -> (u64, u64) {
        if !self.merged.load(Ordering::Relaxed) {
            return (0, 0);
        }
        let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        let packed = self.unpolled_skipped.swap(0, Ordering::Relaxed);
        let skipped = Skipped {
            seqs: packed & ((1 << SKIPPED_RESETS_SHIFT) - 1),
            reanchored: packed >> SKIPPED_RESETS_SHIFT > 0,
        };
        let lost = self.unpolled_lost.swap(0, Ordering::Relaxed);
        ledger.settle(lost, skipped)
    }

    /// Called on each raw-TS failover, never per packet.
    pub fn set_forwarding_leg2(&self, leg2: bool) {
        self.forwarding_leg2.store(leg2, Ordering::Relaxed);
    }

    /// What a poll of one leg that found `drops` new too-late drops on its
    /// socket, and `delivered` packets delivered since its previous poll,
    /// counts as the pair's loss, as `(srt_drops, upstream_gaps)`. When the
    /// legs merge, the merger's counts matched against both legs' drops
    /// ([`PairLedger::poll`]); else the leg's drops while it is the one on
    /// air. `other_connected` says whether the other leg's socket is up.
    fn lost_at_poll(
        &self,
        leg2: bool,
        drops: u64,
        delivered: u64,
        other_connected: bool,
    ) -> (u64, u64) {
        if self.merged.load(Ordering::Relaxed) {
            // Taken under the lock, so what a poll takes is matched in the
            // order the two legs' polls take it.
            let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
            let packed = self.unpolled_skipped.swap(0, Ordering::Relaxed);
            let skipped = Skipped {
                seqs: packed & ((1 << SKIPPED_RESETS_SHIFT) - 1),
                reanchored: packed >> SKIPPED_RESETS_SHIFT > 0,
            };
            let lost = self.unpolled_lost.swap(0, Ordering::Relaxed);
            ledger.poll(usize::from(leg2), drops, delivered, other_connected, lost, skipped)
        } else if self.forwarding_leg2.load(Ordering::Relaxed) == leg2 {
            (drops, 0)
        } else {
            (0, 0)
        }
    }
}

/// Where [`SrtPair::unpolled_skipped`] keeps its re-anchor count: 2^48 seqs
/// between two polls is out of reach, and 2^16 re-anchors between two polls
/// all but so.
const SKIPPED_RESETS_SHIFT: u32 = 48;

/// How long a leg's too-late drops wait to be matched to the pair's loss: at
/// least this many of the leg's own polls …
const PAIR_DROP_MIN_POLLS: u32 = 2;
/// … and until either leg has delivered this many packets since. The merger
/// counts a seq lost only once its window has moved past it — the SRT pair's
/// [`crate::redundancy::merger::REORDER_WINDOW`] seqs later, about 0.2 s at
/// 50 Mbps but ten seconds at 1 Mbps — while libsrt counts its drop at once.
/// Half a window more absorbs the legs' skew. Either leg, because the window
/// moves with the pair's newest seq: a leg delivering little, or nothing,
/// while the other carries the stream has its drops matched, or expired, as
/// the window passes them, not after a window of its own packets.
const PAIR_DROP_MIN_DELIVERED: u64 = crate::redundancy::merger::REORDER_WINDOW as u64 * 3 / 2;
/// … but no more than this many of the leg's polls, whatever the legs
/// delivered: five minutes, a merger window and a half at 5 packets a
/// second. Only a pair that slow, both legs together, waits this out, so
/// held this long a drop is matched only against loss within the same
/// window and a half of the pair's packets as at any rate. It was 30 polls
/// counted against the leg's own packets, which below about 34 packets a
/// second expired a drop before the merger counted its seq: every shared
/// too-late drop was then named an upstream gap (`packet_loss`, "look
/// upstream", where `srt_recv_dropped` says "raise latency"), and a
/// re-anchor's last window of skipped seqs, which leave the window as late,
/// went unconfirmed. Below 5 packets a second that can still happen.
const PAIR_DROP_MAX_POLLS: u32 = 300;
/// How many polls of each connected leg the pair's loss waits for that leg's
/// drops. libsrt counts a drop when the leg plays the packet after it, so
/// two legs of different latency count one shared burst up to their latency
/// difference apart — 180 ms for 120 and 300 ms — and the merger counts a
/// re-anchor's skipped seqs as soon as the faster leg plays past them: a
/// leg's drops for the pair's loss can come a poll after the loss was
/// taken. Two of its polls cover a difference of up to a second.
const PAIR_LOSS_WAIT_POLLS: u8 = 2;
/// The most polls of either leg the pair's loss waits, whatever the other
/// leg does: a leg whose cache stays up while its poller stops polling would
/// otherwise hold the loss back for good, and one waiting entry more for
/// every poll of the other leg that took loss. Ten of either leg's polls is
/// about ten seconds, five times the wait of two pollers that both poll.
const PAIR_LOSS_MAX_WAIT_POLLS: u8 = 10;

/// The legs' too-late drops and the merged pair's loss, as the legs' pollers
/// match them up. libsrt counts a drop when it gives up on the packet; the
/// merger counts an unfilled seq lost only when it leaves the window, later,
/// and a re-anchor's skipped seqs as it jumps, while the slower leg may not
/// have played past them yet; and the two legs' pollers read their sockets at
/// different moments. So each side waits for the other, boundedly:
///
/// - a leg's drops wait in [`LegDrops`] for the pair's loss they explain,
///   for a merger window and a half of either leg's packets and two of its
///   own polls ([`PAIR_DROP_MIN_DELIVERED`], [`PAIR_DROP_MIN_POLLS`]) at
///   least, 300 of its polls at most ([`PAIR_DROP_MAX_POLLS`]), then expire
///   — a drop the sibling leg covered is no loss, and must not stay to name
///   a later gap SRT's;
/// - the pair's loss waits for two polls of each connected leg
///   ([`PAIR_LOSS_WAIT_POLLS`]), and never more than ten of either leg's
///   ([`PAIR_LOSS_MAX_WAIT_POLLS`]), matched at every poll meanwhile. A
///   failed stats read is a poll of its leg that found and delivered
///   nothing. What the drops have not explained by then is an upstream gap
///   if the merger lost it, and nothing if a re-anchor skipped it: a source
///   that restarted made libsrt drop nothing.
///
/// The legs that can explain loss are the ones delivering — connected, and
/// their delivered count moved at their latest poll. A leg that delivers
/// nothing drops nothing either, so its empty count says nothing about what
/// the other lost. A seq is SRT's when every delivering leg dropped one: the
/// smaller of their pending drops, or the only delivering leg's. Loss the
/// merger counted is matched before skipped seqs, oldest first: it is loss
/// either way, so a drop is better spent on it than on confirming a
/// restart as a burst. Skipped seqs are matched only with drops polled no
/// earlier than the poll before their re-anchor was taken: a burst's drops
/// come with the jump on the leg that plays it first and after it on the
/// other, so a drop from before that — one the sibling leg covered — cannot
/// make a restart a burst. Every lost seq is counted once, as one or the
/// other, and every counter only grows.
///
/// Libsrt's counters name no seq, so the matching is by count and by
/// moment, and two events whose drops and loss land within the same couple
/// of polls (the two-to-four seconds a loss waits for both legs' drops) can
/// be told apart only by those: a drop the sibling covered can name an
/// upstream gap beside it SRT's, or the reverse, and a re-anchor taken in
/// those polls can be confirmed as a burst by drops pending for other loss
/// — over-counting a source restart by at most the drops pending then. The
/// total of what the pair lost is right whatever the labels.
///
/// When both legs are lost no poll may come again: the receive loop settles
/// what waits ([`Self::settle`]), so loss is never left unpublished on an
/// input whose source does not return.
#[derive(Default)]
struct PairLedger {
    legs: [LegDrops; 2],
    /// The pair's loss, as polls took it, not yet explained or expired;
    /// oldest first.
    waiting: std::collections::VecDeque<WaitingLoss>,
    /// Per leg, the first poll whose drops can confirm the latest
    /// re-anchor's skipped seqs. Those the window held behind its new anchor
    /// leave it unfilled up to a window of packets later — ten seconds at
    /// 1 Mbps — and are confirmed from the same polls as the rest.
    reanchor_since: [u64; 2],
}

/// The seqs re-anchors skipped that one poll took.
struct Skipped {
    seqs: u64,
    /// Whether a re-anchor happened since the previous poll; else `seqs` are
    /// the latest one's, leaving the window.
    reanchored: bool,
}

/// The pair's loss one poll took, as far as no drops have explained it yet.
struct WaitingLoss {
    /// Seqs the merger counted lost.
    lost: u64,
    /// Seqs re-anchors skipped.
    skipped: u64,
    /// Polls of each leg since it was taken.
    polls: [u8; 2],
    /// Per leg, the first of its polls ([`LegDrops::polls`]) whose drops can
    /// confirm `skipped`: the one before its re-anchor was taken.
    since: [u64; 2],
}

impl PairLedger {
    /// One poll of leg `leg` (0 or 1): add its new drops and delivered
    /// packets, take the pair's new loss and skipped seqs, and return
    /// `(srt_drops, upstream_gaps)` to count.
    fn poll(
        &mut self,
        leg: usize,
        drops: u64,
        delivered: u64,
        other_connected: bool,
        new_lost: u64,
        new_skipped: Skipped,
    ) -> (u64, u64) {
        let other = 1 - leg;
        self.legs[leg].poll(delivered);
        if drops > 0 {
            let found = FoundDrops { drops, poll: self.legs[leg].polls, delivered: self.delivered() };
            self.legs[leg].found.push_back(found);
        }
        if !other_connected {
            // Gone, or never connected: nothing of its to match or wait for.
            self.legs[other].disconnected();
        }
        for waiting in &mut self.waiting {
            waiting.polls[leg] = waiting.polls[leg].saturating_add(1);
        }
        if new_skipped.reanchored {
            self.reanchor_since = [0, 1].map(|l| self.legs[l].polls.saturating_sub(1));
        }
        if new_lost > 0 || new_skipped.seqs > 0 {
            self.waiting.push_back(WaitingLoss {
                lost: new_lost,
                skipped: new_skipped.seqs,
                polls: [0; 2],
                since: self.reanchor_since,
            });
        }

        let delivering = [self.legs[0].delivering, self.legs[1].delivering];
        let mut srt = 0;
        // What the merger counted, against every drop still pending.
        let lost: u64 = self.waiting.iter().map(|w| w.lost).sum();
        if lost > 0 {
            let mut matched = self.explained(delivering, [0, 0]).min(lost);
            self.take(delivering, [0, 0], matched);
            srt += matched;
            for waiting in &mut self.waiting {
                let part = waiting.lost.min(matched);
                waiting.lost -= part;
                matched -= part;
            }
        }
        // What re-anchors skipped, against the drops polled since.
        for i in 0..self.waiting.len() {
            let (skipped, since) = (self.waiting[i].skipped, self.waiting[i].since);
            if skipped == 0 {
                continue;
            }
            let matched = self.explained(delivering, since).min(skipped);
            self.take(delivering, since, matched);
            self.waiting[i].skipped -= matched;
            srt += matched;
        }

        let connected = if leg == 0 { [true, other_connected] } else { [other_connected, true] };
        let mut upstream = 0;
        self.waiting.retain(|waiting| {
            let waited = (0..2).all(|l| waiting.polls[l] >= PAIR_LOSS_WAIT_POLLS || !connected[l])
                || waiting.polls.iter().any(|&p| p >= PAIR_LOSS_MAX_WAIT_POLLS);
            if waited {
                // Skipped seqs no drop confirmed were no loss.
                upstream += waiting.lost;
            }
            !waited && (waiting.lost > 0 || waiting.skipped > 0)
        });
        let delivered = self.delivered();
        self.legs[leg].expire(delivered);
        (srt, upstream)
    }

    /// Both legs' packets delivered so far.
    fn delivered(&self) -> [u64; 2] {
        [self.legs[0].delivered, self.legs[1].delivered]
    }

    /// Both legs are lost, so neither may poll again — not if the source
    /// never returns. Take the pair's new loss and skipped seqs as a poll
    /// would, and count what waits now rather than at polls that may never
    /// come, as `(srt_drops, upstream_gaps)`. Each leg's drops held are all
    /// it will show, and a leg that had not polled since the loss shows none
    /// of it, so a loss is SRT's as far as either leg's drops explain it —
    /// what the other leg's poll would have done had it found that leg gone.
    /// The rest is an upstream gap if the merger lost it, and nothing if a
    /// re-anchor skipped it. The legs' drops go with their sockets.
    fn settle(&mut self, new_lost: u64, new_skipped: Skipped) -> (u64, u64) {
        if new_skipped.reanchored {
            self.reanchor_since = [0, 1].map(|l| self.legs[l].polls.saturating_sub(1));
        }
        if new_lost > 0 || new_skipped.seqs > 0 {
            self.waiting.push_back(WaitingLoss {
                lost: new_lost,
                skipped: new_skipped.seqs,
                polls: [0; 2],
                since: self.reanchor_since,
            });
        }
        let either = |legs: &[LegDrops; 2], since: [u64; 2]| {
            legs[0].pending_since(since[0]).max(legs[1].pending_since(since[1]))
        };
        let (mut srt, mut upstream) = (0, 0);
        let lost: u64 = self.waiting.iter().map(|w| w.lost).sum();
        let matched = either(&self.legs, [0, 0]).min(lost);
        srt += matched;
        upstream += lost - matched;
        for l in 0..2 {
            self.legs[l].take_since(0, matched.min(self.legs[l].pending_since(0)));
        }
        for waiting in std::mem::take(&mut self.waiting) {
            let matched = either(&self.legs, waiting.since).min(waiting.skipped);
            srt += matched;
            for l in 0..2 {
                let since = waiting.since[l];
                self.legs[l].take_since(since, matched.min(self.legs[l].pending_since(since)));
            }
        }
        for leg in &mut self.legs {
            leg.disconnected();
        }
        (srt, upstream)
    }

    /// The pair's loss the delivering legs' drops polled from `since` on
    /// explain: every delivering leg dropped that many.
    fn explained(&self, delivering: [bool; 2], since: [u64; 2]) -> u64 {
        let pending = |l: usize| self.legs[l].pending_since(since[l]);
        match delivering {
            [true, true] => pending(0).min(pending(1)),
            [true, false] => pending(0),
            [false, true] => pending(1),
            [false, false] => 0,
        }
    }

    /// Take `n` drops polled from `since` on from each delivering leg.
    fn take(&mut self, delivering: [bool; 2], since: [u64; 2], n: u64) {
        for l in 0..2 {
            if delivering[l] {
                self.legs[l].take_since(since[l], n);
            }
        }
    }
}

/// One leg's too-late drops not yet matched to the pair's loss, as each of
/// its polls found them. Each poll's drops expire once they have waited
/// [`PAIR_DROP_MIN_POLLS`] of the leg's polls and [`PAIR_DROP_MIN_DELIVERED`]
/// of either leg's packets, or [`PAIR_DROP_MAX_POLLS`] of its polls: so a
/// leg holds at most that many entries, one per poll.
#[derive(Default)]
struct LegDrops {
    /// Drops not yet matched, by the poll that found them; oldest first.
    found: std::collections::VecDeque<FoundDrops>,
    /// The leg's polls, and the packets it delivered, so far.
    polls: u64,
    delivered: u64,
    /// Whether the leg delivered a packet between its two latest polls, so
    /// that its drops can explain the pair's loss.
    delivering: bool,
}

/// Drops one poll of a leg found.
struct FoundDrops {
    drops: u64,
    /// That poll ([`LegDrops::polls`]), and both legs' delivered counts then.
    poll: u64,
    delivered: [u64; 2],
}

impl LegDrops {
    /// A poll of the leg that found `delivered` packets delivered since its
    /// previous one; the caller files the drops it found.
    fn poll(&mut self, delivered: u64) {
        self.polls += 1;
        self.delivered = self.delivered.saturating_add(delivered);
        self.delivering = delivered > 0;
    }

    /// Pending drops found by poll `since` or later.
    fn pending_since(&self, since: u64) -> u64 {
        self.found.iter().filter(|f| f.poll >= since).map(|f| f.drops).sum()
    }

    /// Take `n` (at most [`Self::pending_since`]) of the drops found by
    /// poll `since` or later, oldest first.
    fn take_since(&mut self, since: u64, mut n: u64) {
        for found in self.found.iter_mut().filter(|f| f.poll >= since) {
            let part = found.drops.min(n);
            found.drops -= part;
            n -= part;
            if n == 0 {
                break;
            }
        }
        self.found.retain(|f| f.drops > 0);
    }

    /// The leg's socket is gone: its drops and its delivering go with it.
    /// Its poll count stays, which pair loss waiting for it refers to.
    fn disconnected(&mut self) {
        self.found.clear();
        self.delivering = false;
    }

    /// Expire the drops that have waited long enough, `delivered` being
    /// both legs' delivered counts now.
    fn expire(&mut self, delivered: [u64; 2]) {
        let polls = self.polls;
        self.found.retain(|f| {
            let waited = polls - f.poll;
            let passed = (0..2).map(|l| delivered[l].saturating_sub(f.delivered[l])).max();
            waited < u64::from(PAIR_DROP_MAX_POLLS)
                && (waited < u64::from(PAIR_DROP_MIN_POLLS)
                    || passed.unwrap_or(0) < PAIR_DROP_MIN_DELIVERED)
        });
    }
}

/// Receiver-side libsrt telemetry for one SRT input, keyed by `input_id` in
/// [`FlowStatsAccumulator::srt_input_stats`]. Every input of a flow runs at
/// once (warm passive), so each SRT input's stats poller writes its own
/// entry: with one flow-wide cache a warm standby's RTT, reconnects and drops
/// landed on the on-air input.
///
/// Registered by `crate::engine::input_srt::spawn_srt_input` for every SRT
/// input, dropped by `crate::engine::flow::FlowRuntime::remove_input`.
pub struct SrtInputStats {
    input_id: String,
    /// Latest libsrt stats of a single-socket input's connection, or of leg 1
    /// of a SMPTE 2022-7 input. Written by
    /// `crate::srt::connection::spawn_srt_stats_poller`, cleared while the
    /// socket reconnects.
    pub leg: Arc<watch::Sender<Option<SrtLegStats>>>,
    /// Leg 2 of a SMPTE 2022-7 input, as `leg` is leg 1. Each leg's own
    /// too-late drops are in its stats' `pkt_recv_drop_total` only.
    pub leg2: Arc<watch::Sender<Option<SrtLegStats>>>,
    /// How a SMPTE 2022-7 input's legs lose packets.
    pub pair: SrtPair,
    /// Latest group stats of a bonded input. Written by the group stats
    /// pollers, cleared while the group reconnects.
    pub bonding: Arc<watch::Sender<Option<SrtBondingStats>>>,
    /// Packets the receiver dropped because they missed the TSBPD deadline
    /// (libsrt `pktRcvDropTotal`; on a bonded input the group's own count of
    /// packets no member delivered; on a SMPTE 2022-7 input the share of
    /// what the pair lost that both legs dropped, see [`SrtPair`]), summed
    /// across reconnects since the input started, on air or not. libsrt
    /// skips them and delivers the next packet, so nothing downstream can
    /// see them.
    recv_dropped: AtomicU64,
    /// The share of `recv_dropped` counted against the flow, polled while the
    /// input was on air.
    on_air_dropped: AtomicU64,
    /// Set once the payload is detected as RTP. A dropped packet then also
    /// leaves a gap in the RTP sequence, which `input_loss` has counted
    /// already. Never set on a SMPTE 2022-7 input: its receive loop counts
    /// no gaps, the pair's loss reaching the flow through [`SrtPair`] alone,
    /// as drops and pair gaps.
    pub rtp_framed: AtomicBool,
    on_air: Arc<OnAirInputs>,
    flow_dropped: Arc<SrtOnAirDrops>,
}

impl SrtInputStats {
    /// Count what a stats poll of `socket` that found `delta` new too-late
    /// drops on it, and `delivered` packets delivered since its previous poll
    /// (`pktRecvUniqueTotal`), makes of them: all of them on a single-socket
    /// input, the pair's loss on a leg of a SMPTE 2022-7 input ([`SrtPair`]),
    /// as drops and as pair gaps.
    pub fn count_socket_drops(&self, socket: SrtInputSocket, delta: u64, delivered: u64) {
        let (dropped, gaps) = match socket {
            SrtInputSocket::Only => (delta, 0),
            SrtInputSocket::Leg1 => {
                let other_connected = self.leg2.borrow().is_some();
                self.pair.lost_at_poll(false, delta, delivered, other_connected)
            }
            SrtInputSocket::Leg2 => {
                let other_connected = self.leg.borrow().is_some();
                self.pair.lost_at_poll(true, delta, delivered, other_connected)
            }
        };
        if dropped > 0 {
            self.count_recv_drops(dropped);
        }
        if gaps > 0 && self.on_air.contains(&self.input_id) {
            self.flow_dropped.pair_gaps.fetch_add(gaps, Ordering::Relaxed);
        }
    }

    /// A SMPTE 2022-7 input has lost both legs, its merger restarted and its
    /// counts handed to [`Self::pair`]: count the pair's loss still waiting
    /// for its legs' polls now, as drops and as pair gaps, since neither leg
    /// may poll again — not if the source never returns, which left it
    /// unpublished for good.
    pub fn settle_pair_loss(&self) {
        let (dropped, gaps) = self.pair.settle();
        if dropped > 0 {
            self.count_recv_drops(dropped);
        }
        if gaps > 0 && self.on_air.contains(&self.input_id) {
            self.flow_dropped.pair_gaps.fetch_add(gaps, Ordering::Relaxed);
        }
    }

    /// Count `delta` new too-late drops, as a stats poll reads them: always on
    /// this input, and on the flow too when the input is on air at that
    /// moment. A poll's delta covers the second since the previous one, so
    /// drops in the second before a Take or a Hitless failover land on
    /// whichever side of it the poll falls.
    pub fn count_recv_drops(&self, delta: u64) {
        self.recv_dropped.fetch_add(delta, Ordering::Relaxed);
        if !self.on_air.contains(&self.input_id) {
            return;
        }
        self.on_air_dropped.fetch_add(delta, Ordering::Relaxed);
        let flow = if self.rtp_framed.load(Ordering::Relaxed) {
            &self.flow_dropped.gapped
        } else {
            &self.flow_dropped.gapless
        };
        flow.fetch_add(delta, Ordering::Relaxed);
    }

    pub fn recv_dropped(&self) -> u64 {
        self.recv_dropped.load(Ordering::Relaxed)
    }

    /// Negotiated receiver latency and RTT, for the `srt_recv_dropped`
    /// reason's hint: the higher of a SMPTE 2022-7 input's two legs'. libsrt's
    /// group stats carry neither (`bstatsSocket` zeroes them), so a bonded
    /// input reads the highest of its connected members'.
    fn latency_and_rtt(&self) -> Option<(i32, f64)> {
        let (leg, leg2) = (self.leg.borrow(), self.leg2.borrow());
        let legs = leg
            .as_ref()
            .into_iter()
            .chain(leg2.as_ref())
            .map(|s| (s.ms_recv_tsbpd_delay, s.rtt_ms))
            .reduce(|(l, r), (ml, mr)| (l.max(ml), r.max(mr)));
        if legs.is_some() {
            return legs;
        }
        let bonding = self.bonding.borrow();
        bonding
            .as_ref()?
            .members
            .iter()
            .filter(|m| m.socket_status == "connected")
            .map(|m| (m.stats.ms_recv_tsbpd_delay, m.stats.rtt_ms))
            .reduce(|(l, r), (ml, mr)| (l.max(ml), r.max(mr)))
    }
}

/// An input's buffered 2022-7 merger stats, published on its flow's stats
/// under the input's id while this is held, and withdrawn when it drops: a
/// receive loop holds it while its merger runs, so an input stopped,
/// removed or swapped in place for one without the merger takes its card
/// with it. A successor published under the same id first keeps its own.
pub struct BufferedHitlessPublication {
    flow: Arc<FlowStatsAccumulator>,
    input_id: String,
    stats: Arc<crate::redundancy::merger::BufferedHitlessStats>,
}

impl BufferedHitlessPublication {
    /// Publish `stats` as `input_id`'s on `flow`.
    pub fn new(
        flow: &Arc<FlowStatsAccumulator>,
        input_id: &str,
        stats: Arc<crate::redundancy::merger::BufferedHitlessStats>,
    ) -> Self {
        flow.buffered_hitless_stats
            .insert(input_id.to_string(), stats.clone());
        Self { flow: flow.clone(), input_id: input_id.to_string(), stats }
    }
}

impl Drop for BufferedHitlessPublication {
    fn drop(&mut self) {
        self.flow
            .buffered_hitless_stats
            .remove_if(&self.input_id, |_, published| Arc::ptr_eq(published, &self.stats));
    }
}

/// Per-flow atomic counters for a single media flow (one input, N outputs).
///
/// Holds input-side counters (`input_packets`, `input_bytes`, `input_loss`,
/// `fec_recovered`, `redundancy_switches`) as lock-free [`AtomicU64`] values,
/// plus a [`DashMap`] of per-output [`OutputStatsAccumulator`] instances keyed
/// by output ID. This allows each output's hot path to update its own counters
/// independently without contention on a shared lock.
pub struct FlowStatsAccumulator {
    pub flow_id: String,
    pub flow_name: String,
    /// Active input's transport type (e.g. `"srt"`, `"rtp"`). Stored behind
    /// an `RwLock` so it can be rewritten when the active input switches —
    /// the snapshot path reads it into `InputStats.input_type`.
    pub input_type: std::sync::RwLock<String>,
    pub started_at: Instant,
    // Input counters
    pub input_packets: AtomicU64,
    pub input_bytes: AtomicU64,
    pub input_loss: AtomicU64,
    pub input_filtered: AtomicU64,
    pub fec_recovered: AtomicU64,
    pub redundancy_switches: AtomicU64,
    /// Cumulative source-side timing-field discontinuities observed
    /// in the ingress stream — file-loop boundaries on upstream
    /// senders (e.g. ffmpeg `-stream_loop -1 -c copy`), encoder
    /// restarts, decoder reseats. Aggregated across PCR + PTS + DTS
    /// jumps > 500 ms; individual per-code events still ride the
    /// events feed (`source_pcr_discontinuity` /
    /// `source_pts_discontinuity` / `source_dts_discontinuity`) for
    /// the operator. The counter is the running total so the manager
    /// UI's flow card can show "12 source discontinuities since
    /// start" alongside the recent-events panel.
    pub source_discontinuities: AtomicU64,
    /// The stats of each input's buffered SMPTE 2022-7 merger, keyed by
    /// `input_id`: an RTP 2022-7 input with `path_differential_ms` publishes
    /// its merger's for as long as its receive loop runs, an SRT one while
    /// its legs carry RTP ([`BufferedHitlessPublication`]). The snapshot
    /// reads an input's that is on air ([`Self::on_air_buffered_hitless`]):
    /// one flow-wide slot showed a passive input's merger under whichever
    /// input was active, and kept a removed input's last values for the life
    /// of the flow.
    pub buffered_hitless_stats:
        DashMap<String, Arc<crate::redundancy::merger::BufferedHitlessStats>>,
    /// Ingress de-jitter telemetry, keyed by `input_id` (one entry per
    /// de-jittered raw UDP / RTP input). The snapshot surfaces the **active**
    /// input's `shed` + `depth` on its `InputStats` via an `active_key`
    /// lookup — same per-input model as `input_video_decode_stats` et al.
    /// Keeping it per-input (not a single flow-shared counter) avoids
    /// conflating sheds and mis-reporting the buffer depth across multiple
    /// de-jittered inputs in one flow. Registered by
    /// [`crate::engine::ingress_dejitter::start`].
    pub ingress_dejitter_stats:
        DashMap<String, Arc<crate::engine::ingress_dejitter::IngressDejitterStats>>,
    /// SDI (DeckLink) capture telemetry, keyed by `input_id`. Same per-input
    /// model as `ingress_dejitter_stats`. Registered by
    /// `crate::engine::sdi_io::spawn_sdi_input`. Not feature-gated: the handle
    /// is plain atomics with no DeckLink dependency, so builds without
    /// `sdi-decklink` simply leave the map empty.
    pub sdi_capture_stats: DashMap<String, Arc<SdiCaptureStats>>,
    /// Media-player playout telemetry, keyed by `input_id`. Same per-input
    /// model as `sdi_capture_stats`. Registered by
    /// `crate::engine::input_media_player::spawn_media_player_input`.
    pub media_player_stats: DashMap<String, Arc<MediaPlayerStats>>,
    /// SRT receiver telemetry, keyed by `input_id`. Same per-input model as
    /// `sdi_capture_stats`; see [`SrtInputStats`].
    pub srt_input_stats: DashMap<String, Arc<SrtInputStats>>,
    /// What the flow has on air, for its SRT drop accounting. The assembler
    /// of an assembled flow publishes into it.
    pub on_air: Arc<OnAirInputs>,
    /// The SRT drops counted against the flow: `packets_lost`' SRT term and
    /// the `srt_recv_dropped` reason.
    srt_on_air_drops: Arc<SrtOnAirDrops>,
    // Per-output stats
    pub output_stats: DashMap<String, Arc<OutputStatsAccumulator>>,
    pub input_throughput: ThroughputEstimator,
    /// TR-101290 analyzer stats, set once when the flow starts.
    pub tr101290: OnceLock<Arc<Tr101290Accumulator>>,
    /// Media analysis stats, set once when the flow starts (if enabled).
    pub media_analysis: OnceLock<Arc<MediaAnalysisAccumulator>>,
    /// Thumbnail generation stats, set once when the flow starts (if enabled and ffmpeg available).
    pub thumbnail: OnceLock<Arc<ThumbnailAccumulator>>,
    /// In-depth content-analysis (Lite / Audio Full / Video Full) stats,
    /// set once when the flow starts if any tier is enabled.
    pub content_analysis: OnceLock<Arc<ContentAnalysisAccumulator>>,
    /// Replay-server recording stats handle, set once when the flow
    /// starts and the `replay` feature is compiled in. The
    /// FlowRuntime calls `set_recording_stats` after it spawns the
    /// writer; the snapshot path reads atomic counters off it without
    /// taking a lock. Behind a feature flag so non-replay builds pay
    /// no struct overhead.
    #[cfg(feature = "replay")]
    pub recording_stats: OnceLock<Arc<crate::replay::writer::RecordingStats>>,
    /// Recording id (mirrors [`crate::replay::writer::RecordingHandle::recording_id`])
    /// — exposed on the snapshot so the manager UI can render the
    /// recording id alongside the live counters without a separate
    /// round-trip.
    #[cfg(feature = "replay")]
    pub recording_id: OnceLock<String>,
    /// Per-input thumbnail accumulators, keyed by input ID. Each input in
    /// a multi-input flow gets its own thumbnail generator subscribing to
    /// the input's dedicated broadcast channel (not the flow's main channel).
    pub per_input_thumbnails: DashMap<String, Arc<ThumbnailAccumulator>>,
    /// Per-input byte/packet/throughput counters. One entry per input in the
    /// flow, keyed by input ID. Populated at flow start by
    /// `register_input_counters_with_psi_catalog` and incremented by the
    /// shared per-input forwarder — so every input's liveness (bitrate,
    /// packets_received) is tracked regardless of whether the input is
    /// currently switched active.
    /// The snapshot path reads this into `FlowStats.inputs_live` so the
    /// manager UI can render a NO SIGNAL / feed-present state per input.
    pub per_input_counters: DashMap<String, Arc<PerInputCounters>>,
    /// Input config metadata for the currently active input (topology /
    /// header display). Rewritten by `update_active_input_meta` on every
    /// `FlowRuntime::switch_active_input` call so the snapshot reflects the
    /// live input's `mode` / address fields, not the input that happened to
    /// be active at flow start.
    pub input_config_meta: std::sync::RwLock<Option<InputConfigMeta>>,
    /// Per-output config metadata for topology display (set once per output).
    pub output_config_meta: DashMap<String, OutputConfigMeta>,
    /// Shared bond stats handle for bonded inputs — the only input
    /// type that aggregates N paths at the transport layer.
    /// Populated by `engine::input_bonded::spawn_bonded_input`.
    input_bond_stats_handle: OnceLock<BondStatsHandle>,
    /// Shared RIST connection-level counters for the primary input leg.
    input_rist_stats_handle: OnceLock<Arc<rist_transport::RistConnStats>>,
    /// Shared RIST counters for the SMPTE 2022-7 second input leg.
    input_rist_leg2_stats_handle: OnceLock<Arc<rist_transport::RistConnStats>>,
    /// Set to `true` by the bandwidth monitor when the input bitrate exceeds the configured limit.
    pub bandwidth_exceeded: AtomicBool,
    /// Set to `true` by the bandwidth monitor to gate the flow (block action).
    /// Input tasks check this flag and drop packets while it is set.
    pub bandwidth_blocked: AtomicBool,
    /// Configured bandwidth limit in Mbps (set once at flow start, for dashboard display).
    pub bandwidth_limit_mbps: OnceLock<f64>,
    /// PTP state handle for ST 2110 flows whose `clock_domain` is set.
    /// Populated by the input spawn helpers in `engine/st2110_io.rs`. The
    /// snapshot path reads it via `PtpStateHandle::snapshot()` and converts
    /// the result into the wire-shaped `PtpStateStats`.
    pub ptp_state: OnceLock<crate::engine::st2110::ptp::PtpStateHandle>,
    /// Per-leg packet/byte counters for SMPTE 2022-7 dual-network inputs.
    /// Populated by the input spawn helpers after the Red/Blue UDP sockets
    /// have been bound. Absent for non-ST-2110 flows and for ST 2110 flows
    /// without a `redundancy` config (Red-only).
    pub red_blue_stats: OnceLock<Arc<crate::engine::st2110::redblue::RedBlueStats>>,
    /// ID of the currently active input for this flow, if any. Updated by
    /// `FlowRuntime` on startup and every `switch_active_input` call. The
    /// snapshot path reads this into `FlowStats.active_input_id` so the
    /// manager UI can show which input source is currently live. Empty
    /// string = no active input (flow idle).
    pub active_input_id: std::sync::RwLock<String>,
    /// Per-input-id map of PCM transcoder stats handles (channel shuffle /
    /// sample-rate conversion on the ingest leg). At snapshot time the
    /// collector reads the entry keyed by `active_input_id` so passive inputs'
    /// handles don't leak into the reported ingress pipeline after a switch.
    input_transcode_stats: DashMap<String, Arc<crate::engine::audio_transcode::TranscodeStats>>,
    /// Per-input-id edge-added A/V skew reporters (`stats::av_skew`).
    /// Each input's PTS-touching stages (rewriter trim, audio/video
    /// transcode) publish their (output − source) PTS deltas here; the
    /// snapshot reads the entry keyed by `active_input_id`.
    av_skew_reporters: DashMap<String, Arc<crate::stats::av_skew::AvSkewReporter>>,
    /// Per-input-id ingress transcode PCR stage counters
    /// (`engine::ts_pcr_remux`); the snapshot reads the active input's.
    input_transcode_pcr: DashMap<String, Arc<crate::engine::ts_pcr_remux::PcrRemuxStats>>,
    /// Per-input ingress audio replacer counters (`engine::ts_audio_replace`):
    /// the source PID / stream type and the timeline counters of the input
    /// snapshot's `audio_encode_stats`, as `audio_replacer_stats` feeds the
    /// output's.
    input_audio_replacer: DashMap<String, Arc<crate::engine::ts_audio_replace::TsAudioReplacerStats>>,
    /// Per-input-id map of AAC decode stage handles + descriptors. Wrapped
    /// in `Arc` so the owning ingress replacer can keep a clone and refresh
    /// the source-codec label whenever the PMT learns a new stream_type
    /// (input switch, MPTS program change) without going through the
    /// flow accumulator.
    input_audio_decode_stats: DashMap<String, Arc<AudioDecodeStatsHandle>>,
    /// Per-input-id map of audio encode stage handles + target codec descriptors.
    input_audio_encode_stats: DashMap<String, Arc<AudioEncodeStatsHandle>>,
    /// Per-input-id map of video encode stage handles + target codec / geometry
    /// descriptors. Populated by ST 2110-20/-23 inputs or by Group A inputs
    /// that configured a `video_encode` block (via the `InputTranscoder`).
    input_video_encode_stats: DashMap<String, VideoEncodeStatsHandle>,
    /// Per-input-id map of video decode stage handles. Populated by Group A
    /// inputs whose `InputTranscoder` composer decodes the source video
    /// before re-encoding it on the ingest leg.
    input_video_decode_stats: DashMap<String, Arc<VideoDecodeStatsHandle>>,
    /// Per-input-id map of static ingress-summary descriptors. The dynamic
    /// codec/format fields are merged in at `FlowStatsAccumulator::snapshot()`.
    ingress_static: DashMap<String, EgressMediaSummaryStatic>,
    /// PID-bus Phase 8: per-elementary-stream counters keyed by
    /// `(input_id, source_pid)`. Populated incrementally by the
    /// per-ES analyzer task (see `engine::ts_es_analysis`) that
    /// subscribes to each `NodeEsBus` channel. Surfaced via
    /// `FlowStats.per_es` on assembled flows; absent on passthrough
    /// flows (which have no `NodeEsBus` to read from).
    pub per_es_stats: DashMap<(String, u16), Arc<PerEsAccumulator>>,
    /// Snapshot of the running assembler's `(input_id, source_pid) → out_pid`
    /// routing. Updated by `FlowRuntime::replace_assembly` after every
    /// runtime swap. Used by `snapshot()` to annotate `PerEsStats.out_pid`
    /// so operators can pivot their trust signals off egress PID. Empty
    /// on passthrough flows.
    pub pid_routing: std::sync::RwLock<std::collections::HashMap<(String, u16), u16>>,
    /// Per-flow master-clock telemetry. Updated by `FlowRuntime::start`
    /// at flow bring-up and on every lipsync trim change. Read by the
    /// snapshot path into `FlowStats.master_clock`. Behind a `RwLock` so
    /// the (rare) write doesn't add a hot-path atomic.
    pub master_clock_state: std::sync::RwLock<Option<crate::stats::models::MasterClockStats>>,
    /// Per-slot assembly liveness, published at 1 Hz by the running TS
    /// assembler (`engine::ts_assembler`). Stays `None` on passthrough
    /// flows so `FlowStats.assembly_health` is absent for them. `Arc`'d
    /// because the assembler runs on its own dedicated thread.
    pub assembly_health: Arc<crate::engine::ts_assembler::AssemblyHealthCell>,
}

/// Per-elementary-stream accumulator. One instance per `(input_id, source_pid)`
/// channel on the flow's `NodeEsBus`. Atomic counters — updated inline by
/// the per-ES analyzer subscriber, read at 1 Hz by the snapshot path.
pub struct PerEsAccumulator {
    pub input_id: String,
    pub source_pid: u16,
    /// Most recently observed PMT `stream_type`. `AtomicU8`-equivalent via
    /// the same `AtomicU64` we use for every other counter. Written each
    /// time an ES packet arrives (the bus stamps stream_type per packet).
    pub stream_type: AtomicU64,
    pub packets: AtomicU64,
    pub bytes: AtomicU64,
    pub cc_errors: AtomicU64,
    pub pcr_discontinuity_errors: AtomicU64,
    /// Last continuity-counter value (0..=15), packed in the low nibble.
    /// Mutated by a single owner (the per-ES analyzer task) via Relaxed.
    /// 0x100 sentinel = "no CC observed yet".
    pub last_cc: AtomicU64,
    /// Last observed PCR in 27 MHz ticks; `u64::MAX` sentinel = none yet.
    pub last_pcr_27mhz: AtomicU64,
    pub throughput: ThroughputEstimator,
}

impl PerEsAccumulator {
    pub fn new(input_id: String, source_pid: u16) -> Self {
        Self {
            input_id,
            source_pid,
            stream_type: AtomicU64::new(0),
            packets: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            cc_errors: AtomicU64::new(0),
            pcr_discontinuity_errors: AtomicU64::new(0),
            last_cc: AtomicU64::new(0x100),
            last_pcr_27mhz: AtomicU64::new(u64::MAX),
            throughput: ThroughputEstimator::new(),
        }
    }

    /// Derive a human-readable essence kind from the observed `stream_type`.
    /// Mirrors the mapping `ts_psi_catalog` uses, kept here to avoid a
    /// cross-module borrow in the snapshot path.
    pub fn kind_for_stream_type(st: u8) -> &'static str {
        match st {
            0x01 | 0x02 | 0x10 | 0x1B | 0x20 | 0x24 | 0x27 | 0x42 | 0xD1 | 0xEA => "video",
            0x03 | 0x04 | 0x0F | 0x11 | 0x80 | 0x81 | 0x82 | 0x83 | 0x84 | 0x85 | 0x86 | 0x87
            | 0x88 | 0x89 | 0x8A | 0x8B | 0x8C | 0x8D | 0x8E | 0x8F | 0xA1 | 0xC1 | 0xC2 => "audio",
            0x06 => "subtitle",
            0x05 | 0x0B | 0x0C | 0x0D | 0x15 | 0x16 => "data",
            _ => "",
        }
    }
}

/// Lightweight input config metadata for topology display.
#[derive(Debug, Clone)]
pub struct InputConfigMeta {
    pub mode: Option<String>,
    pub local_addr: Option<String>,
    pub remote_addr: Option<String>,
    pub listen_addr: Option<String>,
    pub bind_addr: Option<String>,
    pub rtsp_url: Option<String>,
    pub whep_url: Option<String>,
}

/// Lightweight output config metadata for topology display.
#[derive(Debug, Clone)]
pub struct OutputConfigMeta {
    pub mode: Option<String>,
    pub remote_addr: Option<String>,
    pub dest_addr: Option<String>,
    pub dest_url: Option<String>,
    pub ingest_url: Option<String>,
    pub whip_url: Option<String>,
    pub local_addr: Option<String>,
    /// Configured MPTS `program_number` filter, mirrored into `OutputStats` for
    /// the manager status view.
    pub program_number: Option<u16>,
}

impl FlowStatsAccumulator {
    /// Create a new accumulator with all counters initialised to zero.
    ///
    /// Records `Instant::now()` as the flow start time for uptime calculation.
    pub fn new(flow_id: String, flow_name: String, input_type: String) -> Self {
        Self {
            flow_id,
            flow_name,
            input_type: std::sync::RwLock::new(input_type),
            started_at: Instant::now(),
            input_packets: AtomicU64::new(0),
            input_bytes: AtomicU64::new(0),
            input_loss: AtomicU64::new(0),
            input_filtered: AtomicU64::new(0),
            fec_recovered: AtomicU64::new(0),
            redundancy_switches: AtomicU64::new(0),
            source_discontinuities: AtomicU64::new(0),
            buffered_hitless_stats: DashMap::new(),
            ingress_dejitter_stats: DashMap::new(),
            sdi_capture_stats: DashMap::new(),
            media_player_stats: DashMap::new(),
            srt_input_stats: DashMap::new(),
            on_air: Arc::new(OnAirInputs::default()),
            srt_on_air_drops: Arc::new(SrtOnAirDrops::default()),
            output_stats: DashMap::new(),
            input_throughput: ThroughputEstimator::new(),
            tr101290: OnceLock::new(),
            media_analysis: OnceLock::new(),
            thumbnail: OnceLock::new(),
            content_analysis: OnceLock::new(),
            #[cfg(feature = "replay")]
            recording_stats: OnceLock::new(),
            #[cfg(feature = "replay")]
            recording_id: OnceLock::new(),
            per_input_thumbnails: DashMap::new(),
            per_input_counters: DashMap::new(),
            input_config_meta: std::sync::RwLock::new(None),
            output_config_meta: DashMap::new(),
            input_bond_stats_handle: OnceLock::new(),
            input_rist_stats_handle: OnceLock::new(),
            input_rist_leg2_stats_handle: OnceLock::new(),
            bandwidth_exceeded: AtomicBool::new(false),
            bandwidth_blocked: AtomicBool::new(false),
            bandwidth_limit_mbps: OnceLock::new(),
            ptp_state: OnceLock::new(),
            red_blue_stats: OnceLock::new(),
            active_input_id: std::sync::RwLock::new(String::new()),
            av_skew_reporters: DashMap::new(),
            input_transcode_pcr: DashMap::new(),
            input_audio_replacer: DashMap::new(),
            input_transcode_stats: DashMap::new(),
            input_audio_decode_stats: DashMap::new(),
            input_audio_encode_stats: DashMap::new(),
            input_video_encode_stats: DashMap::new(),
            input_video_decode_stats: DashMap::new(),
            ingress_static: DashMap::new(),
            per_es_stats: DashMap::new(),
            pid_routing: std::sync::RwLock::new(std::collections::HashMap::new()),
            master_clock_state: std::sync::RwLock::new(None),
            assembly_health: Arc::new(std::sync::RwLock::new(None)),
        }
    }

    /// Replace the master-clock telemetry. Called by `FlowRuntime` at
    /// start-up, on every lipsync trim change, and at every 1 Hz stats
    /// tick by the master itself (so PLL convergence is visible in the
    /// manager UI without a re-bring-up).
    pub fn set_master_clock_telemetry(
        &self,
        telemetry: crate::engine::master_clock::MasterClockTelemetry,
    ) {
        let lipsync = 0i64; // overwritten by handle in FlowRuntime
        let stats = crate::stats::models::MasterClockStats {
            kind: telemetry.kind,
            locked: telemetry.locked,
            rate_offset_ppm: telemetry.rate_offset_ppm,
            jitter_us: telemetry.jitter_us,
            lipsync_offset_90k: lipsync,
            configured_kind: telemetry.configured_kind,
            fallback_active: telemetry.fallback_active,
            fallback_reason: telemetry.fallback_reason,
            active_input_id: telemetry.active_input_id,
            rate_source: telemetry.rate_source,
        };
        if let Ok(mut g) = self.master_clock_state.write() {
            *g = Some(stats);
        }
    }

    /// Replace just the lipsync trim component of the master-clock
    /// telemetry. Called by the WS dispatcher when an operator nudges
    /// the trim knob.
    #[allow(dead_code)]
    pub fn set_master_clock_lipsync(&self, lipsync_offset_90k: i64) {
        if let Ok(mut g) = self.master_clock_state.write()
            && let Some(s) = g.as_mut() {
                s.lipsync_offset_90k = lipsync_offset_90k;
            }
    }

    pub fn reset_counters(&self, scope: &str) {
        match scope {
            "tr101290" => {
                if let Some(tr) = self.tr101290.get() {
                    tr.reset_counters();
                }
            }
            "content_analysis" => {
                if let Some(ca) = self.content_analysis.get() {
                    ca.reset_counters();
                }
            }
            _ => {
                if let Some(tr) = self.tr101290.get() {
                    tr.reset_counters();
                }
                if let Some(ca) = self.content_analysis.get() {
                    ca.reset_counters();
                }
            }
        }
    }

    /// Snapshot accessor used by the snapshot path.
    pub fn master_clock_snapshot(&self) -> Option<crate::stats::models::MasterClockStats> {
        self.master_clock_state.read().ok().and_then(|g| g.clone())
    }

    /// Update the `(input_id, source_pid) → out_pid` routing snapshot. Called
    /// by `FlowRuntime` after every assembler plan swap so the per-ES
    /// snapshot path can annotate each entry with its egress PID.
    ///
    /// The map is replaced wholesale — entries that were in the old plan
    /// but not the new one no longer carry an `out_pid` in the wire shape,
    /// matching the reality that the assembler no longer forwards them.
    pub fn set_pid_routing(&self, routing: std::collections::HashMap<(String, u16), u16>) {
        if let Ok(mut w) = self.pid_routing.write() {
            *w = routing;
        }
    }

    /// Resolve (or create) a per-ES accumulator for a given
    /// `(input_id, source_pid)`. Called by the per-ES analyzer as new
    /// bus channels appear — subsequent calls return the existing entry.
    pub fn per_es_acc(&self, input_id: &str, source_pid: u16) -> Arc<PerEsAccumulator> {
        let key = (input_id.to_string(), source_pid);
        if let Some(existing) = self.per_es_stats.get(&key) {
            return existing.value().clone();
        }
        let new_acc = Arc::new(PerEsAccumulator::new(input_id.to_string(), source_pid));
        self.per_es_stats
            .entry(key)
            .or_insert_with(|| new_acc.clone())
            .value()
            .clone()
    }

    /// Register an input-side PCM transcoder's stats handle for a specific
    /// input. Called at flow start by each input that instantiates a transcode
    /// stage. Keyed by `input_id` so a multi-input flow can track each input's
    /// pipeline independently and report only the active input's stats.
    #[allow(dead_code)]
    pub fn set_input_transcode_stats(
        &self,
        input_id: &str,
        stats: Arc<crate::engine::audio_transcode::TranscodeStats>,
    ) {
        self.input_transcode_stats
            .insert(input_id.to_string(), stats);
    }

    /// Register an input-side audio decode stats handle. Returns the
    /// `Arc<AudioDecodeStatsHandle>` so the registering ingress replacer
    /// can refresh `input_codec` / output PCM shape whenever the PMT
    /// re-learns the source codec (input switch, MPTS program change).
    pub fn set_input_decode_stats(
        &self,
        input_id: &str,
        stats: Arc<crate::engine::audio_decode::DecodeStats>,
        input_codec: impl Into<String>,
        output_sample_rate_hz: u32,
        output_channels: u8,
    ) -> Arc<AudioDecodeStatsHandle> {
        let handle = Arc::new(AudioDecodeStatsHandle::new(
            stats,
            input_codec,
            output_sample_rate_hz,
            output_channels,
        ));
        self.input_audio_decode_stats
            .insert(input_id.to_string(), handle.clone());
        handle
    }

    /// Register an input-side audio encode stats handle. Returns the
    /// `Arc<AudioEncodeStatsHandle>` for symmetry with the decode setter
    /// (callers ignore the return today; the handle is fully described at
    /// registration time).
    pub fn set_input_encode_stats(
        &self,
        input_id: &str,
        stats: Arc<crate::engine::audio_encode::EncodeStats>,
        output_codec: impl Into<String>,
        target_sample_rate_hz: u32,
        target_channels: u8,
        target_bitrate_kbps: u32,
    ) -> Arc<AudioEncodeStatsHandle> {
        let handle = Arc::new(AudioEncodeStatsHandle::new(
            stats,
            output_codec,
            target_sample_rate_hz,
            target_channels,
            target_bitrate_kbps,
        ));
        self.input_audio_encode_stats
            .insert(input_id.to_string(), handle.clone());
        handle
    }

    /// Register an input-side video decode stats handle. Called at flow start
    /// by Group A inputs whose `InputTranscoder` composer decodes the source
    /// before re-encoding it. The handle is shared so the registering task
    /// can keep updating `input_codec` / `output_*` whenever the upstream
    /// changes mid-flow.
    #[allow(dead_code)]
    pub fn set_input_video_decode_stats(
        &self,
        input_id: &str,
        stats: Arc<crate::engine::video_decode_stats::VideoDecodeStats>,
        input_codec: impl Into<String>,
        output_width: u32,
        output_height: u32,
        output_fps: f32,
    ) -> Arc<VideoDecodeStatsHandle> {
        let handle = Arc::new(VideoDecodeStatsHandle::new(stats));
        handle.set_input_codec(input_codec);
        handle.set_geometry(output_width, output_height, output_fps);
        self.input_video_decode_stats
            .insert(input_id.to_string(), handle.clone());
        handle
    }

    /// Register an input-side video encode stats handle for a specific input.
    /// Called at flow start by ST 2110-20/-23 inputs or by Group A inputs that
    /// run a `TsVideoReplacer` on the ingest leg.
    #[allow(clippy::too_many_arguments)]
    pub fn set_input_video_encode_stats(
        &self,
        input_id: &str,
        stats: Arc<crate::engine::ts_video_replace::VideoEncodeStats>,
        input_codec: impl Into<String>,
        output_codec: impl Into<String>,
        output_width: u32,
        output_height: u32,
        output_fps: f32,
        output_bitrate_kbps: u32,
        encoder_backend: impl Into<String>,
    ) {
        self.input_video_encode_stats.insert(
            input_id.to_string(),
            VideoEncodeStatsHandle {
                stats,
                input_codec: input_codec.into(),
                output_codec: output_codec.into(),
                output_width,
                output_height,
                output_fps,
                output_bitrate_kbps,
                encoder_backend: encoder_backend.into(),
            },
        );
    }

    /// Register the static portion of an input's ingress media summary.
    /// Called at flow start, once per input, with values derived from that
    /// input's config. Snapshot reads only the active input's entry.
    pub fn set_ingress_static(&self, input_id: &str, descriptor: EgressMediaSummaryStatic) {
        self.ingress_static.insert(input_id.to_string(), descriptor);
    }

    /// Set or clear the currently active input ID. Called by `FlowRuntime`
    /// during startup and on every input switch. The empty string means
    /// "no active input" (the flow is idle).
    pub fn set_active_input_id(&self, id: &str) {
        let changed = self
            .active_input_id
            .read()
            .map(|g| *g != id)
            .unwrap_or(true);
        if let Ok(mut guard) = self.active_input_id.write() {
            *guard = id.to_string();
        }
        self.on_air.set_active(id);
        if changed {
            // Input switch: the old input's interleave geometry and skew
            // history are meaningless for the new input — reset so the
            // dashboard never averages across the switch (the old
            // lifetime average converging post-switch read as "drift",
            // 2026-06-06).
            for out_entry in self.output_stats.iter() {
                out_entry.value().av_interleave_sampler().reset();
            }
            if let Some(r) = self.av_skew_reporters.get(id) {
                r.value().reset_worst();
            }
        }
    }

    /// Snapshot the ACTIVE input's edge-added A/V skew (for the
    /// per-flow quality watcher — avoids building a full FlowStats).
    pub fn active_av_skew_snapshot(&self) -> Option<crate::stats::models::AvSkewStats> {
        let active = self
            .active_input_id
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        self.av_skew_reporters
            .get(&active)
            .map(|r| r.value().snapshot())
    }

    /// Every output's own edge-added A/V skew, `(output_id, snapshot)`, for
    /// the per-flow quality watcher: an output that re-encodes shifts its
    /// audio / video independently of the input path, and reports it on
    /// `OutputStats.av_skew` rather than on the flow's.
    pub fn output_av_skew_snapshots(&self) -> Vec<(String, crate::stats::models::AvSkewStats)> {
        self.output_stats
            .iter()
            .filter_map(|e| e.value().av_skew_snapshot().map(|s| (e.key().clone(), s)))
            .collect()
    }

    /// Worst per-output A/V interleave windowed p95 across all outputs
    /// (for the per-flow quality watcher).
    pub fn worst_av_interleave_window_p95_ms(&self) -> Option<i64> {
        let mut worst: Option<i64> = None;
        for out_entry in self.output_stats.iter() {
            if let Some(snap) = out_entry.value().av_interleave_sampler().snapshot() {
                worst = Some(worst.map_or(snap.window_p95_abs_ms, |w: i64| {
                    w.max(snap.window_p95_abs_ms)
                }));
            }
        }
        worst
    }

    /// Drop an input's edge-added A/V skew reporter (and its ingress
    /// transcode PCR stage counters, for the same reason). Called by
    /// `FlowRuntime::remove_input` — without this, re-adding the same
    /// input id with its transcode stage removed resurrects the old
    /// incarnation's frozen `mode="measured"` skew forever (adversarial
    /// review 2026-06-06).
    pub fn remove_av_skew_reporter(&self, input_id: &str) {
        self.av_skew_reporters.remove(input_id);
        self.input_transcode_pcr.remove(input_id);
        self.input_audio_replacer.remove(input_id);
    }

    /// Register (`Some`) or clear (`None`, no audio stage) an input's
    /// ingress audio replacer counters. A restarted input replaces its
    /// previous registration.
    pub fn set_input_audio_replacer_stats(
        &self,
        input_id: &str,
        s: Option<Arc<crate::engine::ts_audio_replace::TsAudioReplacerStats>>,
    ) {
        match s {
            Some(s) => {
                self.input_audio_replacer.insert(input_id.to_string(), s);
            }
            None => {
                self.input_audio_replacer.remove(input_id);
            }
        }
    }

    /// Register an input's ingress transcode PCR stage counters. Replaces
    /// any previous registration for the same input id (a restarted input
    /// builds a fresh transcoder).
    pub fn set_input_transcode_pcr_stats(
        &self,
        input_id: &str,
        s: Arc<crate::engine::ts_pcr_remux::PcrRemuxStats>,
    ) {
        self.input_transcode_pcr.insert(input_id.to_string(), s);
    }

    /// Get-or-create the edge-added A/V skew reporter for an input.
    /// Called by each input task at startup; the same Arc is handed to
    /// every PTS-touching stage on that input's chain.
    pub fn av_skew_reporter_for_input(
        &self,
        input_id: &str,
    ) -> Arc<crate::stats::av_skew::AvSkewReporter> {
        self.av_skew_reporters
            .entry(input_id.to_string())
            .or_insert_with(|| Arc::new(crate::stats::av_skew::AvSkewReporter::new()))
            .clone()
    }

    /// Register the primary RIST input's shared stats handle. Called once
    /// when the `RistSocket::receiver` is built for this flow.
    pub fn set_input_rist_stats(&self, stats: Arc<rist_transport::RistConnStats>) {
        let _ = self.input_rist_stats_handle.set(stats);
    }

    /// Register the SMPTE 2022-7 second-leg RIST input's stats handle.
    pub fn set_input_rist_leg2_stats(&self, stats: Arc<rist_transport::RistConnStats>) {
        let _ = self.input_rist_leg2_stats_handle.set(stats);
    }

    /// Register the bond stats handle for a bonded input. Called
    /// once after `BondSocket::receiver` is built.
    pub fn set_input_bond_stats(&self, handle: BondStatsHandle) {
        let _ = self.input_bond_stats_handle.set(handle);
    }

    /// Register a per-input ingress de-jitter telemetry handle (keyed by
    /// `input_id`) so the snapshot can surface the active input's shed +
    /// buffer depth. Called once per de-jittered input at startup by
    /// [`crate::engine::ingress_dejitter::start`]. Idempotent on re-register
    /// (e.g. hot re-add) — the latest handle wins.
    pub fn set_ingress_dejitter_stats(
        &self,
        input_id: &str,
        stats: Arc<crate::engine::ingress_dejitter::IngressDejitterStats>,
    ) {
        self.ingress_dejitter_stats
            .insert(input_id.to_string(), stats);
    }

    /// Register a per-input SDI capture telemetry handle (keyed by `input_id`)
    /// so the snapshot can surface the active input's signal lock, shim frame
    /// drops, and session count. Called once per SDI input at startup by
    /// `crate::engine::sdi_io::spawn_sdi_input`. Idempotent on re-register
    /// (e.g. hot re-add) — the latest handle wins.
    ///
    /// The only caller lives behind both `sdi-decklink` and `media-codecs`;
    /// the field and snapshot stay unconditional so the collector needs no
    /// `cfg` gates.
    #[cfg_attr(
        not(all(feature = "sdi-decklink", feature = "media-codecs")),
        allow(dead_code)
    )]
    pub fn set_sdi_capture_stats(&self, input_id: &str, stats: Arc<SdiCaptureStats>) {
        self.sdi_capture_stats.insert(input_id.to_string(), stats);
    }

    /// Register a per-input media-player telemetry handle (keyed by
    /// `input_id`) so the snapshot can surface playout state, sample
    /// progress, and pacer health. Called once per media-player input at
    /// startup by `crate::engine::input_media_player::run`. Idempotent on
    /// re-register — the latest handle wins.
    pub fn set_media_player_stats(&self, input_id: &str, stats: Arc<MediaPlayerStats>) {
        self.media_player_stats.insert(input_id.to_string(), stats);
    }

    /// Register a fresh SRT telemetry handle for `input_id` and return it for
    /// the input's stats pollers to write. Called once per SRT input at spawn
    /// by `crate::engine::input_srt::spawn_srt_input`, so a re-added input's
    /// own drops count from zero.
    pub fn register_srt_input_stats(&self, input_id: &str) -> Arc<SrtInputStats> {
        let stats = Arc::new(SrtInputStats {
            input_id: input_id.to_string(),
            leg: Arc::new(watch::channel(None).0),
            leg2: Arc::new(watch::channel(None).0),
            pair: SrtPair::default(),
            bonding: Arc::new(watch::channel(None).0),
            recv_dropped: AtomicU64::new(0),
            on_air_dropped: AtomicU64::new(0),
            rtp_framed: AtomicBool::new(false),
            on_air: self.on_air.clone(),
            flow_dropped: self.srt_on_air_drops.clone(),
        });
        self.srt_input_stats.insert(input_id.to_string(), stats.clone());
        stats
    }

    /// Drop an input's SRT telemetry handle. Called by
    /// `FlowRuntime::remove_input`: an input re-added under the same id as
    /// another kind (a UDP one, say) registers nothing, and would go on
    /// reporting the removed incarnation's frozen drops, stats and latency
    /// hint. What the flow counted while it was on air stays
    /// counted.
    pub fn remove_srt_input_stats(&self, input_id: &str) {
        self.srt_input_stats.remove(input_id);
    }

    /// The buffered 2022-7 merger the input snapshot shows: the active
    /// input's (`active_key`), the input every other field of that block
    /// describes — on an assembled flow, which plays from several inputs at
    /// once and may leave the active input unused, only while the assembly
    /// plays from it ([`OnAirInputs`]). Never the merger of an input off
    /// air, nor another input's under the active input's name: the block
    /// carries no input id, so a slot input's merger shown there read as the
    /// active input's legs.
    fn on_air_buffered_hitless(
        &self,
        active_key: &str,
    ) -> Option<crate::stats::models::BufferedHitlessSnapshot> {
        if self.on_air.assembled.load().is_some() && !self.on_air.contains(active_key) {
            return None;
        }
        self.buffered_hitless_stats.get(active_key).map(|h| h.snapshot())
    }

    /// Latency and RTT of the SRT input that dropped the most while on air,
    /// for the `srt_recv_dropped` reason's hint: the link the flow's drops
    /// came from, whether or not it is still on air.
    fn srt_drop_hint(&self) -> Option<(i32, f64)> {
        let worst = self
            .srt_input_stats
            .iter()
            .max_by_key(|e| e.on_air_dropped.load(Ordering::Relaxed))?;
        if worst.on_air_dropped.load(Ordering::Relaxed) == 0 {
            return None;
        }
        worst.latency_and_rtt()
    }

    /// Replace the header fields (`input_type` + `InputConfigMeta`) that the
    /// snapshot path reports to the manager. Called once at flow start and
    /// again on every `switch_active_input` so the UI sees the *live* input's
    /// transport / mode / address rather than the one that happened to be
    /// active when the flow was first registered.
    pub fn update_active_input_meta(&self, input_type: &str, meta: InputConfigMeta) {
        if let Ok(mut g) = self.input_type.write() {
            *g = input_type.to_string();
        }
        if let Ok(mut g) = self.input_config_meta.write() {
            *g = Some(meta);
        }
    }

    /// Register per-input counters for a specific input and return a shared
    /// reference. Called once per input at flow start so the per-input
    /// forwarder can increment bytes/packets for every packet flowing on that
    /// input's dedicated broadcast channel, regardless of active/passive.
    /// Register per-input liveness counters for a flow. The PSI
    /// catalogue store is supplied by the caller — the owning flow
    /// passes the same `Arc` it just got from
    /// [`crate::engine::manager::FlowManager::register_input_publisher`]
    /// so the catalogue is reachable cross-flow for foreign Essence
    /// resolvers (PES Switch Phase 2.2b).
    pub fn register_input_counters_with_psi_catalog(
        &self,
        input_id: &str,
        input_type: &str,
        meta: InputConfigMeta,
        psi_catalog: Arc<crate::engine::ts_psi_catalog::PsiCatalogStore>,
    ) -> Arc<PerInputCounters> {
        let c = Arc::new(PerInputCounters::with_psi_catalog(
            input_type.to_string(),
            meta,
            psi_catalog,
        ));
        self.per_input_counters
            .insert(input_id.to_string(), c.clone());
        c
    }

    /// Register a new output for this flow and return a shared reference to its
    /// [`OutputStatsAccumulator`]. The accumulator is inserted into the internal
    /// `DashMap` keyed by `output_id`.
    pub fn register_output(
        &self,
        output_id: String,
        output_name: String,
        output_type: String,
    ) -> Arc<OutputStatsAccumulator> {
        let acc = Arc::new(OutputStatsAccumulator::new(
            output_id.clone(),
            output_name,
            output_type,
        ));
        self.output_stats.insert(output_id, acc.clone());
        acc
    }

    /// Remove an output's accumulator and config metadata from this flow.
    pub fn unregister_output(&self, output_id: &str) {
        self.output_stats.remove(output_id);
        self.output_config_meta.remove(output_id);
    }

    /// Live active-decoder label for a registered display output, if that
    /// output exists and has published one. `None` means the output isn't
    /// registered, isn't a display output, or hasn't opened a decoder yet
    /// (label still `Unset`). Used by the resource-budget rollup
    /// (`FlowRuntime::hw_session_usage_live`) to tell whether a display
    /// output's *configured* HW decode session is actually open right now,
    /// or has demoted / MPEG-2-pinned to CPU since flow creation.
    #[allow(dead_code)]
    pub fn active_display_decoder_label(
        &self,
        output_id: &str,
    ) -> Option<DisplayDecoderLabel> {
        let acc = self.output_stats.get(output_id)?;
        let handle = acc.display_stats_handle()?;
        Some(handle.counters.load_active_decoder_label())
    }

    /// Take a point-in-time snapshot of all input counters and every registered
    /// output's counters, assembling them into a [`FlowStats`] value.
    /// Full flow snapshot. Rolls the per-interval TR-101290 windows — only
    /// the 1 Hz WS publisher may do that. Observers use
    /// [`Self::snapshot_read_only`].
    pub fn snapshot(&self) -> FlowStats {
        self.snapshot_with(true)
    }

    /// Non-rolling snapshot for HTTP/metrics readers. See [`Self::snapshot`].
    pub fn snapshot_read_only(&self) -> FlowStats {
        self.snapshot_with(false)
    }

    fn snapshot_with(&self, roll_window: bool) -> FlowStats {
        let mut outputs: Vec<OutputStats> = self
            .output_stats
            .iter()
            .map(|entry| {
                let mut snap = entry.value().snapshot();
                // Inject config metadata for topology display
                if let Some(meta) = self.output_config_meta.get(entry.key()) {
                    snap.mode = meta.mode.clone();
                    snap.remote_addr = meta.remote_addr.clone();
                    snap.dest_addr = meta.dest_addr.clone();
                    snap.dest_url = meta.dest_url.clone();
                    snap.ingest_url = meta.ingest_url.clone();
                    snap.whip_url = meta.whip_url.clone();
                    snap.local_addr = meta.local_addr.clone();
                    snap.program_number = meta.program_number;
                }
                snap
            })
            .collect();

        // Flow-level "input" stats are the SUM across every running input
        // (active + passive) by design — the manager UI surfaces this on
        // the flow card as "total bandwidth across all configured inputs"
        // so an operator can see passive inputs are warm and ready to
        // take over. Per-input rates are still available via
        // `inputs_live[]` for the per-input drill-down view.
        let input_bytes = self.input_bytes.load(Ordering::Relaxed);
        let input_bitrate = self.input_throughput.sample(input_bytes);

        let tr101290_snap = self.tr101290.get().map(|acc| {
            if roll_window {
                acc.snapshot()
            } else {
                acc.snapshot_read_only()
            }
        });

        // Extract IAT/PDV from the TR-101290 analyzer state
        let (iat, pdv_jitter_us) = self
            .tr101290
            .get()
            .map(|acc| {
                let state = acc.state.lock().unwrap();
                let iat = if state.iat_count > 0 {
                    Some(IatStats {
                        min_us: if state.iat_min_us == f64::MAX {
                            0.0
                        } else {
                            state.iat_min_us
                        },
                        max_us: state.iat_max_us,
                        avg_us: state.iat_sum_us / state.iat_count as f64,
                    })
                } else {
                    None
                };
                let pdv = if state.jitter_us > 0.0 {
                    Some(state.jitter_us)
                } else {
                    None
                };
                (iat, pdv)
            })
            .unwrap_or((None, None));

        let media_analysis = self.media_analysis.get().map(|acc| acc.snapshot());
        let thumbnail = self.thumbnail.get().map(|acc| acc.snapshot());

        // Inject frame-based latency into outputs when video frame rate is known.
        if let Some(ref ma) = media_analysis {
            let frame_rate = ma.video_streams.first().and_then(|v| v.frame_rate);
            if let Some(fps) = frame_rate
                && fps > 0.0 {
                    let us_per_frame = 1_000_000.0 / fps;
                    for out in &mut outputs {
                        if let Some(ref mut lat) = out.latency {
                            lat.latency_frames = Some(lat.avg_us as f64 / us_per_frame);
                        }
                    }
                }
        }

        // Build per-output EgressMediaSummary. Combines the static descriptors
        // each output registered at startup with its live encode/decode/transcode
        // stats and the cached input MediaAnalysis. Zero new CPU on the data
        // plane — every field is read from values already computed elsewhere.
        for out in &mut outputs {
            let acc = match self.output_stats.get(&out.output_id) {
                Some(a) => a.value().clone(),
                None => continue,
            };
            out.egress_summary = build_pipeline_summary(
                acc.egress_static(),
                out.program_number,
                media_analysis.as_ref(),
                out.transcode_stats.as_ref(),
                out.audio_decode_stats.as_ref(),
                out.audio_encode_stats.as_ref(),
                out.video_encode_stats.as_ref(),
                out.video_decode_stats.as_ref(),
            );
        }

        // Snapshot RIST input stats (primary + 2022-7 leg 2 when present).
        // The RIST receiver task owns `packets_lost` / `packets_recovered`
        // inside the `RistConnStats` Arc — surface those here and use them
        // to drive the generic `input.packets_lost` field for RIST flows
        // (RIST has its own gap/loss accounting, separate from `input_loss`
        // which is wired by RTP/SRT inputs).
        let rist_input_primary_snapshot = self.input_rist_stats_handle.get().map(|h| h.snapshot());
        let rist_input_leg2_snapshot = self
            .input_rist_leg2_stats_handle
            .get()
            .map(|h| h.snapshot());
        let rist_input_has_packets = rist_input_primary_snapshot
            .as_ref()
            .map(|s| s.packets_received > 0)
            .unwrap_or(false);
        let rist_input_stats = rist_input_primary_snapshot.as_ref().map(|s| {
            rist_snapshot_to_leg_stats(s, RistStatsRole::Receiver, rist_input_has_packets)
        });
        let rist_input_leg2_stats = rist_input_leg2_snapshot.as_ref().map(|s| {
            rist_snapshot_to_leg_stats(s, RistStatsRole::Receiver, s.packets_received > 0)
        });

        // Derive flow health (RP 2129 M6)
        let rist_loss = rist_input_primary_snapshot
            .as_ref()
            .map(|s| s.packets_lost)
            .unwrap_or(0)
            + rist_input_leg2_snapshot
                .as_ref()
                .map(|s| s.packets_lost)
                .unwrap_or(0);
        // SRT too-late drops, as the stats pollers counted them against the
        // flow: only those polled while their input was on air (see
        // `SrtInputStats::count_recv_drops`). A warm standby's drops stay on
        // its own `inputs_live[]` entry rather than turning the on-air flow
        // Error, and a Take neither brings a standby's history in nor takes
        // the old input's out.
        let srt_rtp = self.srt_on_air_drops.gapped.load(Ordering::Relaxed);
        let srt_dropped =
            srt_rtp.saturating_add(self.srt_on_air_drops.gapless.load(Ordering::Relaxed));
        let seq_loss = self.input_loss.load(Ordering::Relaxed).max(rist_loss);
        // An RTP-framed SRT payload shows each dropped packet as a sequence
        // gap as well, so `seq_loss` holds those drops already. What is left
        // is the loss SRT's drops do not explain (upstream of SRT, or on
        // another input), and that keeps the generic reason; the drops keep
        // their own. `packets_lost` is the two together, each packet once:
        //
        //   (seq_loss − rtp)⁺ + rtp + raw_ts  =  max(seq_loss, rtp) + raw_ts
        //
        // the `max` keeping RTP drops whose gap the recv loop did not count
        // (it takes a gap of 1000 or more for a source restart). Every term
        // only grows, so `packets_lost` — a Prometheus counter — never falls.
        //
        // A merged SMPTE 2022-7 pair's gaps that SRT did not drop join the
        // loss the drops do not explain: `input_loss` has none of the pair's.
        let pair_gaps = self.srt_on_air_drops.pair_gaps.load(Ordering::Relaxed);
        let other_loss = seq_loss.saturating_sub(srt_rtp).saturating_add(pair_gaps);
        let packets_lost = other_loss.saturating_add(srt_dropped);
        let srt_latency = if srt_dropped > 0 { self.srt_drop_hint() } else { None };
        let bw_exceeded = self.bandwidth_exceeded.load(Ordering::Relaxed);
        let bw_blocked = self.bandwidth_blocked.load(Ordering::Relaxed);
        let assembly_health_snap = self.assembly_health.read().ok().and_then(|g| g.clone());
        let (health, health_reasons) = derive_flow_health(
            input_bitrate,
            other_loss,
            srt_dropped,
            srt_latency,
            &tr101290_snap,
            bw_exceeded,
            bw_blocked,
            self.bandwidth_limit_mbps.get().copied(),
            assembly_health_snap.as_ref(),
        );

        let active_input_id = self
            .active_input_id
            .read()
            .ok()
            .and_then(|g| if g.is_empty() { None } else { Some(g.clone()) });

        // Per-input liveness snapshot. One entry per registered input — lets
        // the manager UI surface NO SIGNAL / feed-present independently of the
        // currently switched input. Left as `None` when a flow has no inputs
        // registered so the JSON shape stays stable for old builds.
        let inputs_live: Vec<PerInputLive> = self
            .per_input_counters
            .iter()
            .map(|entry| {
                let input_id = entry.key().clone();
                let c = entry.value();
                let bytes = c.bytes.load(Ordering::Relaxed);
                let packets = c.packets.load(Ordering::Relaxed);
                let bitrate = c.throughput.sample(bytes);
                let (psi_catalog, psi_tick) = c.psi_catalog_snapshot();
                // Resolve the per-input thumbnail accumulator once and read
                // both the alarm (legacy field, preserved for older managers)
                // and the full snapshot (new diagnostic field) from the same
                // entry — avoids two DashMap lookups per input.
                let (thumbnail_alarm, thumbnail) = self
                    .per_input_thumbnails
                    .get(&input_id)
                    .map(|t| (t.current_alarm(), Some(t.snapshot())))
                    .unwrap_or((None, None));
                // Per-input, not just the active one: an SDI input reports a
                // pulled cable only through the card, and a passive leg with
                // no signal is exactly what the operator needs to see before
                // cutting to it. Absent entry = not an SDI input, which stays
                // `None` — never `false`.
                let signal_present = self
                    .sdi_capture_stats
                    .get(&input_id)
                    .map(|h| h.signal_present.load(Ordering::Relaxed));
                // Per-input too, so a lossy warm standby shows before anyone
                // cuts to it. Absent entry = not a counting SRT input.
                let srt_recv_dropped = self
                    .srt_input_stats
                    .get(&input_id)
                    .map(|h| h.recv_dropped());
                PerInputLive {
                    input_id,
                    input_type: c.input_type.clone(),
                    state: derive_input_state(bitrate, packets, c.connect_failed()),
                    packets_received: packets,
                    bytes_received: bytes,
                    bitrate_bps: bitrate,
                    mode: c.meta.mode.clone(),
                    local_addr: c.meta.local_addr.clone(),
                    remote_addr: c.meta.remote_addr.clone(),
                    listen_addr: c.meta.listen_addr.clone(),
                    bind_addr: c.meta.bind_addr.clone(),
                    rtsp_url: c.meta.rtsp_url.clone(),
                    whep_url: c.meta.whep_url.clone(),
                    signal_present,
                    srt_recv_dropped,
                    psi_catalog,
                    psi_catalog_tick: if psi_tick == 0 { None } else { Some(psi_tick) },
                    thumbnail_alarm,
                    thumbnail,
                }
            })
            .collect();
        let inputs_live = if inputs_live.is_empty() {
            None
        } else {
            Some(inputs_live)
        };

        // Per-ES snapshot. Read the routing map once so every entry gets a
        // consistent `out_pid`.
        let routing = self
            .pid_routing
            .read()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        let per_es_vec: Vec<crate::stats::models::PerEsStats> = self
            .per_es_stats
            .iter()
            .map(|entry| {
                let acc = entry.value();
                let bytes = acc.bytes.load(Ordering::Relaxed);
                let bitrate = acc.throughput.sample(bytes);
                let st = acc.stream_type.load(Ordering::Relaxed) as u8;
                let key = (acc.input_id.clone(), acc.source_pid);
                crate::stats::models::PerEsStats {
                    input_id: acc.input_id.clone(),
                    source_pid: acc.source_pid,
                    out_pid: routing.get(&key).copied(),
                    stream_type: st,
                    kind: PerEsAccumulator::kind_for_stream_type(st).to_string(),
                    packets: acc.packets.load(Ordering::Relaxed),
                    bytes,
                    bitrate_bps: bitrate,
                    cc_errors: acc.cc_errors.load(Ordering::Relaxed),
                    pcr_discontinuity_errors: acc.pcr_discontinuity_errors.load(Ordering::Relaxed),
                }
            })
            .collect();
        let per_es = if per_es_vec.is_empty() {
            None
        } else {
            Some(per_es_vec)
        };

        // Flow-level PCR trust rollup. Aggregate every output's sampler
        // snapshot into one. We report the max p50/p95/p99/max across
        // outputs rather than a re-percentile of the union — simpler to
        // reason about ("no output is worse than this") and computable
        // from already-computed per-output snapshots.
        let pcr_trust_flow = {
            let mut acc: Option<crate::stats::models::PcrTrustStats> = None;
            for out_entry in self.output_stats.iter() {
                if let Some(snap) = out_entry.value().pcr_trust_sampler().snapshot() {
                    let agg = acc.get_or_insert_with(Default::default);
                    agg.samples = agg.samples.max(snap.samples);
                    agg.cumulative_samples += snap.cumulative_samples;
                    agg.avg_us = agg.avg_us.max(snap.avg_us);
                    agg.p50_us = agg.p50_us.max(snap.p50_us);
                    agg.p95_us = agg.p95_us.max(snap.p95_us);
                    agg.p99_us = agg.p99_us.max(snap.p99_us);
                    agg.max_us = agg.max_us.max(snap.max_us);
                    agg.window_samples = agg.window_samples.max(snap.window_samples);
                    agg.window_p95_us = agg.window_p95_us.max(snap.window_p95_us);
                }
            }
            acc
        };

        // Flow-level A/V mux-interleave rollup. Pick the output with the
        // worst |p95| — gives operators "the most problematic output".
        let av_interleave_flow = {
            let mut worst: Option<crate::stats::models::AvInterleaveStats> = None;
            for out_entry in self.output_stats.iter() {
                if let Some(snap) = out_entry.value().av_interleave_sampler().snapshot() {
                    let dominated = worst
                        .as_ref()
                        .is_none_or(|w| snap.p95_abs_ms.abs() > w.p95_abs_ms.abs());
                    if dominated {
                        worst = Some(snap);
                    }
                }
            }
            worst
        };

        // Flow-level edge-added A/V skew: the ACTIVE input's reporter
        // (each input owns its own PTS-stage chain; passive inputs keep
        // processing and must not leak into the live number).
        let av_skew = {
            let active = self
                .active_input_id
                .read()
                .map(|g| g.clone())
                .unwrap_or_default();
            self.av_skew_reporters
                .get(&active)
                .map(|r| r.value().snapshot())
        };
        let transcode_pcr = {
            let active = self
                .active_input_id
                .read()
                .map(|g| g.clone())
                .unwrap_or_default();
            self.input_transcode_pcr
                .get(&active)
                .map(|s| s.value().snapshot())
        };

        FlowStats {
            flow_id: self.flow_id.clone(),
            flow_name: self.flow_name.clone(),
            state: FlowState::Running,
            active_input_id: active_input_id.clone(),
            input: {
                let input_type = self
                    .input_type
                    .read()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                let meta_guard = self.input_config_meta.read().ok();
                let meta = meta_guard.as_ref().and_then(|g| g.as_ref());

                // Ingress stats/summary are keyed by input_id so a multi-input
                // flow reports only the currently-active input's pipeline.
                // Empty key = no active input → all lookups return None, so the
                // UI shows no transcode/encode badges at all (same as idle).
                let active_key = active_input_id.as_deref().unwrap_or("");
                let in_transcode = self.input_transcode_stats.get(active_key).map(|t| {
                    crate::stats::models::TranscodeStatsSnapshot {
                        input_packets: t.input_packets.load(Ordering::Relaxed),
                        output_packets: t.output_packets.load(Ordering::Relaxed),
                        dropped: t.dropped.load(Ordering::Relaxed),
                        format_resets: t.format_resets.load(Ordering::Relaxed),
                        last_latency_us: t.last_latency_us.load(Ordering::Relaxed),
                    }
                });
                let in_audio_decode = self.input_audio_decode_stats.get(active_key).map(|h| {
                    crate::stats::models::DecodeStatsSnapshot {
                        input_frames: h.stats.input_frames.load(Ordering::Relaxed),
                        output_blocks: h.stats.output_blocks.load(Ordering::Relaxed),
                        decode_errors: h.stats.decode_errors.load(Ordering::Relaxed),
                        dropped_uninit: h.stats.dropped_uninit.load(Ordering::Relaxed),
                        input_codec: h.snapshot_input_codec(),
                        output_sample_rate_hz: h.output_sample_rate_hz.load(Ordering::Relaxed),
                        output_channels: h.output_channels.load(Ordering::Relaxed),
                    }
                });
                let in_audio_encode = self.input_audio_encode_stats.get(active_key).map(|h| {
                    // The source PID and the timeline counters come from
                    // the input's audio replacer, as on an output. (They
                    // were written as zeros — and hidden, being zero —
                    // so an ingress re-encode inserting silence for an
                    // unlocked source audio clock said nothing.)
                    let replacer = self.input_audio_replacer.get(active_key);
                    let load = |f: fn(&crate::engine::ts_audio_replace::TsAudioReplacerStats) -> u64| {
                        replacer.as_ref().map_or(0, |s| f(s.value()))
                    };
                    let (source_pid, source_stream_type) = replacer
                        .as_ref()
                        .map(|s| {
                            (
                                s.source_pid.load(Ordering::Relaxed),
                                s.source_stream_type.load(Ordering::Relaxed),
                            )
                        })
                        .unwrap_or((0, 0));
                    crate::stats::models::EncodeStatsSnapshot {
                        pcm_frames_submitted: h.stats.pcm_frames_submitted.load(Ordering::Relaxed),
                        pcm_frames_dropped: h.stats.pcm_frames_dropped.load(Ordering::Relaxed),
                        encoded_frames_out: h.stats.encoded_frames_out.load(Ordering::Relaxed),
                        supervisor_restarts: h.stats.supervisor_restarts.load(Ordering::Relaxed),
                        output_codec: h.output_codec.clone(),
                        target_sample_rate_hz: h.target_sample_rate_hz.load(Ordering::Relaxed),
                        target_channels: h.target_channels.load(Ordering::Relaxed),
                        target_bitrate_kbps: h.target_bitrate_kbps,
                        source_pid,
                        source_stream_type,
                        pre_pmt_dropped_packets: load(|s| s.pre_pmt_dropped_packets.load(Ordering::Relaxed)),
                        timeline_corrections: load(|s| s.timeline_corrections.load(Ordering::Relaxed)),
                        silence_inserted_samples: load(|s| s.silence_inserted_samples.load(Ordering::Relaxed)),
                        dropped_samples: load(|s| s.dropped_samples.load(Ordering::Relaxed)),
                    }
                });
                let in_video_decode = self
                    .input_video_decode_stats
                    .get(active_key)
                    .map(|h| h.value().snapshot());
                let in_video_encode = self.input_video_encode_stats.get(active_key).map(|h| {
                    // Prefer the actually-opened backend (after
                    // Auto-chain demote) over the requested-codec
                    // label. `None` until the encoder lazy-opens.
                    let encoder_backend = h
                        .stats
                        .resolved_backend
                        .label()
                        .map(str::to_owned)
                        .unwrap_or_else(|| h.encoder_backend.clone());
                    crate::stats::models::VideoEncodeStatsSnapshot {
                        input_frames: h.stats.input_frames.load(Ordering::Relaxed),
                        output_frames: h.stats.output_frames.load(Ordering::Relaxed),
                        dropped_frames: h.stats.dropped_frames.load(Ordering::Relaxed),
                        input_codec: h.input_codec.clone(),
                        output_codec: h.output_codec.clone(),
                        output_width: h.output_width,
                        output_height: h.output_height,
                        output_fps: h.output_fps,
                        output_bitrate_kbps: h.output_bitrate_kbps,
                        encoder_backend,
                        last_latency_us: h.stats.last_latency_us.load(Ordering::Relaxed),
                        supervisor_restarts: h.stats.supervisor_restarts.load(Ordering::Relaxed),
                        source_pid: h.stats.source_pid.load(Ordering::Relaxed),
                        source_stream_type: h.stats.source_stream_type.load(Ordering::Relaxed),
                        non_monotonic_frames_dropped: h
                            .stats
                            .non_monotonic_frames_dropped
                            .load(Ordering::Relaxed),
                        pre_pmt_dropped_packets: h
                            .stats
                            .pre_pmt_dropped_packets
                            .load(Ordering::Relaxed),
                        coded_scan: h.stats.resolved_backend.coded_scan().map(str::to_owned),
                    }
                });
                let ingress_static_snap = self
                    .ingress_static
                    .get(active_key)
                    .map(|e| e.value().clone());
                let ingress_summary = build_pipeline_summary(
                    ingress_static_snap.as_ref(),
                    None, // ingress does not apply output-side MPTS program filtering
                    media_analysis.as_ref(),
                    in_transcode.as_ref(),
                    in_audio_decode.as_ref(),
                    in_audio_encode.as_ref(),
                    in_video_encode.as_ref(),
                    in_video_decode.as_ref(),
                );

                let total_input_packets = self.input_packets.load(Ordering::Relaxed);
                // Flow-level state mirrors the ACTIVE input's connect-failure
                // latch. NB: `input_bitrate` is the sum across every running
                // input, so sibling traffic can still mask a dead active input
                // here — `inputs_live[]` is the per-input honest surface.
                let active_connect_failed = self
                    .per_input_counters
                    .get(active_key)
                    .map(|c| c.connect_failed())
                    .unwrap_or(false);
                let active_srt = self
                    .srt_input_stats
                    .get(active_key)
                    .map(|e| e.value().clone());
                InputStats {
                    input_type,
                    state: derive_input_state(
                        input_bitrate,
                        total_input_packets,
                        active_connect_failed,
                    ),
                    mode: meta.and_then(|m| m.mode.clone()),
                    local_addr: meta.and_then(|m| m.local_addr.clone()),
                    remote_addr: meta.and_then(|m| m.remote_addr.clone()),
                    listen_addr: meta.and_then(|m| m.listen_addr.clone()),
                    bind_addr: meta.and_then(|m| m.bind_addr.clone()),
                    rtsp_url: meta.and_then(|m| m.rtsp_url.clone()),
                    whep_url: meta.and_then(|m| m.whep_url.clone()),
                    packets_received: total_input_packets,
                    bytes_received: input_bytes,
                    bitrate_bps: input_bitrate,
                    packets_lost,
                    packets_filtered: self.input_filtered.load(Ordering::Relaxed),
                    packets_recovered_fec: self.fec_recovered.load(Ordering::Relaxed),
                    srt_stats: active_srt
                        .as_ref()
                        .and_then(|h| h.leg.borrow().clone()),
                    srt_leg2_stats: active_srt
                        .as_ref()
                        .and_then(|h| h.leg2.borrow().clone()),
                    srt_bonding_stats: active_srt
                        .as_ref()
                        .and_then(|h| h.bonding.borrow().clone()),
                    rist_stats: rist_input_stats,
                    rist_leg2_stats: rist_input_leg2_stats,
                    bond_stats: self
                        .input_bond_stats_handle
                        .get()
                        .map(bond_handle_to_leg_stats),
                    redundancy_switches: self.redundancy_switches.load(Ordering::Relaxed),
                    source_discontinuities: self.source_discontinuities.load(Ordering::Relaxed),
                    buffered_hitless: self.on_air_buffered_hitless(active_key),
                    ingress_dejitter_shed: self
                        .ingress_dejitter_stats
                        .get(active_key)
                        .map(|h| h.shed.load(Ordering::Relaxed))
                        .unwrap_or(0),
                    ingress_buffer_depth: self
                        .ingress_dejitter_stats
                        .get(active_key)
                        .map(|h| h.depth.load(Ordering::Relaxed) as u64),
                    sdi_stats: self.sdi_capture_stats.get(active_key).map(|h| h.snapshot()),
                    media_player_stats: self
                        .media_player_stats
                        .get(active_key)
                        .map(|h| h.snapshot()),
                    transcode_stats: in_transcode,
                    audio_decode_stats: in_audio_decode,
                    audio_encode_stats: in_audio_encode,
                    video_encode_stats: in_video_encode,
                    video_decode_stats: in_video_decode,
                    ingress_summary,
                }
            },
            outputs,
            uptime_secs: self.started_at.elapsed().as_secs(),
            tr101290: tr101290_snap,
            health,
            health_reasons,
            iat,
            pdv_jitter_us,
            media_analysis,
            thumbnail,
            bandwidth_exceeded: bw_exceeded,
            bandwidth_blocked: bw_blocked,
            bandwidth_limit_mbps: self.bandwidth_limit_mbps.get().copied(),
            // ST 2110 / NMOS optional fields. Populated for ST 2110 flows
            // whose input spawn helpers have stored a PtpStateHandle and/or a
            // RedBlueStats Arc on this accumulator. Non-ST-2110 flows leave
            // these as `None` so the JSON shape stays unchanged.
            ptp_state: self.ptp_state.get().map(ptp_state_to_stats),
            network_legs: self
                .red_blue_stats
                .get()
                .map(|s| red_blue_to_stats(&s.snapshot())),
            essence_flows: None,
            inputs_live,
            per_es,
            pcr_trust_flow,
            av_interleave_flow,
            av_skew,
            transcode_pcr,
            content_analysis: self.content_analysis.get().map(|acc| acc.snapshot()),
            #[cfg(feature = "replay")]
            recording: self.recording_stats.get().map(|s| {
                use std::sync::atomic::Ordering;
                crate::stats::models::RecordingSnapshot {
                    armed: s.armed.load(Ordering::Relaxed),
                    recording_id: self.recording_id.get().cloned(),
                    current_pts_90khz: s.current_pts_90khz.load(Ordering::Relaxed),
                    segments_written: s.segments_written.load(Ordering::Relaxed),
                    bytes_written: s.bytes_written.load(Ordering::Relaxed),
                    segments_pruned: s.segments_pruned.load(Ordering::Relaxed),
                    packets_dropped: s.packets_dropped.load(Ordering::Relaxed),
                    index_entries: s.index_entries.load(Ordering::Relaxed),
                    last_write_unix_ms: s.last_write_unix_ms.load(Ordering::Relaxed),
                    mode: Some(
                        crate::replay::writer::mode_to_wire_str(s.mode.load(Ordering::Relaxed))
                            .to_string(),
                    ),
                }
            }),
            #[cfg(not(feature = "replay"))]
            recording: None,
            master_clock: self.master_clock_snapshot(),
            assembly_health: self.assembly_health.read().ok().and_then(|g| g.clone()),
        }
    }
}

/// Convert a live `engine::st2110::ptp::PtpState` into the wire-shaped
/// `PtpStateStats` carried by `FlowStats`. Pure mapping — no I/O, no locks.
/// Socket role for RIST stats conversion. Mirrors `rist_transport::RistRole`
/// but stays local so the `RistLegStats` serde type never leaks a crate
/// boundary.
#[derive(Clone, Copy)]
pub enum RistStatsRole {
    Sender,
    Receiver,
}

/// Convert a RIST connection-level snapshot into the wire-shaped
/// [`RistLegStats`] the stats API surfaces. Infers a human-readable state
/// string from whether packets have flowed in the current reporting window.
pub fn rist_snapshot_to_leg_stats(
    snap: &rist_transport::RistConnStatsSnapshot,
    role: RistStatsRole,
    active: bool,
) -> RistLegStats {
    let (role_name, state) = match role {
        RistStatsRole::Sender => (
            "sender".to_string(),
            if active { "sending" } else { "idle" }.to_string(),
        ),
        RistStatsRole::Receiver => (
            "receiver".to_string(),
            if snap.packets_received > 0 {
                "receiving"
            } else {
                "idle"
            }
            .to_string(),
        ),
    };
    RistLegStats {
        state,
        role: role_name,
        rtt_ms: snap.rtt_ms(),
        jitter_us: snap.jitter_us,
        packets_sent: snap.packets_sent,
        bytes_sent: snap.bytes_sent,
        pkt_retransmit_total: snap.packets_retransmitted,
        nack_received_total: snap.nacks_received,
        packets_received: snap.packets_received,
        bytes_received: snap.bytes_received,
        packets_lost: snap.packets_lost,
        packets_recovered: snap.packets_recovered,
        nack_sent_total: snap.nacks_sent,
        duplicates: snap.duplicates,
        reorder_drops: snap.reorder_drops,
        retransmits_received: snap.retransmits_received,
    }
}

/// Convenience for the output-stats path: always snapshots as a sender.
fn rist_conn_to_leg_stats(stats: &rist_transport::RistConnStats, active: bool) -> RistLegStats {
    rist_snapshot_to_leg_stats(&stats.snapshot(), RistStatsRole::Sender, active)
}

// ── Bonding stats ──────────────────────────────────────────────────────────

/// Per-path stats handle registered on an input or output
/// accumulator alongside the aggregate [`BondStatsHandle`]. Carries
/// the operator-facing name + transport label so the snapshot
/// output is self-describing without the edge needing to re-consult
/// the flow config.
#[derive(Clone, Debug)]
pub struct BondPathStatsHandle {
    pub id: u8,
    pub name: String,
    pub transport: String,
    pub stats: Arc<bonding_protocol::stats::PathStats>,
    /// Per-path bitrate estimator, sampled once per snapshot (1 Hz)
    /// off the path's directional byte counter. The bonding crate
    /// declares `PathStats::throughput_bps` but never writes it, so
    /// the edge derives the rate here — same delta/elapsed×8 model the
    /// per-input/output bitrate uses.
    pub bitrate_est: Arc<crate::stats::throughput::ThroughputEstimator>,
    /// Per-path FEC-repair bitrate estimator — sampled off
    /// `PathStats::fec_bytes_sent` the same 1 Hz delta/elapsed×8 way as
    /// `bitrate_est`. Surfaces the proactive redundancy the media counter
    /// deliberately omits. Sender side only.
    pub fec_bitrate_est: Arc<crate::stats::throughput::ThroughputEstimator>,
    /// Per-path true-wire bitrate estimator — sampled off
    /// `PathStats::wire_bytes_sent` (media + retx + dup + FEC + AEAD
    /// envelope). The honest gross wire load of the leg. Sender side only.
    pub wire_bitrate_est: Arc<crate::stats::throughput::ThroughputEstimator>,
    /// True when this leg uses gateway-mode path selection (the edge
    /// programmed a policy route). Reported as `binding = "gateway"`;
    /// otherwise the resolved NIC-pin mechanism from `PathStats` is
    /// reported.
    pub gateway_mode: bool,
    /// Shared handle to the adaptive scheduler's discovered capacity for
    /// this leg (bits/sec). `None` for the non-adaptive policies, which
    /// don't model per-leg capacity.
    pub capacity_est: Option<Arc<std::sync::atomic::AtomicU64>>,
    /// Kernel netdev this leg egresses on (interface-mode UDP legs). Surfaced
    /// as `BondPathLegStats.interface` so the manager UI can join a leg to its
    /// cellular radio state. `None` for gateway-mode / QUIC / RIST / receiver.
    pub interface: Option<String>,
    /// Relay tunnel id (UUID) for a `transport == "relay"` leg. Surfaced as
    /// `BondPathLegStats.tunnel_id` so the manager can join this leg to the
    /// relay `udp_session` forwarding it. `None` for direct legs.
    pub tunnel_id: Option<String>,
}

impl BondPathStatsHandle {
    /// Build a path handle, allocating its bitrate estimator. The
    /// estimator lives behind an `Arc` so the handle stays `Clone` and
    /// every snapshot of the same path shares one rate-sampling window.
    pub fn new(
        id: u8,
        name: String,
        transport: String,
        stats: Arc<bonding_protocol::stats::PathStats>,
    ) -> Self {
        Self {
            id,
            name,
            transport,
            stats,
            bitrate_est: Arc::new(crate::stats::throughput::ThroughputEstimator::new()),
            fec_bitrate_est: Arc::new(crate::stats::throughput::ThroughputEstimator::new()),
            wire_bitrate_est: Arc::new(crate::stats::throughput::ThroughputEstimator::new()),
            gateway_mode: false,
            capacity_est: None,
            interface: None,
            tunnel_id: None,
        }
    }

    /// Mark this leg as gateway-mode (builder style).
    pub fn with_gateway_mode(mut self, gateway: bool) -> Self {
        self.gateway_mode = gateway;
        self
    }

    /// Attach the kernel netdev this leg egresses on (builder style).
    pub fn with_interface(mut self, interface: Option<String>) -> Self {
        self.interface = interface;
        self
    }

    /// Attach the relay tunnel id for a relay leg (builder style).
    pub fn with_tunnel_id(mut self, tunnel_id: Option<String>) -> Self {
        self.tunnel_id = tunnel_id;
        self
    }

    /// Attach the adaptive scheduler's per-leg capacity handle (builder).
    pub fn with_capacity_est(mut self, cap: Option<Arc<std::sync::atomic::AtomicU64>>) -> Self {
        self.capacity_est = cap;
        self
    }
}

/// Aggregate + per-path bond stats handle. One per bonded input or
/// output accumulator.
#[derive(Clone, Debug)]
pub struct BondStatsHandle {
    pub flow_id: u32,
    pub role: BondStatsRole,
    pub scheduler: String,
    pub conn_stats: Arc<bonding_protocol::stats::BondConnStats>,
    pub paths: Vec<BondPathStatsHandle>,
    /// Sender side: payloads over the per-datagram MTU budget, counted
    /// by the bonded output's send loop (the bond layer neither drops
    /// nor fragments them). Stays 0 on the receiver side.
    pub oversize_payloads: Arc<std::sync::atomic::AtomicU64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BondStatsRole {
    Sender,
    Receiver,
}

/// Convert a live [`BondStatsHandle`] into the wire-shaped
/// [`BondLegStats`] carried by `InputStats` / `OutputStats`.
pub fn bond_handle_to_leg_stats(h: &BondStatsHandle) -> BondLegStats {
    let snap = h.conn_stats.snapshot();
    let role = match h.role {
        BondStatsRole::Sender => "sender".to_string(),
        BondStatsRole::Receiver => "receiver".to_string(),
    };
    let paths: Vec<BondPathLegStats> = h
        .paths
        .iter()
        .map(|p| {
            let ps = p.stats.snapshot();
            // Derive the per-path rate off the byte counter for this
            // bond's active direction. Cached for 1 s inside the
            // estimator, so multiple consumers (WS + Prometheus + API)
            // within a tick reuse one computed value.
            let throughput_bps = match h.role {
                BondStatsRole::Sender => p.bitrate_est.sample(ps.bytes_sent),
                BondStatsRole::Receiver => p.bitrate_est.sample(ps.bytes_received),
            };
            // FEC repair + true-wire rates are sender-side concepts (FEC
            // is emitted by the sender; the wire counter is the send
            // direction). On the receiver side they stay 0 — the UI shows
            // these columns sender-side only.
            let (fec_throughput_bps, wire_throughput_bps) = match h.role {
                BondStatsRole::Sender => (
                    p.fec_bitrate_est.sample(ps.fec_bytes_sent),
                    p.wire_bitrate_est.sample(ps.wire_bytes_sent),
                ),
                BondStatsRole::Receiver => (0, 0),
            };
            BondPathLegStats {
                id: p.id,
                name: p.name.clone(),
                transport: p.transport.clone(),
                state: if ps.dead { "dead" } else { "alive" }.to_string(),
                rtt_ms: ps.rtt_ms(),
                jitter_us: ps.jitter_us,
                relative_owd_us: ps.relative_owd_us,
                loss_fraction: ps.loss_fraction(),
                throughput_bps,
                fec_throughput_bps,
                wire_throughput_bps,
                // Receiver-fed delivered rate (sender side): the capacity
                // controller's ground truth, now written by the bonding
                // crate from the v2 keepalive byte feedback.
                delivered_bps: ps.throughput_bps,
                // Adaptive scheduler's discovered capacity for this leg
                // (0 for non-adaptive policies / the receiver side).
                capacity_bps: p
                    .capacity_est
                    .as_ref()
                    .map(|a| a.load(Ordering::Relaxed))
                    .unwrap_or(0),
                queue_depth: ps.queue_depth,
                packets_sent: ps.packets_sent,
                bytes_sent: ps.bytes_sent,
                packets_received: ps.packets_received,
                bytes_received: ps.bytes_received,
                nacks_sent: ps.nacks_sent,
                nacks_received: ps.nacks_received,
                retransmits_sent: ps.retransmits_sent,
                retransmits_received: ps.retransmits_received,
                keepalives_sent: ps.keepalives_sent,
                keepalives_received: ps.keepalives_received,
                rebuilds: ps.rebuilds,
                fec_recovered: ps.fec_recovered,
                // Gateway-mode legs report "gateway"; interface-mode
                // legs report the kernel primitive that actually bound
                // them (so_bindtodevice vs the unprivileged hint).
                binding: if p.gateway_mode {
                    "gateway".to_string()
                } else {
                    ps.pin_mechanism_label().to_string()
                },
                // Interface-mode legs carry the egress netdev so the UI can
                // join the leg to its cellular radio state; gateway-mode legs
                // leave it `None` (the "gateway" binding label tells that story).
                interface: if p.gateway_mode {
                    None
                } else {
                    p.interface.clone()
                },
                // Relay legs carry their tunnel id so the manager can join the
                // leg to the relay session forwarding it. `None` for direct legs.
                tunnel_id: p.tunnel_id.clone(),
            }
        })
        .collect();

    // Aggregate state: "up" if any path alive and any traffic
    // observed; "degraded" if one or more paths are dead; "idle" if
    // everything's zero.
    let any_dead = paths.iter().any(|p| p.state == "dead");
    let any_activity = match h.role {
        BondStatsRole::Sender => snap.packets_sent > 0,
        BondStatsRole::Receiver => snap.packets_received > 0,
    };
    let state = if any_dead {
        "degraded".to_string()
    } else if any_activity {
        "up".to_string()
    } else {
        "idle".to_string()
    };

    // Aggregate bond bandwidth = sum of per-path realized throughput in
    // the active direction. This is gross bytes on the wire across all
    // legs, not the unique/delivered payload rate: on the sender a
    // duplicated `Critical` IDR counts on each path it rides; on the
    // receiver a Broadcast-group bond counts the same packet on every
    // leg before reassembly dedup. Goodput is visible separately via the
    // aggregate `packets_delivered` / `duplicates_received` counters.
    let throughput_bps: u64 = paths.iter().map(|p| p.throughput_bps).sum();
    // Bond-wide redundancy + true-wire rollups: sum the per-leg rates so
    // the aggregate decomposes the same way each leg does (media vs FEC
    // vs total wire). Sender side only (per-leg values are 0 on receive).
    let fec_throughput_bps: u64 = paths.iter().map(|p| p.fec_throughput_bps).sum();
    let wire_throughput_bps: u64 = paths.iter().map(|p| p.wire_throughput_bps).sum();

    BondLegStats {
        state,
        flow_id: h.flow_id,
        role,
        scheduler: h.scheduler.clone(),
        throughput_bps,
        fec_throughput_bps,
        wire_throughput_bps,
        // Discovered aggregate usable capacity (sum of alive legs' estimates) —
        // the operator-facing "available bonded bitrate" for provisioning a
        // fixed external encoder. Sender side only (0 on the receiver).
        aggregate_capacity_bps: snap.aggregate_capacity_bps,
        // The receiver hold servo owns `current_hold_ms` (written on
        // init + every retarget); senders never write it, so report it
        // receiver-side only rather than a misleading 0.
        hold_ms: match h.role {
            BondStatsRole::Receiver => Some(snap.current_hold_ms),
            BondStatsRole::Sender => None,
        },
        session_resets: snap.session_resets,
        oversize_payloads: h.oversize_payloads.load(Ordering::Relaxed),
        packets_sent: snap.packets_sent,
        bytes_sent: snap.bytes_sent,
        packets_retransmitted: snap.packets_retransmitted,
        packets_duplicated: snap.packets_duplicated,
        packets_dropped_no_path: snap.packets_dropped_no_path,
        packets_received: snap.packets_received,
        bytes_received: snap.bytes_received,
        packets_delivered: snap.packets_delivered,
        gaps_recovered: snap.gaps_recovered,
        gaps_lost: snap.gaps_lost,
        duplicates_received: snap.duplicates_received,
        late_stale_drops: snap.late_stale_drops,
        paths,
    }
}

fn ptp_state_to_stats(handle: &crate::engine::st2110::ptp::PtpStateHandle) -> PtpStateStats {
    use crate::engine::st2110::ptp::PtpLockState;
    let s = handle.snapshot();
    let lock_state = match s.lock_state {
        PtpLockState::Locked => "locked",
        PtpLockState::Holdover => "holdover",
        PtpLockState::Acquiring => "acquiring",
        PtpLockState::Master => "master",
        PtpLockState::Unknown => "unknown",
        PtpLockState::Unavailable => "unavailable",
    }
    .to_string();
    PtpStateStats {
        lock_state,
        domain: Some(s.domain),
        grandmaster_id: s.grandmaster_id.map(|gm| gm.to_string()),
        offset_ns: s.offset_ns,
        mean_path_delay_ns: s.mean_path_delay_ns,
        steps_removed: s.steps_removed,
        last_update_ms: s.last_update_unix_ms.map(|v| v as u64),
    }
}

/// Convert a `RedBlueStatsSnapshot` into the wire-shaped `NetworkLegsStats`.
fn red_blue_to_stats(
    snap: &crate::engine::st2110::redblue::RedBlueStatsSnapshot,
) -> NetworkLegsStats {
    NetworkLegsStats {
        red: LegCounters {
            packets_received: snap.red.packets_received,
            bytes_received: snap.red.bytes_received,
            packets_forwarded: snap.red.packets_forwarded,
            packets_duplicate: snap.red.packets_duplicate,
        },
        blue: LegCounters {
            packets_received: snap.blue.packets_received,
            bytes_received: snap.blue.bytes_received,
            packets_forwarded: snap.blue.packets_forwarded,
            packets_duplicate: snap.blue.packets_duplicate,
        },
        leg_switches: snap.leg_switches,
    }
}

/// Build a pipeline (ingress or egress) media summary at snapshot time.
///
/// Combines the static descriptors registered at start-up with live
/// encode/decode/transcode stats and the cached input `MediaAnalysisStats`.
/// Returns `None` when no static descriptor was registered — callers then
/// degrade to their previous behaviour.
#[allow(clippy::too_many_arguments)]
fn build_pipeline_summary(
    stat_desc: Option<&EgressMediaSummaryStatic>,
    program_number: Option<u16>,
    media_analysis: Option<&crate::stats::models::MediaAnalysisStats>,
    transcode: Option<&crate::stats::models::TranscodeStatsSnapshot>,
    audio_decode: Option<&crate::stats::models::DecodeStatsSnapshot>,
    audio_encode: Option<&crate::stats::models::EncodeStatsSnapshot>,
    video_encode: Option<&crate::stats::models::VideoEncodeStatsSnapshot>,
    video_decode: Option<&crate::stats::models::VideoDecodeStatsSnapshot>,
) -> Option<crate::stats::models::EgressMediaSummary> {
    let stat_desc = stat_desc?;

    let mut summary = crate::stats::models::EgressMediaSummary {
        transport_mode: stat_desc.transport_mode.clone(),
        program_number,
        ..Default::default()
    };

    // Pick the source video / audio descriptor from the input MediaAnalysis.
    // If a `program_number` is set, prefer that program's streams; otherwise
    // fall back to the flat union (which is the lowest-program-number default).
    let (src_video, src_audio) = if let Some(ma) = media_analysis {
        let prog =
            program_number.and_then(|pn| ma.programs.iter().find(|p| p.program_number == pn));
        let v = prog
            .and_then(|p| p.video_streams.first())
            .or_else(|| ma.video_streams.first());
        let a = prog
            .and_then(|p| p.audio_streams.first())
            .or_else(|| ma.audio_streams.first());
        (v, a)
    } else {
        (None, None)
    };

    // ── Pipeline tags (ordered) ───────────────────────────────────────────
    //
    // Tags are intent-driven, not stats-driven: as soon as the output is
    // configured for `audio_encode` / `video_encode`, the badge surfaces
    // even before the first encode-stats snapshot lands (and stays surfaced
    // if the encoder fails to spawn — e.g. NVENC on a host without the
    // NVIDIA driver). This keeps the manager's pipeline indicator
    // symmetric across output types — passthrough-configured outputs
    // (UDP/RTP/SRT/RIST without an encode block) show "Passthrough";
    // transcode-configured outputs show "Audio/Video Transcode" the moment
    // the config arrives.
    if program_number.is_some() {
        summary.pipeline.push("program_filter".to_string());
    }
    if audio_decode.is_some() {
        summary.pipeline.push("audio_decode".to_string());
    }
    if transcode.is_some() {
        summary.pipeline.push("audio_transcode_pcm".to_string());
    }
    if audio_encode.is_some() || (!stat_desc.audio_passthrough && !stat_desc.audio_only) {
        summary.pipeline.push("audio_encode".to_string());
    }
    if video_decode.is_some() {
        summary.pipeline.push("video_decode".to_string());
    }
    if video_encode.is_some() || (!stat_desc.video_passthrough && !stat_desc.audio_only) {
        summary.pipeline.push("video_encode".to_string());
    }
    if stat_desc
        .transport_mode
        .as_deref()
        .map(|t| t == "audio_302m")
        .unwrap_or(false)
    {
        summary.pipeline.push("audio_302m".to_string());
    }
    if summary.pipeline.is_empty() && (stat_desc.audio_passthrough || stat_desc.video_passthrough) {
        summary.pipeline.push("passthrough".to_string());
    }

    // ── Video fields ──────────────────────────────────────────────────────
    //
    // Three sources of truth, in priority order:
    //   1. Live `VideoEncodeStatsSnapshot` — populated once the encoder
    //      registers its handle (codec, backend, dimensions filled from the
    //      static config; bitrate/fps may inherit from source until the
    //      encoder reports its first frame).
    //   2. `EgressMediaSummaryStatic` target fields — operator intent from
    //      the `video_encode` block. Used when (1) hasn't reported yet or
    //      the encoder failed to open at all (e.g. NVENC on a non-NVIDIA
    //      host). This guarantees the operator always sees what the output
    //      is *configured to do*, not just what it's currently doing.
    //   3. `MediaAnalysis.video_streams.first()` — used for passthrough
    //      outputs (and as a resolution / fps fallback when the target
    //      target spec doesn't pin a specific output dimension).
    if !stat_desc.audio_only {
        if let Some(ve) = video_encode {
            summary.video_codec = Some(ve.output_codec.clone());
            if ve.output_width > 0 && ve.output_height > 0 {
                summary.video_resolution =
                    Some(format!("{}x{}", ve.output_width, ve.output_height));
            } else if let Some(v) = src_video {
                summary.video_resolution = v.resolution.clone();
            }
            if ve.output_fps > 0.0 {
                summary.video_fps = Some(ve.output_fps);
            } else if let Some(v) = src_video {
                summary.video_fps = v.frame_rate.map(|f| f as f32);
            }
            if ve.output_bitrate_kbps > 0 {
                summary.video_bitrate_kbps = Some(ve.output_bitrate_kbps);
            }
        } else if stat_desc.video_target_codec.is_some() {
            summary.video_codec = stat_desc.video_target_codec.clone();
            summary.video_resolution =
                match (stat_desc.video_target_width, stat_desc.video_target_height) {
                    (Some(w), Some(h)) if w > 0 && h > 0 => Some(format!("{}x{}", w, h)),
                    _ => src_video.and_then(|v| v.resolution.clone()),
                };
            summary.video_fps = stat_desc
                .video_target_fps
                .or_else(|| src_video.and_then(|v| v.frame_rate.map(|f| f as f32)));
            summary.video_bitrate_kbps = stat_desc.video_target_bitrate_kbps;
        } else if stat_desc.video_passthrough
            && let Some(v) = src_video {
                summary.video_codec = Some(v.codec.clone());
                summary.video_resolution = v.resolution.clone();
                summary.video_fps = v.frame_rate.map(|f| f as f32);
                if v.bitrate_bps > 0 {
                    summary.video_bitrate_kbps = Some((v.bitrate_bps / 1000) as u32);
                }
            }
    }

    // ── Audio fields ──────────────────────────────────────────────────────
    if let Some(ae) = audio_encode {
        summary.audio_codec = Some(ae.output_codec.clone());
        if ae.target_sample_rate_hz > 0 {
            summary.audio_sample_rate_hz = Some(ae.target_sample_rate_hz);
        }
        if ae.target_channels > 0 {
            summary.audio_channels = Some(ae.target_channels);
        }
        if ae.target_bitrate_kbps > 0 {
            summary.audio_bitrate_kbps = Some(ae.target_bitrate_kbps);
        }
    } else if stat_desc.audio_target_codec.is_some() {
        summary.audio_codec = stat_desc.audio_target_codec.clone();
        summary.audio_sample_rate_hz = stat_desc
            .audio_target_sample_rate_hz
            .or_else(|| src_audio.and_then(|a| a.sample_rate_hz));
        summary.audio_channels = stat_desc
            .audio_target_channels
            .or_else(|| src_audio.and_then(|a| a.channels));
        summary.audio_bitrate_kbps = stat_desc.audio_target_bitrate_kbps;
    } else if let Some(ts) = transcode {
        // PCM transcode (no codec change) — describe the PCM output we know
        // about. The transcode block doesn't carry SR/channels, so fall back
        // to whatever the audio_decode handle reports.
        let _ = ts;
        if let Some(ad) = audio_decode {
            summary.audio_codec = Some("pcm".to_string());
            summary.audio_sample_rate_hz = Some(ad.output_sample_rate_hz);
            summary.audio_channels = Some(ad.output_channels);
        }
    } else if let Some(ad) = audio_decode {
        // Decode-only (no re-encode) — output is PCM at the decoded format.
        summary.audio_codec = Some("pcm".to_string());
        summary.audio_sample_rate_hz = Some(ad.output_sample_rate_hz);
        summary.audio_channels = Some(ad.output_channels);
    } else if stat_desc.audio_passthrough
        && let Some(a) = src_audio {
            summary.audio_codec = Some(a.codec.clone());
            summary.audio_sample_rate_hz = a.sample_rate_hz;
            summary.audio_channels = a.channels;
            if a.bitrate_bps > 0 {
                summary.audio_bitrate_kbps = Some((a.bitrate_bps / 1000) as u32);
            }
        }

    Some(summary)
}

/// Derive input connection state from counters.
/// Called during the 1/sec snapshot — zero hot-path impact.
///
/// `connect_failed` is the per-input consecutive-connect-failure latch
/// ([`PerInputCounters::connect_failed`]) — it outranks `idle`/`waiting`
/// (the connection is provably down, not merely quiet) but never
/// `receiving` (live bytes mean the latch is about to reset).
fn derive_input_state(bitrate_bps: u64, packets_received: u64, connect_failed: bool) -> String {
    if bitrate_bps > 0 {
        "receiving"
    } else if connect_failed {
        "connect_failed"
    } else if packets_received > 0 {
        "idle"
    } else {
        "waiting"
    }
    .to_string()
}

/// Derive output connection state from counters.
/// Called during the 1/sec snapshot — zero hot-path impact.
///
/// Display outputs never increment `packets_sent` / `bytes_sent` (they
/// render locally rather than send over a network), so their two signals
/// mirror the network pair: `display_frames_advancing` (frames flipped
/// within [`DISPLAY_FRAMES_STALL_WINDOW`] — the bitrate analogue) drives
/// `active`, and the cumulative `display_frames_displayed` (the
/// `packets_sent` analogue) decays a panel frozen mid-run to `idle`
/// instead of latching `active` forever off the lifetime counter. Pass
/// `(0, false)` for non-display outputs — their derivation is unchanged.
fn derive_output_state(
    bitrate_bps: u64,
    packets_sent: u64,
    packets_dropped: u64,
    display_frames_displayed: u64,
    display_frames_advancing: bool,
    connect_failed: bool,
) -> String {
    if bitrate_bps > 0 || display_frames_advancing {
        "active"
    } else if connect_failed {
        // Ahead of `idle` deliberately: an output that is retrying a peer
        // that will not answer is a fault, and `idle` is the string the
        // manager also uses for "this flow is stopped".
        "connect_failed"
    } else if packets_sent > 0 || display_frames_displayed > 0 {
        "idle"
    } else if packets_dropped > 0 {
        "dropping"
    } else {
        "waiting"
    }
    .to_string()
}

/// Derive flow health from available metrics (RP 2129 M6).
/// Called during the 1/sec snapshot — zero hot-path impact.
/// Derive a flow's overall [`FlowHealth`] **and** the structured list of
/// reasons that explain it. Each triggered condition becomes one
/// [`HealthReason`] carrying its own severity; the returned badge is the
/// maximum severity across them (`Healthy` when none fire), so the badge and
/// its explanation can never disagree.
///
/// This is a behaviour-preserving rework of the previous priority-ordered
/// early-return chain: every condition the old code checked still maps to a
/// reason of the same severity, and because the badge is the max, the result
/// is identical in every realistic case. The only divergence is two
/// physically-contradictory "no data flowing" combinations (zero bitrate
/// *and* a Priority-1 or all-slots-stalled fault, which can't co-occur — a
/// dead feed has no packets to throw CC/PMT errors): there the badge now
/// resolves to `Critical` instead of `Error`, i.e. strictly more severe and
/// fail-safe, never masking.
fn derive_flow_health(
    bitrate_bps: u64,
    packets_lost: u64,
    srt_recv_dropped: u64,
    srt_latency: Option<(i32, f64)>,
    tr101290: &Option<Tr101290Stats>,
    bandwidth_exceeded: bool,
    bandwidth_blocked: bool,
    bandwidth_limit_mbps: Option<f64>,
    assembly_health: Option<&crate::stats::models::AssemblyHealth>,
) -> (FlowHealth, Vec<crate::stats::models::HealthReason>) {
    use crate::stats::models::HealthReason;
    let mut reasons: Vec<HealthReason> = Vec::new();

    // ── TR-101290 Priority 1 — the most severe transport faults ──
    if let Some(tr) = tr101290 {
        if tr.sync_loss_count > 0 {
            reasons.push(HealthReason {
                code: "tr101290_sync_loss".to_string(),
                severity: FlowHealth::Critical,
                detail: "TS sync loss — input signal lost or unparseable (TR-101290 Priority 1)"
                    .to_string(),
            });
        } else if !tr.priority1_ok {
            // Name the implicated P1 category from the WINDOWED counters
            // (plus the missing-PID gauge) — these are exactly the terms
            // `priority1_ok` gates on, so the detail describes what is
            // failing *now*. The cumulative lifetime totals would instead
            // list every category that ever fired (e.g. a long-resolved
            // start-up CC glitch surfacing during an unrelated PID outage).
            let mut parts: Vec<&str> = Vec::new();
            if tr.window_pat_errors > 0 {
                parts.push("PAT timeout");
            }
            if tr.window_pmt_errors > 0 {
                parts.push("PMT timeout");
            }
            if tr.window_pid_errors > 0 || tr.missing_continuous_pids > 0 {
                parts.push("missing ES PID");
            }
            if tr.window_cc_errors > 0 {
                parts.push("continuity-counter errors");
            }
            let detail = if parts.is_empty() {
                "Transport errors (TR-101290 Priority 1)".to_string()
            } else {
                format!("{} (TR-101290 Priority 1)", parts.join(", "))
            };
            reasons.push(HealthReason {
                code: "tr101290_p1".to_string(),
                severity: FlowHealth::Error,
                detail,
            });
        }
    }

    // ── No data flowing — distinct from a bandwidth block (handled below) ──
    if bitrate_bps == 0 && !bandwidth_blocked {
        reasons.push(HealthReason {
            code: "no_data".to_string(),
            severity: FlowHealth::Critical,
            detail: "No data flowing — input bitrate is zero".to_string(),
        });
    }

    // ── Bandwidth-limit enforcement: a hard block dominates a soft exceed ──
    if bandwidth_blocked {
        reasons.push(HealthReason {
            code: "bandwidth_blocked".to_string(),
            severity: FlowHealth::Error,
            detail: "Flow blocked — packets dropped by bandwidth-limit enforcement".to_string(),
        });
    } else if bandwidth_exceeded {
        let detail = match bandwidth_limit_mbps {
            Some(limit) => format!(
                "Ingest {:.1} Mbps exceeds the {:.0} Mbps limit",
                bitrate_bps as f64 / 1_000_000.0,
                limit
            ),
            None => "Ingest bitrate exceeds the configured bandwidth limit".to_string(),
        };
        reasons.push(HealthReason {
            code: "bandwidth_exceeded".to_string(),
            severity: FlowHealth::Warning,
            detail,
        });
    }

    // ── SRT too-late drops: the receiver gave up waiting for these ──
    //
    // Same thresholds as sequence-gap loss below, but its own code: the
    // remedy is different (more latency, or a path that loses less) and the
    // generic "packet loss" wording sends people looking at the wrong thing.
    // Cumulative since the flow started, like sequence loss, and on purpose:
    // packet loss raises no event, so this reason is the only lasting trace
    // of a burst, and a windowed count would read green between bursts on a
    // link that keeps losing.
    if srt_recv_dropped > 0 {
        let hint = match srt_latency {
            Some((latency_ms, rtt_ms)) if latency_ms > 0 => format!(
                " (latency {latency_ms} ms, RTT {rtt_ms:.0} ms — SRT needs roughly 4× RTT to recover a loss)"
            ),
            _ => String::new(),
        };
        reasons.push(HealthReason {
            code: "srt_recv_dropped".to_string(),
            severity: if srt_recv_dropped > 100 {
                FlowHealth::Error
            } else {
                FlowHealth::Warning
            },
            detail: format!(
                "Since the flow started, SRT has dropped {srt_recv_dropped} packets that arrived too late to play{hint}"
            ),
        });
    }

    // ── Packet loss: high loss is significant, any loss is a warning ──
    if packets_lost > 100 {
        reasons.push(HealthReason {
            code: "packet_loss_high".to_string(),
            severity: FlowHealth::Error,
            detail: format!("High packet loss — {} packets lost", packets_lost),
        });
    } else if packets_lost > 0 {
        reasons.push(HealthReason {
            code: "packet_loss".to_string(),
            severity: FlowHealth::Warning,
            detail: format!("Packet loss — {} packets lost", packets_lost),
        });
    }

    // ── Assembly slot liveness (assembled / PID-bus flows only) ──
    //
    // The flow-level input bitrate is the SUM over every referenced input,
    // so live-but-unwired inputs keep it > 0 while the assembly's actual
    // sources are dead — the bitrate term can't see that. Judge the plan's
    // own slot liveness instead: every slot stalled = no media leaving the
    // assembler (Error); a partial stall degrades (Warning). Stall
    // detection is stream-type-aware, so sparse essences never trip this.
    if let Some(ah) = assembly_health {
        if ah.total_slots > 0 && ah.stalled_slot_count >= ah.total_slots {
            reasons.push(HealthReason {
                code: "assembly_all_stalled".to_string(),
                severity: FlowHealth::Error,
                detail: format!(
                    "All {} assembly slot(s) stalled — no media leaving the assembler",
                    ah.total_slots
                ),
            });
        } else if ah.stalled_slot_count > 0 {
            let slots: Vec<String> = ah
                .stalled_slots
                .iter()
                .take(4)
                .map(|s| format!("program {} (PID 0x{:04X})", s.program_number, s.out_pid))
                .collect();
            let detail = if slots.is_empty() {
                format!(
                    "{} of {} assembly slot(s) stalled",
                    ah.stalled_slot_count, ah.total_slots
                )
            } else {
                format!(
                    "{} of {} assembly slot(s) stalled: {}",
                    ah.stalled_slot_count,
                    ah.total_slots,
                    slots.join(", ")
                )
            };
            reasons.push(HealthReason {
                code: "assembly_slot_stalled".to_string(),
                severity: FlowHealth::Warning,
                detail,
            });
        }
        // A seq-aware Hitless slot that fell back to primary preference
        // still carries media, but merges nothing: the protection it was
        // configured for is gone for as long as its merger runs.
        if !ah.unsequenced_hitless_slots.is_empty() {
            let slots: Vec<String> = ah
                .unsequenced_hitless_slots
                .iter()
                .take(4)
                .map(|s| {
                    format!(
                        "program {} (PID 0x{:04X}), {} leg '{}'",
                        s.program_number, s.out_pid, s.leg, s.input_id
                    )
                })
                .collect();
            reasons.push(HealthReason {
                code: "hitless_seq_aware_leg_unsequenced".to_string(),
                severity: FlowHealth::Warning,
                detail: format!(
                    "{} seq-aware Hitless slot(s) fell back to primary preference — a leg carries \
                     no upstream sequence number to merge on: {}",
                    ah.unsequenced_hitless_slots.len(),
                    slots.join(", ")
                ),
            });
        }
    }

    // ── TR-101290 Priority 2 — PCR/PTS accuracy, CRC, TEI ──
    if let Some(tr) = tr101290
        && !tr.priority2_ok {
            // Windowed counters again — match the `priority2_ok` gate so the
            // named categories reflect the current window, not lifetime totals.
            let mut parts: Vec<&str> = Vec::new();
            if tr.window_pcr_accuracy_errors > 0 {
                parts.push("PCR accuracy");
            }
            if tr.window_pcr_discontinuity_errors > 0 {
                parts.push("PCR discontinuity");
            }
            if tr.window_pts_errors > 0 {
                parts.push("PTS accuracy");
            }
            if tr.window_crc_errors > 0 {
                parts.push("CRC");
            }
            if tr.window_tei_errors > 0 {
                parts.push("transport-error-indicator");
            }
            let detail = if parts.is_empty() {
                "PCR / PTS accuracy errors (TR-101290 Priority 2)".to_string()
            } else {
                format!("{} errors (TR-101290 Priority 2)", parts.join(", "))
            };
            reasons.push(HealthReason {
                code: "tr101290_p2".to_string(),
                severity: FlowHealth::Warning,
                detail,
            });
        }

    // Most-severe-first so the UI leads with the dominant cause; the badge
    // is the worst contributing severity (Healthy when there are none).
    reasons.sort_by(|a, b| b.severity.cmp(&a.severity));
    let health = reasons
        .iter()
        .map(|r| r.severity.clone())
        .max()
        .unwrap_or(FlowHealth::Healthy);
    (health, reasons)
}

/// Global statistics registry that holds all flow stats accumulators.
///
/// Backed by a [`DashMap<String, Arc<FlowStatsAccumulator>>`], keyed by
/// flow ID. Engine tasks register/unregister flows at start-up and
/// shutdown. The REST API reads snapshots via [`Self::all_snapshots`] or
/// [`Self::flow_snapshot`] without blocking the data plane.
pub struct StatsCollector {
    pub flow_stats: DashMap<String, Arc<FlowStatsAccumulator>>,
    /// Shared notifier fired whenever any `ThumbnailAccumulator::store()`
    /// writes a fresh JPEG (flow-level or per-input). The manager WS client
    /// awaits this so thumbnails forward within milliseconds of capture
    /// instead of waiting for a 5s poll tick. Safe to notify from any task;
    /// permits latch even if no consumer is waiting.
    pub thumbnail_update_notify: Arc<tokio::sync::Notify>,
}

impl StatsCollector {
    /// Create an empty stats collector.
    pub fn new() -> Self {
        Self {
            flow_stats: DashMap::new(),
            thumbnail_update_notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Register a new flow and return a shared reference to its
    /// [`FlowStatsAccumulator`]. Inserts the accumulator into the global
    /// `DashMap` keyed by `flow_id`.
    pub fn register_flow(
        &self,
        flow_id: String,
        flow_name: String,
        input_type: String,
    ) -> Arc<FlowStatsAccumulator> {
        let acc = Arc::new(FlowStatsAccumulator::new(
            flow_id.clone(),
            flow_name,
            input_type,
        ));
        self.flow_stats.insert(flow_id, acc.clone());
        acc
    }

    /// Remove a flow's accumulator from the global registry.
    pub fn unregister_flow(&self, flow_id: &str) {
        self.flow_stats.remove(flow_id);
    }

    /// Snapshot every registered flow and return a `Vec` of [`FlowStats`].
    /// Non-rolling variants for HTTP/metrics readers — see
    /// [`FlowStatsAccumulator::snapshot`] for why rolling is owned.
    pub fn all_snapshots_read_only(&self) -> Vec<FlowStats> {
        self.flow_stats
            .iter()
            .map(|entry| entry.value().snapshot_read_only())
            .collect()
    }

    pub fn flow_snapshot_read_only(&self, flow_id: &str) -> Option<FlowStats> {
        self.flow_stats
            .get(flow_id)
            .map(|entry| entry.snapshot_read_only())
    }

    pub fn all_snapshots(&self) -> Vec<FlowStats> {
        self.flow_stats
            .iter()
            .map(|entry| entry.value().snapshot())
            .collect()
    }

    // NOTE: there is deliberately no rolling per-flow `flow_snapshot`.
    // Rolling the TR-101290 windows is owned by the 1 Hz WS publisher, which
    // takes `all_snapshots`; a per-flow rolling read had exactly one caller
    // (`GET /api/v1/stats/{id}`) and that caller was stealing the
    // publisher's window. Observers use `flow_snapshot_read_only`.
}

#[cfg(test)]
mod input_state_tests {
    use super::*;

    fn ah(total: u32, stalled: u32) -> crate::stats::models::AssemblyHealth {
        crate::stats::models::AssemblyHealth {
            total_slots: total,
            stalled_slot_count: stalled,
            stalled_slots: Vec::new(),
            unsequenced_hitless_slots: Vec::new(),
        }
    }

    #[test]
    fn flow_health_all_slots_stalled_is_error_despite_live_input_bytes() {
        // The incident shape: 5 live-but-unwired inputs keep flow input
        // bitrate > 0 while the assembly's only sources are dead.
        let (h, reasons) =
            derive_flow_health(10_000_000, 0, 0, None, &None, false, false, None, Some(&ah(2, 2)));
        assert_eq!(h, FlowHealth::Error);
        assert_eq!(reasons.len(), 1);
        assert_eq!(reasons[0].code, "assembly_all_stalled");
        assert_eq!(reasons[0].severity, FlowHealth::Error);
    }

    #[test]
    fn flow_health_partial_stall_is_warning() {
        let (h, reasons) =
            derive_flow_health(10_000_000, 0, 0, None, &None, false, false, None, Some(&ah(3, 1)));
        assert_eq!(h, FlowHealth::Warning);
        assert_eq!(reasons[0].code, "assembly_slot_stalled");
    }

    #[test]
    fn flow_health_assembly_clean_is_healthy() {
        let (h, reasons) =
            derive_flow_health(10_000_000, 0, 0, None, &None, false, false, None, Some(&ah(2, 0)));
        assert_eq!(h, FlowHealth::Healthy);
        assert!(reasons.is_empty());
    }

    #[test]
    fn flow_health_partial_stall_does_not_mask_no_data_critical() {
        // bitrate 0 must stay Critical even with a partial assembly stall.
        let (h, _) = derive_flow_health(0, 0, 0, None, &None, false, false, None, Some(&ah(3, 1)));
        assert_eq!(h, FlowHealth::Critical);
    }

    #[test]
    fn srt_too_late_drops_degrade_health_with_their_own_reason() {
        // A handful is a warning and names the latency and RTT it was read at.
        let (h, reasons) = derive_flow_health(
            8_000_000, 0, 5, Some((120, 67.0)), &None, false, false, None, None,
        );
        assert_eq!(h, FlowHealth::Warning);
        assert_eq!(reasons.len(), 1);
        assert_eq!(reasons[0].code, "srt_recv_dropped");
        assert!(reasons[0].detail.contains("5 packets"), "{}", reasons[0].detail);
        assert!(reasons[0].detail.starts_with("Since the flow started"), "{}", reasons[0].detail);
        assert!(reasons[0].detail.contains("latency 120 ms"), "{}", reasons[0].detail);
        assert!(reasons[0].detail.contains("RTT 67 ms"), "{}", reasons[0].detail);

        // Past the same threshold as sequence loss it is an error. No other
        // loss is passed (a raw-TS payload has no sequence to gap), so the
        // generic reason stays away; an RTP payload's drops are taken out of
        // the generic term by the snapshot, before it gets here.
        let (h, reasons) =
            derive_flow_health(8_000_000, 0, 19_978, None, &None, false, false, None, None);
        assert_eq!(h, FlowHealth::Error);
        assert_eq!(
            reasons.iter().map(|r| r.code.as_str()).collect::<Vec<_>>(),
            vec!["srt_recv_dropped"]
        );

        // No drops, no reason — a clean SRT input stays healthy.
        let (h, reasons) =
            derive_flow_health(8_000_000, 0, 0, Some((120, 67.0)), &None, false, false, None, None);
        assert_eq!(h, FlowHealth::Healthy);
        assert!(reasons.is_empty());
    }

    #[test]
    fn flow_health_passthrough_unchanged_without_assembly() {
        assert_eq!(
            derive_flow_health(10_000_000, 0, 0, None, &None, false, false, None, None).0,
            FlowHealth::Healthy
        );
        assert_eq!(
            derive_flow_health(0, 0, 0, None, &None, false, false, None, None).0,
            FlowHealth::Critical
        );
    }

    #[test]
    fn flow_health_badge_is_max_severity_with_concurrent_reasons() {
        // Bandwidth exceeded (Warning) + high packet loss (Error) ride
        // together: the badge is the worst, but both reasons are surfaced,
        // most-severe first.
        let (h, reasons) =
            derive_flow_health(24_100_000, 250, 0, None, &None, true, false, Some(20.0), None);
        assert_eq!(h, FlowHealth::Error);
        assert_eq!(reasons.len(), 2);
        assert_eq!(reasons[0].severity, FlowHealth::Error);
        assert_eq!(reasons[0].code, "packet_loss_high");
        assert_eq!(reasons[1].code, "bandwidth_exceeded");
        // The live numbers ride along in the detail string.
        assert!(reasons[1].detail.contains("24.1 Mbps"));
        assert!(reasons[1].detail.contains("20 Mbps"));
    }

    #[test]
    fn flow_health_p1_reason_names_live_cause_not_lifetime_totals() {
        use crate::stats::models::Tr101290Stats;
        // Start-up CC glitch left cc_errors = 5 forever, but this window is
        // clean; the flow is P1-red solely because an advertised PID is
        // currently missing (a sustained gauge). The reason must name the
        // live cause, not the long-resolved CC errors — the windowed
        // counters are exactly what priority1_ok gates on.
        let tr = Some(Tr101290Stats {
            priority1_ok: false,
            priority2_ok: true,
            cc_errors: 5,        // cumulative lifetime — must NOT be named
            window_cc_errors: 0, // clean this window
            missing_continuous_pids: 1,
            ..Default::default()
        });
        let (h, reasons) = derive_flow_health(10_000_000, 0, 0, None, &tr, false, false, None, None);
        assert_eq!(h, FlowHealth::Error);
        let p1 = reasons
            .iter()
            .find(|r| r.code == "tr101290_p1")
            .expect("a P1 reason");
        assert!(p1.detail.contains("missing ES PID"), "got: {}", p1.detail);
        assert!(
            !p1.detail.contains("continuity"),
            "named a long-resolved lifetime CC error: {}",
            p1.detail
        );
    }

    #[test]
    fn flow_health_blocked_suppresses_no_data_and_exceeded() {
        // A hard bandwidth block is the single dominant reason even when
        // bitrate has been throttled to zero and the exceed flag is set.
        let (h, reasons) = derive_flow_health(0, 0, 0, None, &None, true, true, Some(20.0), None);
        assert_eq!(h, FlowHealth::Error);
        assert_eq!(reasons.len(), 1);
        assert_eq!(reasons[0].code, "bandwidth_blocked");
    }

    #[test]
    fn derive_input_state_precedence() {
        // Live bytes always win — even with the failure latch still set
        // (the retry loop resets it on the connect that produced them).
        assert_eq!(derive_input_state(1_000, 10, true), "receiving");
        assert_eq!(derive_input_state(1_000, 10, false), "receiving");
        // No traffic + threshold crossed → connect_failed, regardless of
        // whether an earlier session ever produced packets.
        assert_eq!(derive_input_state(0, 0, true), "connect_failed");
        assert_eq!(derive_input_state(0, 10, true), "connect_failed");
        // Pre-existing semantics unchanged below the threshold.
        assert_eq!(derive_input_state(0, 10, false), "idle");
        assert_eq!(derive_input_state(0, 0, false), "waiting");
    }

    #[test]
    fn derive_output_state_wire_outputs_unchanged() {
        // Network outputs pass (0, false) for the display pair — the
        // pre-existing derivation must be bit-identical.
        assert_eq!(derive_output_state(1_000, 10, 0, 0, false, false), "active");
        assert_eq!(derive_output_state(0, 10, 0, 0, false, false), "idle");
        assert_eq!(derive_output_state(0, 0, 5, 0, false, false), "dropping");
        assert_eq!(derive_output_state(0, 0, 0, 0, false, false), "waiting");
    }

    #[test]
    fn derive_output_state_display_freezes_to_idle() {
        // Frames still advancing → active, exactly as before.
        assert_eq!(derive_output_state(0, 0, 0, 100, true, false), "active");
        // Frozen mid-run (lifetime counter > 0, no advance within the
        // stall window) → idle, NOT the latched-active the cumulative
        // counter used to produce.
        assert_eq!(derive_output_state(0, 0, 0, 100, false, false), "idle");
        // Never displayed a frame → waiting (registration alone isn't
        // activity).
        assert_eq!(derive_output_state(0, 0, 0, 0, false, false), "waiting");
    }

    /// #100: a caller whose peer is gone must not report the same string the
    /// manager uses for a stopped flow. `connect_failed` outranks `idle`
    /// because a lifetime `packets_sent > 0` would otherwise mask it forever
    /// — the output HAS sent, just not since the peer vanished.
    #[test]
    fn derive_output_state_reports_connect_failed_over_idle() {
        assert_eq!(
            derive_output_state(0, 10, 0, 0, false, true),
            "connect_failed"
        );
        assert_eq!(
            derive_output_state(0, 0, 0, 0, false, true),
            "connect_failed"
        );
        // A live output is never masked by a stale failure count.
        assert_eq!(derive_output_state(1_000, 10, 0, 0, false, true), "active");
        // Ordinary paths unchanged.
        assert_eq!(derive_output_state(0, 10, 0, 0, false, false), "idle");
    }
}

#[cfg(test)]
mod bond_throughput_tests {
    use super::*;
    use bonding_protocol::stats::{BondConnStats, PathStats};
    use std::sync::atomic::Ordering;

    /// `bond_handle_to_leg_stats` must derive a per-path rate from the
    /// byte counter in the bond's active direction, sum it into the
    /// aggregate, and ignore the opposite-direction counter. (The
    /// bonding crate declares `throughput_bps` but never writes it, so
    /// this rate has to come from the edge.)
    #[test]
    fn per_path_rate_is_derived_summed_and_direction_correct() {
        let p0 = PathStats::new();
        let p1 = PathStats::new();
        // Sender direction reads bytes_sent. The large bytes_received
        // value is a decoy a sender bond must NOT count.
        p0.bytes_sent.fetch_add(250_000, Ordering::Relaxed); // ~2 Mbps / s
        p0.bytes_received.fetch_add(50_000_000, Ordering::Relaxed); // decoy
        p1.bytes_sent.fetch_add(125_000, Ordering::Relaxed); // ~1 Mbps / s

        let handle = BondStatsHandle {
            flow_id: 7,
            role: BondStatsRole::Sender,
            scheduler: "weighted_rtt".to_string(),
            conn_stats: Arc::new(BondConnStats::default()),
            paths: vec![
                BondPathStatsHandle::new(0, "5G".to_string(), "udp".to_string(), p0.clone()),
                BondPathStatsHandle::new(1, "starlink".to_string(), "udp".to_string(), p1.clone()),
            ],
            oversize_payloads: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };

        // The estimator caches for 1 s, so sample once, wait past the
        // window, then sample again to get a real rate.
        let _ = bond_handle_to_leg_stats(&handle);
        std::thread::sleep(std::time::Duration::from_millis(1_100));
        let legs = bond_handle_to_leg_stats(&handle);

        assert_eq!(legs.paths.len(), 2);
        assert!(legs.paths[0].throughput_bps > 0, "p0 rate should be > 0");
        assert!(legs.paths[1].throughput_bps > 0, "p1 rate should be > 0");
        // Direction: rate tracks the 250 kB of bytes_sent, never the
        // 50 MB bytes_received decoy (which would be ~400 Mbps).
        assert!(
            legs.paths[0].throughput_bps < 20_000_000,
            "sender rate must track bytes_sent, not bytes_received (got {})",
            legs.paths[0].throughput_bps
        );
        // p0 sent 2× p1, so it must carry the higher rate.
        assert!(legs.paths[0].throughput_bps > legs.paths[1].throughput_bps);
        // Aggregate is exactly the sum of the per-path rates.
        assert_eq!(
            legs.throughput_bps,
            legs.paths[0].throughput_bps + legs.paths[1].throughput_bps
        );
    }

    /// A receiver bond reads the bytes_received counter instead.
    #[test]
    fn receiver_direction_reads_bytes_received() {
        let p0 = PathStats::new();
        p0.bytes_received.fetch_add(250_000, Ordering::Relaxed);
        p0.bytes_sent.fetch_add(50_000_000, Ordering::Relaxed); // decoy

        let handle = BondStatsHandle {
            flow_id: 9,
            role: BondStatsRole::Receiver,
            scheduler: String::new(),
            conn_stats: Arc::new(BondConnStats::default()),
            paths: vec![BondPathStatsHandle::new(
                0,
                "wired".to_string(),
                "udp".to_string(),
                p0.clone(),
            )],
            oversize_payloads: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };

        let _ = bond_handle_to_leg_stats(&handle);
        std::thread::sleep(std::time::Duration::from_millis(1_100));
        let legs = bond_handle_to_leg_stats(&handle);

        assert!(legs.paths[0].throughput_bps > 0);
        assert!(
            legs.paths[0].throughput_bps < 20_000_000,
            "receiver rate must track bytes_received, not bytes_sent (got {})",
            legs.paths[0].throughput_bps
        );
        assert_eq!(legs.throughput_bps, legs.paths[0].throughput_bps);
    }

    /// New wire fields: a receiver bond reports the hold servo's
    /// `current_hold_ms` as `hold_ms` plus `session_resets`; a sender
    /// reports its MTU-oversize counter and per-path `rebuilds`, and
    /// omits `hold_ms` entirely (the servo never writes it on the
    /// sender side).
    #[test]
    fn hold_resets_rebuilds_and_oversize_fields_serialize() {
        let conn = Arc::new(BondConnStats::default());
        conn.current_hold_ms.store(840, Ordering::Relaxed);
        conn.session_resets.store(2, Ordering::Relaxed);
        let p0 = PathStats::new();
        p0.rebuilds.fetch_add(3, Ordering::Relaxed);

        let mut handle = BondStatsHandle {
            flow_id: 11,
            role: BondStatsRole::Receiver,
            scheduler: String::new(),
            conn_stats: conn,
            paths: vec![BondPathStatsHandle::new(
                0,
                "lte-0".to_string(),
                "udp".to_string(),
                p0,
            )],
            oversize_payloads: Arc::new(std::sync::atomic::AtomicU64::new(5)),
        };

        let legs = bond_handle_to_leg_stats(&handle);
        assert_eq!(legs.hold_ms, Some(840));
        assert_eq!(legs.session_resets, 2);
        assert_eq!(legs.oversize_payloads, 5);
        assert_eq!(legs.paths[0].rebuilds, 3);
        let json = serde_json::to_value(&legs).unwrap();
        assert_eq!(json["hold_ms"], 840);
        assert_eq!(json["session_resets"], 2);
        assert_eq!(json["oversize_payloads"], 5);
        assert_eq!(json["paths"][0]["rebuilds"], 3);

        // Sender role: hold_ms must be absent on the wire, not 0.
        handle.role = BondStatsRole::Sender;
        let legs = bond_handle_to_leg_stats(&handle);
        assert_eq!(legs.hold_ms, None);
        let json = serde_json::to_value(&legs).unwrap();
        assert!(json.get("hold_ms").is_none());
    }
}

/// Exercises the real accessor `FlowRuntime::hw_session_usage_live`
/// reads from — `FlowStatsAccumulator::active_display_decoder_label` —
/// against a genuinely registered display output whose live decoder
/// atomic transitions. This is the runtime signal the hw_session_usage
/// reconciliation subtracts on; the arithmetic itself is covered by
/// `reconcile_display_decode_sessions` in the flow module.
#[cfg(all(test, feature = "display", target_os = "linux"))]
mod display_decoder_label_accessor_tests {
    use super::*;

    #[test]
    fn active_display_decoder_label_tracks_registration_and_demote() {
        let flow = FlowStatsAccumulator::new(
            "f1".to_string(),
            "flow-1".to_string(),
            "media_player".to_string(),
        );

        // An id that was never registered yields None — the rollup leaves
        // such a (non-existent) output's reservation untouched.
        assert_eq!(flow.active_display_decoder_label("nope"), None);

        // Register a display output and attach its live counters, as the
        // display task does at startup. `decoder_kind` here is the frozen
        // registration string; the live atomic starts `Unset`.
        let out =
            flow.register_output("d1".to_string(), "hdmi".to_string(), "display".to_string());
        let counters = Arc::new(DisplayStatsCounters::default());
        out.set_display_stats(counters.clone(), "1920x1080", 60, "nv12", "qsv");

        // Unset before any decode decision → the reservation is kept
        // (`hw_session_usage_live` only subtracts on an explicit CPU state).
        assert_eq!(
            flow.active_display_decoder_label("d1"),
            Some(DisplayDecoderLabel::Unset),
        );

        // HW open succeeds → zero-copy label; nothing to reconcile.
        counters.set_active_decoder_label(DisplayDecoderLabel::VaapiZeroCopy);
        assert_eq!(
            flow.active_display_decoder_label("d1"),
            Some(DisplayDecoderLabel::VaapiZeroCopy),
        );

        // Runtime HW→CPU demote publishes CpuHwUnavailable — the exact
        // signal the reconciliation drops a decode session on.
        counters.set_active_decoder_label(DisplayDecoderLabel::CpuHwUnavailable);
        assert_eq!(
            flow.active_display_decoder_label("d1"),
            Some(DisplayDecoderLabel::CpuHwUnavailable),
        );

        // A non-display output has no display handle → None, so the rollup
        // never mistakes it for a demoted display decoder.
        flow.register_output("u1".to_string(), "udp".to_string(), "udp".to_string());
        assert_eq!(flow.active_display_decoder_label("u1"), None);
    }
}

#[cfg(test)]
mod input_audio_replacer_stats_tests {
    use super::*;

    /// An ingress audio re-encode reports its replacer's counters — source
    /// PID, pre-PMT drops, timeline corrections, silence inserted, samples
    /// dropped — on the input snapshot's `audio_encode_stats`, as an
    /// output's does. They were written as literal zeros.
    #[test]
    fn the_input_snapshot_carries_the_ingress_audio_replacer_counters() {
        let flow = FlowStatsAccumulator::new("f1".to_string(), "flow-1".to_string(), "srt".to_string());
        flow.set_active_input_id("in-1");
        flow.set_input_encode_stats(
            "in-1",
            Arc::new(crate::engine::audio_encode::EncodeStats::default()),
            "aac_lc",
            48_000,
            2,
            128,
        );
        let r = Arc::new(crate::engine::ts_audio_replace::TsAudioReplacerStats::default());
        r.source_pid.store(0x101, Ordering::Relaxed);
        r.source_stream_type.store(0x03, Ordering::Relaxed);
        r.pre_pmt_dropped_packets.store(7, Ordering::Relaxed);
        r.timeline_corrections.store(3, Ordering::Relaxed);
        r.silence_inserted_samples.store(1_152, Ordering::Relaxed);
        r.dropped_samples.store(480, Ordering::Relaxed);
        flow.set_input_audio_replacer_stats("in-1", Some(r));
        let e = flow.snapshot().input.audio_encode_stats.expect("an ingress audio encode");
        assert_eq!((e.source_pid, e.source_stream_type), (0x101, 0x03));
        assert_eq!(e.pre_pmt_dropped_packets, 7);
        assert_eq!(e.timeline_corrections, 3);
        assert_eq!(e.silence_inserted_samples, 1_152);
        assert_eq!(e.dropped_samples, 480);
        // Removed with the input.
        flow.remove_av_skew_reporter("in-1");
        let e = flow.snapshot().input.audio_encode_stats.expect("the encode handle stays");
        assert_eq!(e.timeline_corrections, 0);
    }
}

#[cfg(test)]
mod master_clock_stats_tests {
    use super::*;
    use crate::engine::master_clock::MasterClockHandle;

    /// What last fed the PLL reaches the flow's `master_clock` block: the
    /// telemetry computed it, and the copy into the stats dropped it, so no
    /// stats field said whether a `sender_timestamp` flow ran on the
    /// sender's clock or on PCR.
    #[test]
    fn the_master_clock_block_names_what_fed_the_pll() {
        let flow = FlowStatsAccumulator::new("f1".into(), "flow-1".into(), "srt".into());
        let (handle, pll) = MasterClockHandle::source_pcr_pll("in-1");

        flow.set_master_clock_telemetry(handle.telemetry());
        let mc = flow.snapshot().master_clock.expect("a master clock block");
        assert_eq!(mc.rate_source.as_deref(), Some("none"), "before the first sample");

        pll.record_sample_at(27_000_000, 1_000_000);
        flow.set_master_clock_telemetry(handle.telemetry());
        let mc = flow.snapshot().master_clock.expect("a master clock block");
        assert_eq!(mc.rate_source.as_deref(), Some("pcr"));

        pll.record_sender_timestamp(1_793_429_395_917_554, 1_040_000);
        flow.set_master_clock_telemetry(handle.telemetry());
        let mc = flow.snapshot().master_clock.expect("a master clock block");
        assert_eq!(mc.rate_source.as_deref(), Some("sender_timestamp"));
        let wire = serde_json::to_value(&mc).unwrap();
        assert_eq!(wire["rate_source"], "sender_timestamp");

        // A clock no sample feeds names none, and the key is left out.
        flow.set_master_clock_telemetry(MasterClockHandle::wallclock().telemetry());
        let mc = flow.snapshot().master_clock.expect("a master clock block");
        assert_eq!(mc.rate_source, None);
        assert!(serde_json::to_value(&mc).unwrap().get("rate_source").is_none());
    }
}

#[cfg(test)]
mod buffered_hitless_publication_tests {
    use super::*;
    use crate::redundancy::merger::{ActiveLeg, BufferedHitlessMerger};
    use std::time::Duration;

    fn merger(hold_ms: u64) -> BufferedHitlessMerger<u16> {
        BufferedHitlessMerger::new(Duration::from_millis(hold_ms))
    }

    /// A buffered merger's stats show on the input snapshot only while its
    /// input is the active one, read live from what the merger writes, and
    /// go when its receive loop lets them go. A passive 2022-7 input's
    /// merger used to show under whichever input was active, and a removed
    /// one's last values stayed for the life of the flow.
    #[test]
    fn the_snapshot_shows_the_active_inputs_merger_while_it_runs() {
        let flow = Arc::new(FlowStatsAccumulator::new("f1".into(), "flow-1".into(), "srt".into()));
        let mut held = merger(200);
        let published = BufferedHitlessPublication::new(&flow, "pair", held.stats_handle());

        flow.set_active_input_id("udp");
        assert!(flow.snapshot().input.buffered_hitless.is_none(), "not the active input's");

        flow.set_active_input_id("pair");
        let _ = held.ingest(7, ActiveLeg::Leg1, 7, std::time::Instant::now());
        let snap = flow.snapshot().input.buffered_hitless.expect("the active input's merger");
        assert_eq!((snap.max_path_diff_ms, snap.leg1_packets_received), (200, 1));

        drop(published);
        assert!(flow.snapshot().input.buffered_hitless.is_none(), "gone with its loop");
    }

    /// A PID-bus assembled flow plays from its slots' inputs at once and may
    /// leave its active input unused. The input block describes the active
    /// input, so it shows that input's merger while the assembly plays from
    /// it, none while it does not, and never a slot input's under the active
    /// input's name.
    #[test]
    fn an_assembled_flow_shows_the_active_inputs_merger_only_while_it_plays_from_it() {
        let flow = Arc::new(FlowStatsAccumulator::new("f1".into(), "flow-1".into(), "rtp".into()));
        let _off = BufferedHitlessPublication::new(&flow, "a-spare", merger(100).stats_handle());
        let _on = BufferedHitlessPublication::new(&flow, "b-slot", merger(300).stats_handle());
        flow.on_air.set_assembled(AssembledOnAir {
            inputs: BTreeSet::from(["b-slot".to_string(), "c-audio".to_string()]),
            hitless: Vec::new(),
        });
        flow.set_active_input_id("b-slot");
        let snap = flow.snapshot().input.buffered_hitless.expect("the active input, played from");
        assert_eq!(snap.max_path_diff_ms, 300);

        flow.set_active_input_id("c-audio");
        assert!(flow.snapshot().input.buffered_hitless.is_none(), "not b-slot's under c-audio's name");

        flow.set_active_input_id("a-spare");
        assert!(flow.snapshot().input.buffered_hitless.is_none(), "a-spare is not played from");
    }

    /// An input swapped in place publishes before the old loop has wound
    /// down: the old loop letting go leaves the successor's stats in place.
    #[test]
    fn a_predecessor_letting_go_keeps_its_successors_stats() {
        let flow = Arc::new(FlowStatsAccumulator::new("f1".into(), "flow-1".into(), "rtp".into()));
        flow.set_active_input_id("in-1");
        let old = BufferedHitlessPublication::new(&flow, "in-1", merger(100).stats_handle());
        let _new = BufferedHitlessPublication::new(&flow, "in-1", merger(300).stats_handle());
        drop(old);
        let snap = flow.snapshot().input.buffered_hitless.expect("the successor's");
        assert_eq!(snap.max_path_diff_ms, 300);
    }
}

#[cfg(test)]
mod srt_input_stats_tests {
    use super::*;

    fn flow_with_srt_inputs(ids: &[&str]) -> FlowStatsAccumulator {
        let flow = FlowStatsAccumulator::new("f1".into(), "flow-1".into(), "srt".into());
        for id in ids {
            let meta = InputConfigMeta {
                mode: Some("listener".into()),
                local_addr: None,
                remote_addr: None,
                listen_addr: None,
                bind_addr: None,
                rtsp_url: None,
                whep_url: None,
            };
            flow.per_input_counters
                .insert(id.to_string(), Arc::new(PerInputCounters::new("srt".into(), meta)));
            flow.register_srt_input_stats(id);
        }
        flow.set_active_input_id(ids[0]);
        flow
    }

    /// Publish one poll that finds `new_drops` more too-late drops, through
    /// the same helper the single-socket poller uses, so the snapshot sees
    /// what a running input would.
    fn poll(flow: &FlowStatsAccumulator, id: &str, new_drops: i32, latency_ms: i32, rtt_ms: f64) {
        let srt = flow.srt_input_stats.get(id).unwrap().value().clone();
        crate::srt::connection::publish_leg_stats(
            &srt.leg,
            Some((&srt, SrtInputSocket::Only)),
            &mut crate::srt::connection::LegCursor::default(),
            SrtLegStats {
                pkt_recv_drop_total: new_drops,
                ms_recv_tsbpd_delay: latency_ms,
                rtt_ms,
                ..Default::default()
            },
        );
    }

    fn codes(stats: &FlowStats) -> Vec<&str> {
        stats.health_reasons.iter().map(|r| r.code.as_str()).collect()
    }

    fn srt_reason(stats: &FlowStats) -> Option<&str> {
        stats
            .health_reasons
            .iter()
            .find(|r| r.code == "srt_recv_dropped")
            .map(|r| r.detail.as_str())
    }

    fn own_drops(stats: &FlowStats, id: &str) -> Option<u64> {
        let live = stats.inputs_live.as_ref().expect("inputs registered");
        live.iter().find(|l| l.input_id == id).unwrap().srt_recv_dropped
    }

    #[test]
    fn a_polled_input_publishes_its_stats_and_drops() {
        let flow = flow_with_srt_inputs(&["main"]);
        poll(&flow, "main", 42, 120, 30.0);
        let snap = flow.snapshot();
        assert_eq!(snap.input.srt_stats.as_ref().map(|s| s.rtt_ms), Some(30.0));
        assert_eq!(snap.input.packets_lost, 42);
        let reason = srt_reason(&snap).expect("drops raise their own reason");
        assert!(reason.contains("latency 120 ms, RTT 30 ms"), "{reason}");
    }

    /// An RTP-framed payload's dropped packet is also a sequence gap: one
    /// loss, one count, one reason.
    #[test]
    fn rtp_framed_drops_are_not_counted_twice() {
        let flow = flow_with_srt_inputs(&["main"]);
        flow.srt_input_stats.get("main").unwrap().rtp_framed.store(true, Ordering::Relaxed);
        flow.input_loss.store(60, Ordering::Relaxed);
        poll(&flow, "main", 60, 120, 30.0);
        let snap = flow.snapshot();
        assert_eq!(snap.input.packets_lost, 60);
        assert!(codes(&snap).contains(&"srt_recv_dropped"));
        assert!(!codes(&snap).contains(&"packet_loss"), "{:?}", codes(&snap));

        // Gaps SRT's drops do not explain (loss upstream of SRT) still are.
        flow.input_loss.store(75, Ordering::Relaxed);
        let snap = flow.snapshot();
        assert_eq!(snap.input.packets_lost, 75);
        let generic = snap.health_reasons.iter().find(|r| r.code == "packet_loss").unwrap();
        assert!(generic.detail.contains("15 packets"), "{}", generic.detail);
    }

    /// The drops stay taken out of the sequence gaps once the operator cuts
    /// away from the RTP-framed input: they were the flow's when they
    /// happened, and they are sequence gaps for good.
    #[test]
    fn rtp_framed_drops_stay_counted_once_after_a_take() {
        let flow = flow_with_srt_inputs(&["main", "backup"]);
        flow.srt_input_stats.get("main").unwrap().rtp_framed.store(true, Ordering::Relaxed);
        flow.input_loss.store(60, Ordering::Relaxed);
        poll(&flow, "main", 60, 120, 30.0);

        flow.set_active_input_id("backup");
        let snap = flow.snapshot();
        assert_eq!(snap.input.packets_lost, 60);
        assert!(!codes(&snap).contains(&"packet_loss"), "{:?}", codes(&snap));
        assert!(srt_reason(&snap).is_some_and(|r| r.contains("60 packets")));

        // Raw-TS drops on the new input add to them.
        poll(&flow, "backup", 40, 120, 30.0);
        let snap = flow.snapshot();
        assert_eq!(snap.input.packets_lost, 100);
        assert!(!codes(&snap).contains(&"packet_loss"), "{:?}", codes(&snap));
        assert!(srt_reason(&snap).is_some_and(|r| r.contains("100 packets")));
    }

    /// A drop polled while the input is on air is counted even when the
    /// RTP gap the recv loop should see for it never was (it takes a gap of
    /// 1000 or more for a source restart).
    #[test]
    fn an_rtp_drop_with_no_gap_counted_is_still_lost() {
        let flow = flow_with_srt_inputs(&["main"]);
        flow.srt_input_stats.get("main").unwrap().rtp_framed.store(true, Ordering::Relaxed);
        flow.input_loss.store(5, Ordering::Relaxed);
        poll(&flow, "main", 1_200, 120, 30.0);
        let snap = flow.snapshot();
        assert_eq!(snap.input.packets_lost, 1_200);
        assert!(!codes(&snap).contains(&"packet_loss"), "{:?}", codes(&snap));
    }

    #[test]
    fn raw_ts_drops_add_to_the_sequence_loss() {
        let flow = flow_with_srt_inputs(&["main"]);
        flow.input_loss.store(5, Ordering::Relaxed);
        poll(&flow, "main", 60, 120, 30.0);
        assert_eq!(flow.snapshot().input.packets_lost, 65);
    }

    /// A lossy warm standby is shown on its own entry, not on the on-air
    /// flow, and the flow's `srt_stats` is always the on-air socket's.
    /// Cutting to it does not bring its history with it.
    #[test]
    fn a_standby_inputs_drops_and_link_stay_its_own() {
        let flow = flow_with_srt_inputs(&["main", "backup"]);
        poll(&flow, "main", 0, 120, 20.0);
        poll(&flow, "backup", 150, 120, 180.0);
        let snap = flow.snapshot();
        assert!(srt_reason(&snap).is_none(), "{:?}", codes(&snap));
        assert_eq!(snap.input.packets_lost, 0);
        assert_eq!(snap.input.srt_stats.as_ref().map(|s| s.rtt_ms), Some(20.0));
        assert_eq!(own_drops(&snap, "main"), Some(0));
        assert_eq!(own_drops(&snap, "backup"), Some(150));

        // The standby's reconnect clears its own stats, not the on-air one's.
        flow.srt_input_stats.get("backup").unwrap().leg.send_replace(None);
        assert_eq!(flow.snapshot().input.srt_stats.map(|s| s.rtt_ms), Some(20.0));

        // Cut to it: what it dropped as a standby stays its own.
        flow.set_active_input_id("backup");
        let snap = flow.snapshot();
        assert_eq!(snap.input.packets_lost, 0);
        assert!(srt_reason(&snap).is_none(), "{:?}", codes(&snap));

        // What it drops on air is the flow's.
        poll(&flow, "backup", 20, 120, 180.0);
        let snap = flow.snapshot();
        assert_eq!(snap.input.packets_lost, 20);
        assert!(srt_reason(&snap).is_some_and(|r| r.contains("20 packets")));
        assert_eq!(own_drops(&snap, "backup"), Some(170));
    }

    /// `packets_lost` is exported as a Prometheus counter: Takes back and
    /// forth between inputs with different histories never make it fall,
    /// and drops polled before a Take stay counted with no snapshot taken
    /// in between.
    #[test]
    fn packets_lost_never_falls_across_takes() {
        let flow = flow_with_srt_inputs(&["main", "backup"]);
        let mut last = 0;
        let mut step = |flow: &FlowStatsAccumulator| {
            let lost = flow.snapshot().input.packets_lost;
            assert!(lost >= last, "packets_lost fell from {last} to {lost}");
            last = lost;
            lost
        };
        poll(&flow, "backup", 150, 120, 180.0);
        poll(&flow, "main", 30, 120, 20.0);
        flow.set_active_input_id("backup");
        assert_eq!(step(&flow), 30);
        poll(&flow, "backup", 20, 120, 180.0);
        poll(&flow, "main", 500, 120, 20.0);
        assert_eq!(step(&flow), 50);
        flow.set_active_input_id("main");
        assert_eq!(step(&flow), 50);
        flow.set_active_input_id("backup");
        assert_eq!(step(&flow), 50);
    }

    /// The reason's hint is the link the flow's drops came from, still after
    /// a cut away from it to a clean input.
    #[test]
    fn the_hint_is_the_link_that_dropped_on_air() {
        let flow = flow_with_srt_inputs(&["main", "backup"]);
        poll(&flow, "main", 30, 120, 20.0);
        flow.set_active_input_id("backup");
        poll(&flow, "backup", 0, 500, 180.0);
        let snap = flow.snapshot();
        let reason = srt_reason(&snap).expect("main's drops stay counted");
        assert!(reason.contains("latency 120 ms, RTT 20 ms"), "{reason}");
    }

    /// Every input an assembly plays from is on air at once.
    #[test]
    fn an_assembled_flow_counts_every_input_it_plays() {
        let flow = flow_with_srt_inputs(&["video", "audio", "spare"]);
        flow.on_air.set_assembled(AssembledOnAir {
            inputs: BTreeSet::from(["video".to_string(), "audio".to_string()]),
            hitless: Vec::new(),
        });
        poll(&flow, "video", 10, 120, 20.0);
        poll(&flow, "audio", 30, 200, 90.0);
        poll(&flow, "spare", 500, 120, 20.0);
        let snap = flow.snapshot();
        assert_eq!(snap.input.packets_lost, 40);
        let reason = srt_reason(&snap).unwrap();
        assert!(reason.contains("40 packets"), "{reason}");
        // The hint is the link that dropped the most.
        assert!(reason.contains("latency 200 ms, RTT 90 ms"), "{reason}");
        // The flow's active input does not decide what an assembly plays.
        flow.set_active_input_id("spare");
        poll(&flow, "spare", 500, 120, 20.0);
        assert_eq!(flow.snapshot().input.packets_lost, 40);
    }

    /// A removed input takes its telemetry with it. What it dropped on air
    /// stays the flow's, but re-added under the same id as an input that
    /// does not measure SRT drops it reports none, has no SRT stats on air
    /// and is no longer the link the reason's hint names; re-added as an SRT
    /// input it counts from zero.
    #[test]
    fn a_removed_input_does_not_resurrect_its_drops() {
        let flow = flow_with_srt_inputs(&["main", "backup"]);
        flow.set_active_input_id("backup");
        poll(&flow, "backup", 300, 120, 180.0);
        flow.set_active_input_id("main");

        flow.remove_srt_input_stats("backup");
        let snap = flow.snapshot();
        assert_eq!(own_drops(&snap, "backup"), None, "not measured, so not reported");
        assert_eq!(snap.input.packets_lost, 300, "what it dropped on air stays counted");
        let reason = srt_reason(&snap).expect("and so does its reason");
        assert!(!reason.contains("RTT 180 ms"), "the hint names the removed link: {reason}");
        flow.set_active_input_id("backup");
        assert!(flow.snapshot().input.srt_stats.is_none());

        // Re-added as an SRT input again, it counts from zero.
        flow.register_srt_input_stats("backup");
        poll(&flow, "backup", 10, 200, 60.0);
        let snap = flow.snapshot();
        assert_eq!(own_drops(&snap, "backup"), Some(10));
        assert_eq!(snap.input.packets_lost, 310);
        let reason = srt_reason(&snap).unwrap();
        assert!(reason.contains("latency 200 ms, RTT 60 ms"), "{reason}");
    }

    /// One poll of a SMPTE 2022-7 leg whose socket's counters read
    /// `drop_total` too-late drops and `delivered` packets delivered, through
    /// the helper the leg pollers use, `cursor` being that leg's poller's.
    fn poll_leg(
        flow: &FlowStatsAccumulator,
        leg: SrtInputSocket,
        cursor: &mut LegCursor,
        drop_total: i32,
        delivered: i64,
        rtt_ms: f64,
    ) {
        let srt = flow.srt_input_stats.get("pair").unwrap().value().clone();
        let cache = if leg == SrtInputSocket::Leg2 { &srt.leg2 } else { &srt.leg };
        crate::srt::connection::publish_leg_stats(
            cache,
            Some((&srt, leg)),
            cursor,
            SrtLegStats {
                pkt_recv_drop_total: drop_total,
                pkt_recv_unique_total: delivered,
                ms_recv_tsbpd_delay: 120,
                rtt_ms,
                ..Default::default()
            },
        );
    }

    use crate::redundancy::merger::{ActiveLeg, HitlessMerger};
    use crate::srt::connection::LegCursor;

    /// A merged SMPTE 2022-7 pair "pair", on air, as its receive loop and
    /// its two legs' pollers drive it: the loop's merger and what of its
    /// counts the pair has been handed, each leg's poller's cursor, and the
    /// merger's arrival clock.
    struct MergedPair {
        flow: FlowStatsAccumulator,
        srt: Arc<SrtInputStats>,
        merger: HitlessMerger,
        handed: MergerHandoff,
        cursors: [LegCursor; 2],
        now_us: u64,
    }

    impl MergedPair {
        /// The pair with neither leg polled yet.
        fn unpolled() -> Self {
            let flow = flow_with_srt_inputs(&["pair"]);
            let srt = flow.srt_input_stats.get("pair").unwrap().value().clone();
            srt.pair.set_merged(true);
            Self {
                flow,
                srt,
                merger: HitlessMerger::new(),
                handed: MergerHandoff::default(),
                cursors: Default::default(),
                now_us: 0,
            }
        }

        /// Both legs connected and delivering, polled once with nothing
        /// dropped.
        fn new() -> Self {
            let mut pair = Self::unpolled();
            pair.poll(SrtInputSocket::Leg1, 0, 1);
            pair.poll(SrtInputSocket::Leg2, 0, 1);
            pair
        }

        /// The packets of `seqs` reach the merger, a millisecond apart.
        fn merge(&mut self, seqs: impl IntoIterator<Item = u16>) {
            for seq in seqs {
                self.merger.try_merge(seq, ActiveLeg::Leg1, self.now_us);
                self.srt.pair.hand_off(&self.merger, &mut self.handed);
                self.now_us += 1_000;
            }
        }

        /// One poll of `leg`, whose socket has dropped `drop_total` and
        /// delivered `delivered` packets since it connected.
        fn poll(&mut self, leg: SrtInputSocket, drop_total: i32, delivered: i64) {
            let i = usize::from(leg == SrtInputSocket::Leg2);
            poll_leg(&self.flow, leg, &mut self.cursors[i], drop_total, delivered, 20.0);
        }

        /// What the receive loop does when it loses both legs: their pollers
        /// clear the caches, the merger restarts and what it counted is
        /// handed off and settled ([`MergedPair::lose_both`]), and the legs
        /// reconnect, polled by new pollers, while the pair's ledger and the
        /// latest re-anchor's polls carry over. Then 4 s of a clean stream
        /// from `from`, leg 1 back first and leg 2 a second later.
        fn reconnect_both(&mut self, from: u16) {
            self.lose_both();
            self.cursors = Default::default();
            for second in 1..=4u16 {
                self.merge(from + (second - 1) * 1_000..from + second * 1_000);
                let delivered = i64::from(second) * 1_000;
                self.poll(SrtInputSocket::Leg1, 0, delivered);
                if second > 1 {
                    self.poll(SrtInputSocket::Leg2, 0, delivered - 1_000);
                }
            }
        }

        /// The receive loop loses both legs: their pollers clear the caches,
        /// the merger restarts — counting what its window still waited for —
        /// and the pair settles what waits for polls.
        fn lose_both(&mut self) {
            self.srt.leg.send_replace(None);
            self.srt.leg2.send_replace(None);
            self.merger.restart();
            self.srt.pair.hand_off(&self.merger, &mut self.handed);
            self.srt.settle_pair_loss();
        }

        /// The pair's loss waiting in the ledger, and each leg's unmatched
        /// drops, as entries.
        fn ledger_len(&self) -> (usize, [usize; 2]) {
            let ledger = self.srt.pair.ledger.lock().unwrap();
            (ledger.waiting.len(), [0, 1].map(|l| ledger.legs[l].found.len()))
        }

        /// What the flow reports: `(packets_lost, srt_recv_dropped)`, the
        /// latter being both the flow's reason and the input's own count.
        fn lost(&self) -> (u64, u64) {
            let snap = self.flow.snapshot();
            let reason = srt_reason(&snap).is_some();
            let own = own_drops(&snap, "pair").unwrap();
            assert_eq!(reason, own > 0, "the reason is the input's drops: {:?}", codes(&snap));
            (snap.input.packets_lost, own)
        }
    }

    /// RTP legs merge on the sequence number: a drop on one leg is filled
    /// from the other, so the legs' drops stay in their own stats and the
    /// flow counts only what neither leg delivered, once, whichever leg's
    /// poll takes it.
    #[test]
    fn a_merged_2022_7_pair_counts_only_what_neither_leg_delivered() {
        let mut pair = MergedPair::unpolled();
        let mut leg2 = LegCursor::default();
        pair.poll(SrtInputSocket::Leg1, 50, 3_000);
        poll_leg(&pair.flow, SrtInputSocket::Leg2, &mut leg2, 30, 3_000, 90.0);
        let snap = pair.flow.snapshot();
        assert_eq!(snap.input.packets_lost, 0, "the legs' drops were filled");
        assert!(srt_reason(&snap).is_none(), "{:?}", codes(&snap));
        assert_eq!(own_drops(&snap, "pair"), Some(0));
        assert_eq!(snap.input.srt_stats.as_ref().map(|s| s.pkt_recv_drop_total), Some(50));
        assert_eq!(snap.input.srt_leg2_stats.as_ref().map(|s| s.pkt_recv_drop_total), Some(30));

        // Both legs drop 4 seqs, which then leave the merger's window.
        pair.merge((0..3_000u16).filter(|s| !(500..504).contains(s)));
        poll_leg(&pair.flow, SrtInputSocket::Leg2, &mut leg2, 34, 6_000, 90.0);
        pair.poll(SrtInputSocket::Leg1, 54, 6_000);
        let snap = pair.flow.snapshot();
        assert_eq!(snap.input.packets_lost, 4);
        assert_eq!(own_drops(&snap, "pair"), Some(4));
        let reason = srt_reason(&snap).expect("the pair's loss is SRT's");
        assert!(reason.contains("4 packets"), "{reason}");
        // The hint is the slower of the two legs.
        assert!(reason.contains("RTT 90 ms"), "{reason}");
    }

    /// Behind a hold, a seq a leg delivered only once the hold had released
    /// past it is the pair's loss, handed off as the merger drops it. No
    /// leg's drops explain it, so it counts as a sequence gap. A restart
    /// after both legs are lost hands nothing off again: the buffered
    /// merger's counts carry on, and so does the hand-off.
    #[test]
    fn a_buffered_mergers_late_fill_is_the_pairs_loss_once() {
        use crate::redundancy::merger::BufferedHitlessMerger;
        use std::time::{Duration, Instant};
        let mut pair = MergedPair::new();
        let mut merger = BufferedHitlessMerger::<u16>::new(Duration::from_millis(50));
        let t0 = Instant::now();
        let _ = merger.ingest(101, ActiveLeg::Leg1, 101, t0);
        let _ = merger.drain_expired(t0 + Duration::from_millis(60));
        let _ = merger.ingest(100, ActiveLeg::Leg2, 100, t0 + Duration::from_millis(80));
        pair.srt.pair.hand_off(&merger, &mut pair.handed);
        merger.restart();
        let _ = merger.ingest(7, ActiveLeg::Leg1, 7, t0 + Duration::from_secs(2));
        pair.srt.pair.hand_off(&merger, &mut pair.handed);
        for delivered in 2..=4 {
            pair.poll(SrtInputSocket::Leg1, 0, delivered);
            pair.poll(SrtInputSocket::Leg2, 0, delivered);
        }
        assert_eq!(pair.lost(), (1, 0));
    }

    /// A burst of a whole merger window or more that both legs dropped
    /// re-anchors the merger, which skips its seqs: the legs' drops confirm
    /// them, and they count as SRT's.
    #[test]
    fn a_burst_of_a_whole_window_both_legs_dropped_is_the_pairs_loss() {
        let mut pair = MergedPair::new();
        pair.merge(0..1_000);
        pair.merge(3_000..4_100);
        pair.poll(SrtInputSocket::Leg1, 2_000, 2_100);
        pair.poll(SrtInputSocket::Leg2, 2_000, 2_100);
        assert_eq!(pair.lost(), (2_000, 2_000));

        // The same with leg 2 never connected: leg 1's drops are the pair's.
        let mut pair = MergedPair::unpolled();
        pair.poll(SrtInputSocket::Leg1, 0, 1);
        pair.merge(0..1_000);
        pair.merge(3_000..4_100);
        pair.poll(SrtInputSocket::Leg1, 2_000, 2_100);
        assert_eq!(pair.lost(), (2_000, 2_000));
    }

    /// A source restarting on a new ISN re-anchors the merger as well, but
    /// libsrt dropped nothing for it: no loss — forward of the old seqs, or
    /// behind them.
    #[test]
    fn a_new_isn_libsrt_dropped_nothing_for_is_no_loss() {
        for (old, new) in [(0..1_000u16, 20_000..22_000u16), (30_000..31_000, 5_000..9_000)] {
            let mut pair = MergedPair::new();
            pair.merge(old.clone());
            pair.merge(new.clone());
            assert_eq!(pair.merger.resets(), 1, "{old:?} -> {new:?}");
            assert!(pair.merger.skipped() > 1_000, "{old:?} -> {new:?}");
            for delivered in [3_000, 4_000, 5_000] {
                pair.poll(SrtInputSocket::Leg1, 0, delivered);
                pair.poll(SrtInputSocket::Leg2, 0, delivered);
            }
            assert_eq!(pair.lost(), (0, 0), "{old:?} -> {new:?}");
        }
    }

    /// Seqs missing from both legs while their sockets dropped nothing were
    /// lost upstream of SRT: sequence-gap loss, not SRT drops, whose remedy
    /// (more latency) would not help. Counted once each leg has had two
    /// polls to show drops for them.
    #[test]
    fn a_gap_both_legs_carried_from_upstream_is_not_an_srt_drop() {
        let mut pair = MergedPair::new();
        pair.merge((0..3_000).filter(|s| !(1_000..1_050).contains(s)));
        pair.poll(SrtInputSocket::Leg1, 0, 2_950);
        pair.poll(SrtInputSocket::Leg2, 0, 2_950);
        assert_eq!(pair.lost(), (0, 0), "waiting for the legs' drops");
        for delivered in [3_950, 4_950] {
            pair.poll(SrtInputSocket::Leg1, 0, delivered);
            pair.poll(SrtInputSocket::Leg2, 0, delivered);
        }
        assert_eq!(pair.lost(), (50, 0));
        let snap = pair.flow.snapshot();
        assert!(codes(&snap).contains(&"packet_loss"), "{:?}", codes(&snap));
    }

    /// Seqs both legs' sockets dropped are SRT's, whichever leg is polled
    /// first, the other's drops read only at its own poll.
    #[test]
    fn seqs_both_legs_dropped_are_srt_drops() {
        for first in [SrtInputSocket::Leg1, SrtInputSocket::Leg2] {
            let second =
                if first == SrtInputSocket::Leg1 { SrtInputSocket::Leg2 } else { SrtInputSocket::Leg1 };
            let mut pair = MergedPair::new();
            pair.merge((0..3_000).filter(|s| !(1_000..1_050).contains(s)));
            pair.poll(first, 50, 2_950);
            assert_eq!(pair.lost(), (0, 0), "{first:?}: waits for the other leg's drops");
            pair.poll(second, 50, 2_950);
            assert_eq!(pair.lost(), (50, 50), "{first:?}");
        }
    }

    /// A leg's drops wait for the merger to count them, a window of packets
    /// later, which on a low-rate stream is several polls.
    #[test]
    fn drops_wait_for_the_merger_on_a_low_rate_stream() {
        let mut pair = MergedPair::new();
        pair.merge((0..600).filter(|s| !(500..510).contains(s)));
        for poll in 1..=5 {
            pair.poll(SrtInputSocket::Leg1, 10, 100 * poll);
            pair.poll(SrtInputSocket::Leg2, 10, 100 * poll);
        }
        assert_eq!(pair.lost(), (0, 0), "still inside the window");
        pair.merge(600..1_600);
        pair.poll(SrtInputSocket::Leg1, 10, 1_590);
        pair.poll(SrtInputSocket::Leg2, 10, 1_590);
        assert_eq!(pair.lost(), (10, 10));
    }

    /// Drops the sibling leg covered are no loss, and expire: they must not
    /// name a later gap from upstream SRT's.
    #[test]
    fn drops_a_sibling_leg_covered_are_no_loss() {
        let mut pair = MergedPair::new();
        // Leg 1 drops 50 seqs leg 2 delivers; then leg 2 drops 30 leg 1 does.
        pair.merge(0..3_000);
        pair.poll(SrtInputSocket::Leg1, 50, 3_000);
        pair.poll(SrtInputSocket::Leg2, 30, 3_000);
        assert_eq!(pair.lost(), (0, 0));
        // A merger window and two polls of each leg later, a gap of 20 from
        // upstream: both legs delivered every packet libsrt got.
        let mut delivered = 3_000;
        for _ in 0..4 {
            delivered += 2_000;
            pair.poll(SrtInputSocket::Leg1, 50, delivered);
            pair.poll(SrtInputSocket::Leg2, 30, delivered);
        }
        pair.merge((3_000..8_000).filter(|s| !(4_000..4_020).contains(s)));
        for _ in 0..3 {
            delivered += 2_000;
            pair.poll(SrtInputSocket::Leg1, 50, delivered);
            pair.poll(SrtInputSocket::Leg2, 30, delivered);
        }
        assert_eq!(pair.lost(), (20, 0));
    }

    /// Each leg's libsrt counts a shared burst's drops when that leg plays
    /// its first packet after it, so legs of 120 and 300 ms latency count
    /// them 180 ms apart, and the slower leg can be polled in between. The
    /// burst waits for that leg's next polls: it used to be counted at the
    /// poll that took the re-anchor, against the slower leg's empty count,
    /// and come to nothing. 10 Mbps, a 2 000-seq outage.
    #[test]
    fn a_shared_burst_counts_whatever_the_legs_latencies() {
        for slow_leg_delivering in [true, false] {
            let mut pair = MergedPair::new();
            pair.merge(0..1_000);
            // Leg 1 (120 ms) plays past the outage: its drops, and the jump.
            pair.merge(3_000..3_010);
            pair.poll(SrtInputSocket::Leg1, 2_000, 1_010);
            // Leg 2 (300 ms) is polled before it has: delivering what it
            // still had from before the outage, or nothing.
            pair.poll(SrtInputSocket::Leg2, 0, if slow_leg_delivering { 1_000 } else { 1 });
            pair.merge(3_010..4_100);
            pair.poll(SrtInputSocket::Leg1, 2_000, 2_100);
            pair.poll(SrtInputSocket::Leg2, 2_000, 2_100);
            assert_eq!(pair.lost(), (2_000, 2_000), "slow leg delivering {slow_leg_delivering}");
        }
    }

    /// At 1 Mbps a re-anchor's last window of skipped seqs leaves the window
    /// over ten seconds of polls; it is confirmed from the same polls as the
    /// rest of the jump, not from the polls it leaves at, by which time the
    /// burst's drops are many polls old.
    #[test]
    fn a_shared_burst_at_a_low_rate_is_counted_whole() {
        let mut pair = MergedPair::new();
        let mut delivered = 1;
        let mut next: u16 = 0;
        // 95 packets a second, both legs polled once a second.
        let mut second = |pair: &mut MergedPair, drops: i32, seqs: std::ops::Range<u16>| {
            delivered += i64::from(seqs.end - seqs.start);
            pair.merge(seqs);
            pair.poll(SrtInputSocket::Leg1, drops, delivered);
            pair.poll(SrtInputSocket::Leg2, drops, delivered);
        };
        for _ in 0..12 {
            second(&mut pair, 0, next..next + 95);
            next += 95;
        }
        // 2 000 both legs lost, then 15 s of stream.
        next += 2_000;
        for _ in 0..15 {
            second(&mut pair, 2_000, next..next + 95);
            next += 95;
        }
        assert_eq!(pair.lost(), (2_000, 2_000));
    }

    /// A leg connected but delivering nothing drops nothing either, so its
    /// empty drop count says nothing about what the other leg lost. Taken
    /// as a leg that could explain the pair's loss, the smaller of the two
    /// counts was always 0: a loss the live leg's SRT dropped was called
    /// upstream, and an outage of a whole window or more on it counted 0.
    #[test]
    fn a_connected_leg_that_delivers_nothing_explains_no_drops() {
        let mut pair = MergedPair::new();
        // Leg 2 goes quiet: connected, delivering nothing.
        pair.poll(SrtInputSocket::Leg2, 0, 1);
        // Leg 1's SRT drops 30 seqs, which nothing fills.
        pair.merge((0..3_000).filter(|s| !(1_000..1_030).contains(s)));
        pair.poll(SrtInputSocket::Leg1, 30, 2_970);
        pair.poll(SrtInputSocket::Leg2, 0, 1);
        assert_eq!(pair.lost(), (30, 30));
        // Then an outage of 2 000 seqs on leg 1.
        pair.merge(5_000..6_100);
        pair.poll(SrtInputSocket::Leg1, 2_030, 4_070);
        pair.poll(SrtInputSocket::Leg2, 0, 1);
        assert_eq!(pair.lost(), (2_030, 2_030));
    }

    /// A re-anchor's skipped seqs are only what the jump passed over. The
    /// legs' other drops are not theirs: ones both legs dropped just after
    /// it are the merger's ordinary loss, counted once, and ones a sibling
    /// leg covered earlier cannot make a source restart a burst. Counted as
    /// all of the legs' shared drops, a 2 850-seq outage followed by 20 more
    /// both legs dropped was 2 890 lost, and a restart with covered drops
    /// pending left `srt_recv_dropped` standing for no loss at all.
    #[test]
    fn a_reanchor_counts_only_the_seqs_it_skipped() {
        let mut pair = MergedPair::new();
        pair.merge(0..1_000);
        // 2 850 both legs lost; then both drop X+100..X+119, X the resume.
        let resume = 1_000 + 2_850;
        pair.merge((resume..resume + 2_200).filter(|s| !(resume + 100..resume + 120).contains(s)));
        for delivered in [2_000, 3_000, 4_000] {
            pair.poll(SrtInputSocket::Leg1, 2_870, delivered);
            pair.poll(SrtInputSocket::Leg2, 2_870, delivered);
        }
        assert_eq!(pair.lost(), (2_870, 2_870));

        // Covered drops on both legs, then a restart on a new ISN.
        let mut pair = MergedPair::new();
        pair.merge(0..3_000);
        pair.poll(SrtInputSocket::Leg1, 40, 3_000);
        pair.poll(SrtInputSocket::Leg2, 25, 3_000);
        pair.poll(SrtInputSocket::Leg1, 40, 3_500);
        pair.poll(SrtInputSocket::Leg2, 25, 3_500);
        pair.merge(30_000..32_000);
        for delivered in [5_500, 6_500, 7_500] {
            pair.poll(SrtInputSocket::Leg1, 40, delivered);
            pair.poll(SrtInputSocket::Leg2, 25, delivered);
        }
        assert_eq!(pair.lost(), (0, 0));

        // A restart, and 5 seqs just after it both legs dropped: the drops
        // are the merger's loss, not the restart's.
        let mut pair = MergedPair::new();
        pair.merge(0..3_000);
        pair.merge((30_000..32_000).filter(|s| !(30_100..30_105).contains(s)));
        for delivered in [5_000, 6_000, 7_000] {
            pair.poll(SrtInputSocket::Leg1, 5, delivered);
            pair.poll(SrtInputSocket::Leg2, 5, delivered);
        }
        assert_eq!(pair.lost(), (5, 5));
    }

    /// A failed stats read comes back zeroed. Taken as a sample, it reset
    /// the poller's baseline and the next good read re-added the socket's
    /// whole drop history; it is no sample.
    #[test]
    fn a_failed_stats_read_does_not_count_a_sockets_drops_again() {
        let flow = flow_with_srt_inputs(&["main"]);
        let srt = flow.srt_input_stats.get("main").unwrap().value().clone();
        let mut cursor = LegCursor::default();
        for (drops, delivered) in [(10, 1_000), (0, 0), (12, 2_000)] {
            crate::srt::connection::publish_leg_stats(
                &srt.leg,
                Some((&srt, SrtInputSocket::Only)),
                &mut cursor,
                SrtLegStats {
                    pkt_recv_drop_total: drops,
                    pkt_recv_unique_total: delivered,
                    ..Default::default()
                },
            );
        }
        assert_eq!(srt.recv_dropped(), 12);
        assert_eq!(flow.snapshot().input.packets_lost, 12);
    }

    /// A leg whose stats reads keep failing stays connected — its cache
    /// keeps its last good reading — and each failed read is a poll of it
    /// that found and delivered nothing. Left out of the ledger, it held the
    /// pair's loss back for as long as the reads failed: an upstream gap the
    /// other leg carried never reached `packets_lost`, nor a burst both legs
    /// dropped, for which the failing leg — delivering, at its last good
    /// read — showed no drops.
    #[test]
    fn a_leg_whose_stats_reads_fail_holds_back_no_loss() {
        let mut pair = MergedPair::new();
        // Leg 2's reads fail from here on: zeroed.
        pair.merge((0..3_000).filter(|s| !(1_000..1_050).contains(s)));
        for delivered in [2_950, 3_950, 4_950] {
            pair.poll(SrtInputSocket::Leg1, 0, delivered);
            pair.poll(SrtInputSocket::Leg2, 0, 0);
        }
        assert_eq!(pair.lost(), (50, 0), "an upstream gap");
        pair.merge((3_000..6_000).filter(|s| !(4_000..4_030).contains(s)));
        pair.poll(SrtInputSocket::Leg1, 30, 5_920);
        pair.poll(SrtInputSocket::Leg2, 0, 0);
        assert_eq!(pair.lost(), (80, 30), "leg 1's drops explain the burst");
        assert!(pair.srt.leg2.borrow().is_some(), "leg 2 stays connected");
    }

    /// A leg whose cache stays up while its poller stops polling — however
    /// that comes about — holds the pair's loss back for no more than ten of
    /// the other leg's polls ([`PAIR_LOSS_MAX_WAIT_POLLS`]), and what waits
    /// stays bounded. It used to wait for good, one entry more for every
    /// poll of the other leg that took loss, none of it ever counted.
    #[test]
    fn the_pairs_loss_waits_boundedly_for_a_leg_that_stops_polling() {
        let mut pair = MergedPair::new();
        // Leg 2 is never polled again; leg 1 takes an upstream gap a second.
        let mut delivered = 1;
        for second in 0..31u16 {
            let from = second * 1_000;
            pair.merge((from..from + 1_000).filter(|s| *s != from + 500));
            delivered += 999;
            pair.poll(SrtInputSocket::Leg1, 0, delivered);
            let (waiting, _) = pair.ledger_len();
            assert!(waiting <= usize::from(PAIR_LOSS_MAX_WAIT_POLLS), "{waiting} waiting");
        }
        for _ in 0..PAIR_LOSS_MAX_WAIT_POLLS {
            pair.poll(SrtInputSocket::Leg1, 0, delivered);
        }
        // Every gap but the last, which has not left the merger's window.
        assert_eq!(pair.lost(), (30, 0));
        assert_eq!(pair.ledger_len().0, 0);
    }

    /// A connected leg that stops delivering keeps its unmatched drops no
    /// more than 30 of its polls ([`PAIR_DROP_MAX_POLLS`]). Kept until it had
    /// delivered a window and a half again, they were still pending when it
    /// resumed, and named a fresh upstream gap SRT's.
    #[test]
    fn a_quiet_legs_drops_expire_and_name_no_later_gap_srts() {
        let mut pair = MergedPair::new();
        // Leg 1 drops 30 seqs leg 2 delivers: no loss.
        pair.merge(0..3_000);
        pair.poll(SrtInputSocket::Leg1, 30, 2_970);
        pair.poll(SrtInputSocket::Leg2, 0, 3_000);
        // Then it goes quiet for 40 s, connected; leg 2 carries the stream.
        let (mut next, mut delivered2) = (3_000u16, 3_000);
        for _ in 0..40 {
            pair.merge(next..next + 1_000);
            (next, delivered2) = (next + 1_000, delivered2 + 1_000);
            pair.poll(SrtInputSocket::Leg1, 30, 2_970);
            pair.poll(SrtInputSocket::Leg2, 0, delivered2);
        }
        // Leg 2 goes, leg 1 resumes, and the source skips 20 seqs.
        pair.srt.leg2.send_replace(None);
        pair.merge((next..next + 3_000).filter(|s| !(next + 1_000..next + 1_020).contains(s)));
        pair.poll(SrtInputSocket::Leg1, 30, 5_950);
        for delivered in [6_950, 7_950] {
            pair.merge(next + 3_000..next + 4_000);
            next += 1_000;
            pair.poll(SrtInputSocket::Leg1, 30, delivered);
        }
        assert_eq!(pair.lost(), (20, 0));
    }

    /// At a packet a second a window and a half of a leg's packets is 25
    /// minutes: a lossy leg's drops the other leg covers piled up an entry a
    /// poll for that long. They stay at 30.
    #[test]
    fn a_legs_drops_stay_bounded_at_a_low_rate() {
        let mut pair = MergedPair::new();
        for poll in 1..=100 {
            // Each second leg 1 drops a packet leg 2 delivers, and plays one.
            pair.merge([2 * poll as u16, 2 * poll as u16 + 1]);
            pair.poll(SrtInputSocket::Leg1, poll, 1 + i64::from(poll));
            pair.poll(SrtInputSocket::Leg2, 0, 1 + 2 * i64::from(poll));
            let (_, found) = pair.ledger_len();
            assert!(found[0] <= PAIR_DROP_MAX_POLLS as usize, "{} entries", found[0]);
        }
        assert_eq!(pair.lost(), (0, 0));
    }

    /// Loss in flight when the receive loop loses both legs is counted once
    /// across the reconnect — to a new merger and hand-off, new pollers —
    /// as far as the drops that outlived the sockets explain it.
    #[test]
    fn loss_in_flight_when_both_legs_reconnect_is_counted_once() {
        // A burst both legs dropped, taken with leg 1's drops before leg 2
        // was polled; then a new ISN, whose re-anchor no poll has taken.
        let mut pair = MergedPair::new();
        pair.merge((0..3_000).filter(|s| !(1_000..1_040).contains(s)));
        pair.poll(SrtInputSocket::Leg1, 40, 2_960);
        pair.merge(30_000..30_010);
        pair.reconnect_both(5_000);
        assert_eq!(pair.lost(), (40, 40));

        // The burst still unpolled: the drops that would have named it SRT's
        // went with the sockets, unread, so it counts as upstream loss.
        let mut pair = MergedPair::new();
        pair.merge((0..3_000).filter(|s| !(1_000..1_040).contains(s)));
        pair.reconnect_both(5_000);
        assert_eq!(pair.lost(), (40, 0));

        // A burst of a whole window, its skipped seqs taken with leg 1's
        // drops: confirmed by them after the reconnect.
        let mut pair = MergedPair::new();
        pair.merge(0..1_000);
        pair.merge(3_000..4_100);
        pair.poll(SrtInputSocket::Leg1, 2_000, 2_100);
        pair.reconnect_both(10_000);
        assert_eq!(pair.lost(), (2_000, 2_000));
        assert_eq!(pair.ledger_len(), (0, [0, 0]));
    }

    /// Both legs lost and the source never back: no poll comes again. A
    /// burst both legs dropped, waiting for leg 2's poll, and a gap the
    /// merger's window still waited for when the legs went — counted, not
    /// left waiting for polls that never come, nor forgotten with the
    /// window, as both used to be.
    #[test]
    fn loss_waiting_when_both_legs_go_for_good_is_counted() {
        let mut pair = MergedPair::new();
        pair.merge((0..3_000).filter(|s| !(1_000..1_040).contains(s)));
        pair.poll(SrtInputSocket::Leg1, 40, 2_960);
        assert_eq!(pair.lost(), (0, 0), "waiting for leg 2's drops");
        // Leg 1 lost 5 seqs just before both legs went; leg 2, behind it,
        // never brought them.
        pair.merge((3_000..3_100).filter(|s| !(3_090..3_095).contains(s)));
        pair.lose_both();
        assert_eq!(pair.lost(), (45, 40));
        assert_eq!(pair.ledger_len(), (0, [0, 0]));
        // Nothing is counted twice when the legs do come back.
        pair.reconnect_both(10_000);
        assert_eq!(pair.lost(), (45, 40));
    }

    /// At 20 packets a second a merger window is 51 s, longer than the 30
    /// polls a leg's drops used to be held: a burst both legs dropped was
    /// counted, but as an upstream gap (`packet_loss`), the drops that named
    /// it SRT's long expired. Held until a window and a half of the pair's
    /// packets has passed them, they name it SRT's (`srt_recv_dropped`).
    #[test]
    fn a_shared_drop_at_a_low_rate_is_named_srts() {
        let mut pair = MergedPair::new();
        let mut delivered = 1;
        let mut next: u16 = 0;
        for second in 0..90 {
            let seqs = next..next + 20;
            next += 20;
            let burst = second == 3;
            delivered += if burst { 15 } else { 20 };
            pair.merge(seqs.filter(|s| !burst || s % 20 >= 5));
            let drops = if second >= 3 { 5 } else { 0 };
            pair.poll(SrtInputSocket::Leg1, drops, delivered);
            pair.poll(SrtInputSocket::Leg2, drops, delivered);
        }
        assert_eq!(pair.lost(), (5, 5));
    }

    /// A lossy leg's drops the other leg covers expire as the pair's packets
    /// pass them, however few of its own it delivers: they cannot name a
    /// later upstream gap SRT's.
    #[test]
    fn a_trickling_legs_covered_drops_expire_with_the_pairs_packets() {
        let mut pair = MergedPair::new();
        // Leg 1 drops 30 seqs leg 2 delivers, then plays a packet a second
        // while leg 2 carries 1 000.
        pair.merge(0..3_000);
        pair.poll(SrtInputSocket::Leg1, 30, 2_970);
        pair.poll(SrtInputSocket::Leg2, 0, 3_000);
        let (mut next, mut delivered1, mut delivered2) = (3_000u16, 2_970, 3_000);
        for _ in 0..5 {
            pair.merge(next..next + 1_000);
            next += 1_000;
            delivered1 += 1;
            delivered2 += 1_000;
            pair.poll(SrtInputSocket::Leg1, 30, delivered1);
            pair.poll(SrtInputSocket::Leg2, 0, delivered2);
        }
        assert_eq!(pair.ledger_len().1, [0, 0], "expired with leg 2's packets");
        // Then a gap from upstream, both legs carrying it.
        pair.merge((next..next + 3_000).filter(|s| !(next + 1_000..next + 1_020).contains(s)));
        for _ in 0..3 {
            delivered1 += 1;
            delivered2 += 1_000;
            pair.poll(SrtInputSocket::Leg1, 30, delivered1);
            pair.poll(SrtInputSocket::Leg2, 0, delivered2);
        }
        assert_eq!(pair.lost(), (20, 0));
    }

    // ── A model of a merged pair ──────────────────────────────────────────
    //
    // Two SRT legs carrying one RTP stream, each with its own latency and
    // poll phase, driving the real `HitlessMerger`, `SrtPair` and pollers'
    // `publish_leg_stats` through every kind of loss the pair accounting
    // tells apart, one at a time, each well clear of the next. libsrt is
    // modelled as it behaves: a packet the network lost on a leg is dropped
    // (counted) when that leg plays the next packet it got, latency later;
    // a leg whose sender sent nothing, or whose socket was down, drops
    // nothing for it.

    /// xorshift64: deterministic, no dependency.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn range(&mut self, lo: u64, hi: u64) -> u64 {
            lo + self.next() % (hi - lo + 1)
        }
    }

    /// What happens in one stretch of a modelled run.
    #[derive(Clone, Copy, Debug)]
    enum PairEvent {
        /// Both legs' networks lose `len` packets.
        SharedOutage { len: u64 },
        /// One leg's network loses `len` packets; the other carries them.
        OneLegDrop { leg: usize, len: u64 },
        /// The source skips `len` RTP seqs: both legs carry the gap.
        UpstreamGap { len: u64 },
        /// The source restarts its RTP seqs `jump` past the old ones —
        /// behind them when `jump` is half the sequence space or more.
        NewIsn { jump: u16 },
        /// One leg's sender sends nothing for `secs`; its socket stays up.
        Silent { leg: usize, secs: u64 },
        /// As `Silent`, with the other leg's network losing `len` packets
        /// meanwhile: under a window, or a whole window or more.
        SilentWithLoss { silent: usize, len: u64 },
        /// One leg's socket goes for `secs` and comes back a new socket.
        Reconnect { leg: usize, secs: u64 },
        /// Both legs' sockets go for `secs`: the receive loop reconnects them
        /// to a new merger, the pair's ledger carrying over.
        BothReconnect { secs: u64 },
        /// One leg's stats reads fail — zeroed, its socket up and delivering
        /// — with both legs' networks losing `len` packets meanwhile.
        FailedReads { failing: usize, len: u64 },
    }

    /// Packet-index ranges of one event, from its first packet `k0`.
    #[derive(Default)]
    struct Effects {
        /// Per leg, packets its network loses.
        lost: [Vec<std::ops::Range<u64>>; 2],
        /// Per leg, packets its sender never sends.
        unsent: [Vec<std::ops::Range<u64>>; 2],
        /// Per leg, packets during which its socket is down.
        down: [Vec<std::ops::Range<u64>>; 2],
        /// Per leg, packets during which its stats reads fail.
        failing: [Vec<std::ops::Range<u64>>; 2],
        /// At packet `k`, the RTP seq jumps by this many more than one.
        jump: Option<(u64, u16)>,
        /// What the pair lost, and how much of it SRT dropped on every leg
        /// delivering at the time.
        lost_total: u64,
        lost_srt: u64,
        /// How long the event takes, in packets.
        packets: u64,
    }

    impl PairEvent {
        fn effects(self, k0: u64, rate: u64) -> Effects {
            let mut e = Effects::default();
            match self {
                PairEvent::SharedOutage { len } => {
                    for leg in &mut e.lost {
                        leg.push(k0..k0 + len);
                    }
                    (e.lost_total, e.lost_srt, e.packets) = (len, len, len);
                }
                PairEvent::OneLegDrop { leg, len } => {
                    e.lost[leg].push(k0..k0 + len);
                    e.packets = len;
                }
                PairEvent::UpstreamGap { len } => {
                    e.jump = Some((k0, len as u16));
                    e.lost_total = len;
                }
                PairEvent::NewIsn { jump } => e.jump = Some((k0, jump.wrapping_sub(1))),
                PairEvent::Silent { leg, secs } => {
                    e.unsent[leg].push(k0..k0 + secs * rate);
                    e.packets = secs * rate;
                }
                PairEvent::SilentWithLoss { silent, len } => {
                    // The loss starts 3 s into the silence, which lasts 4 s
                    // past the window that counts it.
                    let start = k0 + 3 * rate;
                    let packets = 3 * rate + len + 1_024 + 4 * rate;
                    e.unsent[silent].push(k0..k0 + packets);
                    e.lost[1 - silent].push(start..start + len);
                    (e.lost_total, e.lost_srt, e.packets) = (len, len, packets);
                }
                PairEvent::Reconnect { leg, secs } => {
                    e.down[leg].push(k0..k0 + secs * rate);
                    e.packets = secs * rate;
                }
                PairEvent::BothReconnect { secs } => {
                    for leg in &mut e.down {
                        leg.push(k0..k0 + secs * rate);
                    }
                    e.packets = secs * rate;
                }
                PairEvent::FailedReads { failing, len } => {
                    // As `SilentWithLoss`: the loss 3 s in, the reads failing
                    // 4 s past the window that counts it.
                    let start = k0 + 3 * rate;
                    let packets = 3 * rate + len + 1_024 + 4 * rate;
                    e.failing[failing].push(k0..k0 + packets);
                    for leg in &mut e.lost {
                        leg.push(start..start + len);
                    }
                    (e.lost_total, e.lost_srt, e.packets) = (len, len, packets);
                }
            }
            e
        }
    }

    /// One leg of the model: its socket's counters, its poller, and where
    /// it is in the stream.
    struct ModelLeg {
        latency_us: u64,
        next_poll_us: u64,
        /// Packets its network lost since the last it delivered, which its
        /// libsrt drops when it plays the next.
        unplayed: i32,
        drop_total: i32,
        delivered: i64,
        cursor: LegCursor,
        up: bool,
        last_us: u64,
    }

    /// Run one seeded model of a merged pair through every kind of event,
    /// checking after each that the pair counted exactly what it lost, and
    /// SRT exactly what both delivering legs dropped of it; and at every poll
    /// that `packets_lost` never fell, SRT's part never exceeded it and what
    /// the ledger holds stayed bounded.
    fn run_pair_model(seed: u64, rate: u64) {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let period_us = 1_000_000 / rate;
        let mut pair = MergedPair::unpolled();
        let mut legs: Vec<ModelLeg> = (0..2)
            .map(|_| ModelLeg {
                latency_us: rng.range(100_000, 400_000),
                next_poll_us: rng.range(0, 999_999),
                unplayed: 0,
                drop_total: 0,
                delivered: 0,
                cursor: LegCursor::default(),
                up: true,
                last_us: 0,
            })
            .collect();
        let mut events = vec![
            PairEvent::SharedOutage { len: rng.range(5, 800) },
            PairEvent::SharedOutage { len: rng.range(1_100, 20_000) },
            PairEvent::SharedOutage { len: rng.range(33_000, 36_000) },
            PairEvent::OneLegDrop { leg: (rng.next() % 2) as usize, len: rng.range(1, 100) },
            PairEvent::UpstreamGap { len: rng.range(1, 800) },
            PairEvent::NewIsn { jump: rng.range(1_100, 30_000) as u16 },
            PairEvent::NewIsn { jump: rng.range(33_000, 64_000) as u16 },
            PairEvent::Silent { leg: (rng.next() % 2) as usize, secs: rng.range(2, 6) },
            PairEvent::SilentWithLoss { silent: (rng.next() % 2) as usize, len: rng.range(1, 800) },
            PairEvent::SilentWithLoss {
                silent: (rng.next() % 2) as usize,
                len: rng.range(1_100, 5_000),
            },
            PairEvent::Reconnect { leg: (rng.next() % 2) as usize, secs: rng.range(1, 4) },
            PairEvent::BothReconnect { secs: rng.range(1, 4) },
            PairEvent::FailedReads { failing: (rng.next() % 2) as usize, len: rng.range(1, 800) },
            PairEvent::FailedReads {
                failing: (rng.next() % 2) as usize,
                len: rng.range(1_100, 5_000),
            },
        ];
        for i in (1..events.len()).rev() {
            events.swap(i, (rng.next() % (i as u64 + 1)) as usize);
        }
        // Each event 5 s into a stretch that lasts it and 20 s more — or, at
        // a rate where that is shorter, a merger window and a half and 5 s,
        // for its loss to leave the window and be matched.
        let settle = (20 * rate).max(1_024 * 3 / 2 + 5 * rate);
        let mut stretches = Vec::new();
        let mut k = 5 * rate;
        let (mut total, mut srt) = (0, 0);
        for event in &events {
            let fx = event.effects(k, rate);
            total += fx.lost_total;
            srt += fx.lost_srt;
            let end = k + fx.packets + settle;
            stretches.push((*event, fx, end, (total, srt)));
            k = end + 5 * rate;
        }
        let packets = k;
        let in_any = |ranges: &[std::ops::Range<u64>], k: u64| ranges.iter().any(|r| r.contains(&k));
        let effects = |leg: usize, k: u64| -> (bool, bool, bool) {
            let mut fx = (false, false, false);
            for (_, e, _, _) in &stretches {
                fx.0 |= in_any(&e.lost[leg], k);
                fx.1 |= in_any(&e.unsent[leg], k);
                fx.2 |= in_any(&e.down[leg], k);
            }
            fx
        };
        let jumps: Vec<(u64, u16)> = stretches.iter().filter_map(|(_, e, _, _)| e.jump).collect();
        let failing = |leg: usize, k: u64| {
            stretches.iter().any(|(_, e, _, _)| in_any(&e.failing[leg], k))
        };

        let sockets = [SrtInputSocket::Leg1, SrtInputSocket::Leg2];
        let srt_stats = pair.srt.clone();
        let caches = [srt_stats.leg.clone(), srt_stats.leg2.clone()];
        let mut seq: u16 = (rng.next() & 0xFFFF) as u16;
        let mut next_k = [0u64; 2];
        let mut seqs: Vec<u16> = Vec::with_capacity(packets as usize);
        for k in 0..packets {
            if let Some(&(_, extra)) = jumps.iter().find(|(at, _)| *at == k) {
                seq = seq.wrapping_add(extra);
            }
            seqs.push(seq);
            seq = seq.wrapping_add(1);
        }
        let mut last_seen = (0u64, 0u64);
        let mut stretch = 0;
        loop {
            // The next thing to happen: a packet reaching a leg, or a poll.
            let packet_at = |leg: usize| -> Option<u64> {
                (next_k[leg] < packets).then(|| next_k[leg] * period_us + legs[leg].latency_us)
            };
            let mut next: Option<(u64, usize, bool)> = None;
            for leg in 0..2 {
                if let Some(t) = packet_at(leg)
                    && next.is_none_or(|(at, _, _)| t < at)
                {
                    next = Some((t, leg, false));
                }
                let t = legs[leg].next_poll_us;
                if next.is_none_or(|(at, _, _)| t < at) {
                    next = Some((t, leg, true));
                }
            }
            let Some((at, leg, is_poll)) = next else { break };
            if next_k.iter().all(|&k| k >= packets) && is_poll && at > packets * period_us + 2_000_000 {
                break;
            }
            if is_poll {
                let l = &mut legs[leg];
                l.next_poll_us += 1_000_000;
                if !l.up {
                    continue;
                }
                // A failed read comes back zeroed.
                let (drops, delivered) =
                    if failing(leg, at / period_us) { (0, 0) } else { (l.drop_total, l.delivered) };
                poll_leg(&pair.flow, sockets[leg], &mut l.cursor, drops, delivered, 20.0);
                let now = pair.lost();
                assert!(now.0 >= last_seen.0 && now.1 >= last_seen.1, "seed {seed}: counters fell");
                assert!(now.1 <= now.0, "seed {seed}: SRT's part {} over the total {}", now.1, now.0);
                let (waiting, found) = pair.ledger_len();
                assert!(
                    waiting <= 2 * usize::from(PAIR_LOSS_MAX_WAIT_POLLS),
                    "seed {seed}: {waiting} waiting"
                );
                assert!(
                    found.iter().all(|&f| f <= PAIR_DROP_MAX_POLLS as usize),
                    "seed {seed}: {found:?} drop entries"
                );
                last_seen = now;
                while stretch < stretches.len() && at >= stretches[stretch].2 * period_us {
                    let (event, _, _, expected) = &stretches[stretch];
                    assert_eq!(now, *expected, "seed {seed} at {rate} pps: after {event:?}");
                    stretch += 1;
                }
                continue;
            }
            let k = next_k[leg];
            next_k[leg] += 1;
            let (lost, unsent, down) = effects(leg, k);
            let l = &mut legs[leg];
            if down != !l.up {
                if down {
                    // The poller goes with its socket.
                    caches[leg].send_replace(None);
                } else {
                    (l.unplayed, l.drop_total, l.delivered) = (0, 0, 0);
                    l.cursor = LegCursor::default();
                }
                l.up = !down;
                if !legs[0].up && !legs[1].up {
                    // The receive loop restarts its merger and settles.
                    pair.merger.restart();
                    pair.srt.pair.hand_off(&pair.merger, &mut pair.handed);
                    pair.srt.settle_pair_loss();
                }
            }
            if down || unsent {
                continue;
            }
            let l = &mut legs[leg];
            if lost {
                l.unplayed += 1;
                continue;
            }
            // libsrt drops what the network lost as it plays this packet,
            // and delivers in order.
            l.drop_total += std::mem::take(&mut l.unplayed);
            l.delivered += 1;
            l.last_us = (at + rng.next() % 300).max(l.last_us + 1);
            let t = l.last_us;
            let active = if leg == 0 { ActiveLeg::Leg1 } else { ActiveLeg::Leg2 };
            pair.merger.try_merge(seqs[k as usize], active, t);
            pair.srt.pair.hand_off(&pair.merger, &mut pair.handed);
        }
        assert_eq!(stretch, stretches.len(), "seed {seed}: every stretch checked");
    }

    /// The model, over a fixed list of seeds: rates of 20, 95, 950 and 2 400
    /// packets a second (0.2, 1, 10 and 25 Mbps), leg latencies of
    /// 100–400 ms, every kind of event in a seeded order with seeded sizes.
    /// At 20 a merger window is 51 s, past the 30 polls a leg's drops used to
    /// be held, which named every shared drop an upstream gap.
    #[test]
    fn a_modelled_pair_counts_exactly_what_it_lost() {
        for rate in [20, 95, 950, 2_400] {
            for seed in [1, 2, 3, 5] {
                run_pair_model(seed, rate);
            }
        }
    }

    /// Raw TS carries no shared sequence, so the legs fail over rather than
    /// merge: the drops of the leg forwarded reached air, the standby's did
    /// not, and a failover moves which is which.
    #[test]
    fn a_failover_2022_7_pair_counts_the_forwarded_legs_drops() {
        let flow = flow_with_srt_inputs(&["pair"]);
        let srt = flow.srt_input_stats.get("pair").unwrap().value().clone();
        srt.pair.set_merged(false);
        let (mut c1, mut c2) = (LegCursor::default(), LegCursor::default());
        poll_leg(&flow, SrtInputSocket::Leg1, &mut c1, 10, 0, 20.0);
        poll_leg(&flow, SrtInputSocket::Leg2, &mut c2, 99, 0, 90.0);
        assert_eq!(flow.snapshot().input.packets_lost, 10);

        srt.pair.set_forwarding_leg2(true);
        poll_leg(&flow, SrtInputSocket::Leg2, &mut c2, 104, 0, 90.0);
        poll_leg(&flow, SrtInputSocket::Leg1, &mut c1, 110, 0, 20.0);
        let snap = flow.snapshot();
        assert_eq!(snap.input.packets_lost, 15);
        assert_eq!(own_drops(&snap, "pair"), Some(15));
    }

    /// Group stats carry no latency or RTT; a bonded input's hint reads its
    /// connected members'.
    #[test]
    fn a_bonded_inputs_hint_comes_from_its_members() {
        let flow = flow_with_srt_inputs(&["bond"]);
        let srt = flow.srt_input_stats.get("bond").unwrap().value().clone();
        let member = |status: &str, latency: i32, rtt: f64| SrtBondingMemberStats {
            socket_status: status.into(),
            stats: SrtLegStats { ms_recv_tsbpd_delay: latency, rtt_ms: rtt, ..Default::default() },
            ..Default::default()
        };
        crate::srt::connection::publish_bonding_stats(
            &srt.bonding,
            Some(&srt),
            &mut LegCursor::default(),
            SrtBondingStats {
                aggregate: SrtLegStats { pkt_recv_drop_total: 12, ..Default::default() },
                members: vec![
                    member("connected", 250, 40.0),
                    member("connected", 250, 65.0),
                    member("broken", 250, 900.0),
                ],
                ..Default::default()
            },
        );
        let snap = flow.snapshot();
        assert!(snap.input.srt_bonding_stats.is_some());
        assert_eq!(snap.input.packets_lost, 12);
        let reason = srt_reason(&snap).unwrap();
        assert!(reason.contains("latency 250 ms, RTT 65 ms"), "{reason}");
    }
}

#[cfg(test)]
mod egress_pacing_label_tests {
    use super::*;
    use crate::config::models::EgressPacingMode;

    fn output() -> OutputStatsAccumulator {
        OutputStatsAccumulator::new("o".to_string(), "out".to_string(), "udp".to_string())
    }

    /// The label the manager prints and the typed mode the quality watch
    /// reads are set together, first wins for both, and the label is
    /// byte-identical to what the edge reported before the typed mode
    /// existed.
    #[test]
    fn egress_pacing_label_and_mode_are_set_together() {
        let o = output();
        assert_eq!(o.egress_pacing_mode(), None, "unset until spawn resolves it");
        o.set_egress_pacing_effective(EgressPacingMode::Forward, true);
        assert_eq!(o.egress_pacing_effective.get().map(String::as_str), Some("auto (forward)"));
        assert_eq!(o.egress_pacing_mode(), Some(EgressPacingMode::Forward));
        // First wins, for both halves.
        o.set_egress_pacing_effective(EgressPacingMode::Pcr, false);
        assert_eq!(o.egress_pacing_effective.get().map(String::as_str), Some("auto (forward)"));
        assert_eq!(o.egress_pacing_mode(), Some(EgressPacingMode::Forward));

        let o = output();
        o.set_egress_pacing_effective(EgressPacingMode::Servo, false);
        assert_eq!(o.egress_pacing_effective.get().map(String::as_str), Some("servo"));
        assert_eq!(o.egress_pacing_mode(), Some(EgressPacingMode::Servo));
        let o = output();
        o.set_egress_pacing_effective(EgressPacingMode::Pcr, true);
        assert_eq!(o.egress_pacing_effective.get().map(String::as_str), Some("auto (pcr)"));
    }

    /// `reencodes_video` is the runtime truth: false until the TS video
    /// replacer registered its stats.
    #[test]
    fn reencodes_video_follows_the_video_encode_handle() {
        let o = output();
        assert!(!o.reencodes_video());
        o.set_video_encode_stats(
            Arc::new(crate::engine::ts_video_replace::VideoEncodeStats::default()),
            "h264",
            "h264",
            1920,
            1080,
            25.0,
            5_000,
            "x264",
        );
        assert!(o.reencodes_video());
    }
}
