// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! ffmpeg-sidecar audio encoder.
//!
//! Wraps a long-running ffmpeg subprocess as a PCM → compressed-audio
//! encoder. One persistent ffmpeg process per encoded output. Planar f32
//! PCM in via [`AudioEncoder::submit_planar`] (converted internally to
//! interleaved s32le on stdin), framed encoded ES out via
//! [`AudioEncoder::drain`]. stderr is drained concurrently for diagnostics.
//!
//! ## Layering
//!
//! ```text
//! Vec<Vec<f32>>  (planar PCM, channel-major, from AacDecoder)
//!         │
//!         ▼
//! ┌──────────────────────┐
//! │  AudioEncoder        │
//! │  ─ pcm_tx (bounded)  │ ◄── submit_planar() try_send, drop-on-full
//! │  ─ ffmpeg subprocess │
//! │  ─ stdin writer task │
//! │  ─ stdout reader +   │
//! │    per-codec framer  │
//! │  ─ stderr drainer    │
//! │  ─ supervisor        │ (restart with backoff, up to MAX_RESTARTS)
//! └──────────┬───────────┘
//!            ▼
//!  Vec<EncodedFrame>  (codec ES frames with PTS, via drain())
//! ```
//!
//! ## Pure Rust binary
//!
//! ffmpeg is invoked as a runtime subprocess via `tokio::process::Command`,
//! never linked. `testbed/check-binary-purity.sh` continues to pass.
//! When ffmpeg is missing at startup, [`AudioEncoder::spawn`] returns
//! [`AudioEncoderError::FfmpegNotFound`] and the caller is expected to
//! emit a clear failure event and tear down the affected output. Outputs
//! that don't request `audio_encode` keep working unchanged.
//!
//! ## What this module does NOT do
//!
//! - It does NOT decode the input. Decoding is the job of
//!   [`crate::engine::audio_decode::AacDecoder`] (Phase A). The decoder
//!   feeds planar f32 into [`AudioEncoder::submit_planar`].
//! - It does NOT RTP-packetize or container-mux the encoded output.
//!   The per-codec framer emits raw codec frames; the consumer (RTMP
//!   FLV writer, HLS TS muxer, WebRTC RTP packetizer) handles the
//!   container.
//! - It does NOT block. `submit_planar` is non-blocking via a bounded
//!   channel with drop-on-full. Slow ffmpeg → `packets_dropped`, never
//!   cascading backpressure.

#![allow(dead_code)]

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::manager::events::{EventSender, EventSeverity};
use crate::stats::collector::OutputStatsAccumulator;

// ── Public types ────────────────────────────────────────────────────────────

/// Codecs Phase B can produce. The codec×output validity matrix is enforced
/// in `config/validation.rs` (RTMP=AAC family, HLS=AAC+MP2+AC3, WebRTC=Opus).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    AacLc,
    HeAacV1,
    HeAacV2,
    Opus,
    Mp2,
    Ac3,
}

impl AudioCodec {
    /// Parse the wire-format codec name (used in `AudioEncodeConfig.codec`).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "aac_lc" => Some(Self::AacLc),
            "he_aac_v1" => Some(Self::HeAacV1),
            "he_aac_v2" => Some(Self::HeAacV2),
            "opus" => Some(Self::Opus),
            "mp2" => Some(Self::Mp2),
            "ac3" => Some(Self::Ac3),
            _ => None,
        }
    }

    /// Default bitrate (kbps) when the operator does not specify one.
    pub fn default_bitrate_kbps(&self) -> u32 {
        match self {
            Self::AacLc => 128,
            Self::HeAacV1 => 64,
            Self::HeAacV2 => 32,
            Self::Opus => 96,
            Self::Mp2 => 192,
            Self::Ac3 => 192,
        }
    }

    /// PES `stream_id` for this codec in MPEG-TS: an MPEG audio stream id
    /// (0xC0) for MP2 and ADTS AAC, `private_stream_1` (0xBD) for AC-3 —
    /// ATSC A/52 Annex A and ETSI TS 101 154 both carry AC-3 in
    /// private_stream_1, and FFmpeg's `mpegtsenc` does the same. (Opus has
    /// no TS mapping on the outputs that use this.)
    pub fn ts_pes_stream_id(self) -> u8 {
        match self {
            Self::Ac3 => 0xBD,
            Self::AacLc | Self::HeAacV1 | Self::HeAacV2 | Self::Mp2 | Self::Opus => 0xC0,
        }
    }

    /// The most channels this codec's encoder opens at, when that is fewer
    /// than a decoder here can hand out (eight, from a 7.1 AAC or E-AC-3
    /// source): AC-3 5.1, MP2 and Opus stereo. With no channel count
    /// configured, a wider source is converted down to it by the channel
    /// stage's standard downmix (`audio_transcode::override_conversion`);
    /// opened at the source's eight, the encoder refused and the audio was
    /// lost. `None` for AAC, whose encoder takes 7.1.
    pub fn channel_cap(self) -> Option<u8> {
        match self {
            Self::Ac3 => Some(6),
            Self::Mp2 | Self::Opus => Some(2),
            Self::AacLc | Self::HeAacV1 | Self::HeAacV2 => None,
        }
    }

    /// Wire identifier as it appears in tracing / event payloads.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AacLc => "aac_lc",
            Self::HeAacV1 => "he_aac_v1",
            Self::HeAacV2 => "he_aac_v2",
            Self::Opus => "opus",
            Self::Mp2 => "mp2",
            Self::Ac3 => "ac3",
        }
    }
}

/// Resolved encoder parameters: input PCM format + target codec / bitrate
/// / sample rate / channel count.
#[derive(Debug, Clone)]
pub struct EncoderParams {
    pub codec: AudioCodec,
    /// Input PCM sample rate (Hz). Determined from the upstream decoder
    /// (e.g. AacDecoder::sample_rate()).
    pub sample_rate: u32,
    /// Input PCM channel count. From AacDecoder::channels().
    pub channels: u8,
    /// Resolved target bitrate in kbps. Falls back to
    /// [`AudioCodec::default_bitrate_kbps`] if the operator did not set one.
    pub target_bitrate_kbps: u32,
    /// Resolved target sample rate (Hz). Defaults to `sample_rate`.
    pub target_sample_rate: u32,
    /// Resolved target channel count. Defaults to `channels`.
    pub target_channels: u8,
    /// Opus rate-control mode (`"vbr"` / `"cbr"`). `None` keeps the
    /// libopus default (unconstrained VBR). Ignored for non-Opus codecs.
    #[allow(dead_code)] // consumed below in build_ffmpeg_args
    pub opus_vbr_mode: Option<String>,
    /// Opus FEC enable. Ignored for non-Opus.
    #[allow(dead_code)]
    pub opus_fec: bool,
    /// Opus DTX enable. Ignored for non-Opus.
    #[allow(dead_code)]
    pub opus_dtx: bool,
    /// Opus frame duration in ms (5/10/20/40/60). `None` defaults to 20.
    #[allow(dead_code)]
    pub opus_frame_duration_ms: Option<u8>,
}

impl EncoderParams {
    /// Construct with sensible defaults — every field that's optional
    /// (the Opus knobs) starts at `None` / `false`. Required fields
    /// must be passed by the caller. Use struct-update syntax to
    /// override Opus knobs from a `VideoEncodeConfig`-style config:
    ///
    /// ```ignore
    /// EncoderParams {
    ///     opus_vbr_mode: cfg.opus_vbr_mode.clone(),
    ///     opus_fec: cfg.opus_fec,
    ///     opus_dtx: cfg.opus_dtx,
    ///     opus_frame_duration_ms: cfg.opus_frame_duration_ms,
    ///     ..EncoderParams::core(codec, sample_rate, channels, target_bitrate_kbps,
    ///                           target_sample_rate, target_channels)
    /// }
    /// ```
    pub fn core(
        codec: AudioCodec,
        sample_rate: u32,
        channels: u8,
        target_bitrate_kbps: u32,
        target_sample_rate: u32,
        target_channels: u8,
    ) -> Self {
        Self {
            codec,
            sample_rate,
            channels,
            target_bitrate_kbps,
            target_sample_rate,
            target_channels,
            opus_vbr_mode: None,
            opus_fec: false,
            opus_dtx: false,
            opus_frame_duration_ms: None,
        }
    }
}

/// Construction / runtime errors from the encoder.
#[derive(Debug)]
pub enum AudioEncoderError {
    /// ffmpeg was not found in `PATH`.
    FfmpegNotFound,
    /// `tokio::process::Command::spawn` failed.
    FfmpegSpawnFailed(String),
    /// Caller passed a codec that has no ffmpeg command line mapping.
    UnsupportedCodec(AudioCodec),
    /// Input PCM format is invalid (e.g. zero channels).
    InvalidPcmFormat { reason: String },
    /// Supervisor exhausted its restart budget.
    EncoderCrashed { exit_status: String, stderr_tail: String },
    /// Internal channel was closed unexpectedly.
    ChannelClosed,
    /// HE-AAC v1/v2 was requested but the local ffmpeg doesn't have the
    /// `libfdk_aac` encoder built in. The native `aac` encoder hard-rejects
    /// the `aac_he` and `aac_he_v2` profiles, so we refuse to spawn rather
    /// than producing zero output / cryptic ffmpeg `-22` errors.
    HeAacRequiresLibfdk,
}

impl std::fmt::Display for AudioEncoderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FfmpegNotFound => write!(
                f,
                "ffmpeg required for audio_encode but not found in PATH"
            ),
            Self::FfmpegSpawnFailed(e) => write!(f, "failed to spawn ffmpeg: {e}"),
            Self::UnsupportedCodec(c) => write!(f, "unsupported audio codec: {}", c.as_str()),
            Self::InvalidPcmFormat { reason } => write!(f, "invalid PCM format: {reason}"),
            Self::EncoderCrashed { exit_status, stderr_tail } => write!(
                f,
                "audio encoder crashed (exit: {exit_status}): {stderr_tail}"
            ),
            Self::ChannelClosed => write!(f, "audio encoder channel closed"),
            Self::HeAacRequiresLibfdk => write!(
                f,
                "he_aac_v1/he_aac_v2 require an ffmpeg build with libfdk_aac \
                 (the native ffmpeg `aac` encoder does not support the aac_he / \
                 aac_he_v2 profiles). Install ffmpeg with `--enable-libfdk-aac` \
                 (e.g. via the homebrew-ffmpeg/ffmpeg tap on macOS) and restart \
                 the edge node, or switch this output to `aac_lc`."
            ),
        }
    }
}

impl std::error::Error for AudioEncoderError {}

/// One PCM chunk submitted to the encoder. `data` is interleaved s32le.
#[derive(Debug, Clone)]
pub struct PcmChunk {
    pub data: Bytes,
    /// Upstream PTS (90 kHz from the demuxer); propagated through the
    /// encoder so output framers can attach the right timestamp to the
    /// encoded frame.
    pub pts: u64,
}

/// One encoded audio frame emitted by the framer.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub data: Bytes,
    pub pts: u64,
}

/// Lock-free counters for the encode stage. Composed alongside the per-output
/// [`OutputStatsAccumulator`] via [`AudioEncoder::stats_handle`] so the
/// accumulator can read them without taking any locks on the data path.
#[derive(Debug, Default)]
pub struct EncodeStats {
    /// PCM frames that were accepted into the bounded input channel.
    pub pcm_frames_submitted: AtomicU64,
    /// PCM frames dropped because the bounded input channel was full
    /// (slow ffmpeg / restarting supervisor).
    pub pcm_frames_dropped: AtomicU64,
    /// Encoded codec frames successfully pulled out of the bounded output
    /// channel by the consumer ([`AudioEncoder::drain`] / [`AudioEncoder::try_recv`]).
    pub encoded_frames_out: AtomicU64,
    /// Number of times the supervisor has respawned the ffmpeg subprocess.
    pub supervisor_restarts: AtomicU64,
    /// Source audio PID the replacer locked onto. Set by `TsAudioReplacer`
    /// once the PMT is observed. `0` means "not yet known" (no PMT seen
    /// or no recognised audio codec). Surfaced on stats snapshots so
    /// operators can see at a glance which source PID is being transcoded.
    pub source_pid: std::sync::atomic::AtomicU16,
    /// Source audio stream_type byte (e.g. `0x0F` for AAC). Set alongside
    /// `source_pid` once the PMT is observed. `0` means unknown.
    pub source_stream_type: std::sync::atomic::AtomicU8,
}

impl EncodeStats {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn inc_submitted(&self) {
        self.pcm_frames_submitted.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_dropped(&self) {
        self.pcm_frames_dropped.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_out(&self, n: u64) {
        self.encoded_frames_out.fetch_add(n, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_restart(&self) {
        self.supervisor_restarts.fetch_add(1, Ordering::Relaxed);
    }
}

// ── Constants ───────────────────────────────────────────────────────────────

/// Maximum bytes accepted per stdin write before timing out and triggering
/// a restart. Catches a hung ffmpeg process.
const STDIN_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Bounded PCM input channel depth. At 48 kHz / stereo / s32le that's
/// roughly `(64 * 1024 * 4 * 2) / (48000 * 4 * 2)` ≈ 0.7 s of audio buffer
/// for the typical case — plenty for ffmpeg's input pacing without
/// risking unbounded growth on a stuck process.
const PCM_CHANNEL_DEPTH: usize = 64;

/// Bounded encoded output channel depth. Each entry is a single codec
/// frame (≤ ~2 KB), so 256 entries is generous.
const ENCODED_CHANNEL_DEPTH: usize = 256;

/// Maximum process restarts within [`RESTART_WINDOW`] before the
/// supervisor gives up and reports `EncoderCrashed`.
const MAX_RESTARTS: u32 = 5;

/// Sliding window for [`MAX_RESTARTS`].
const RESTART_WINDOW: Duration = Duration::from_secs(60);

/// Maximum exponential-backoff sleep between restarts.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// How long to wait for ffmpeg to exit naturally during graceful shutdown
/// before SIGKILL.
const GRACEFUL_EXIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum stderr tail (bytes) captured for crash reports.
const STDERR_TAIL_BYTES: usize = 4096;

// ── Public API ──────────────────────────────────────────────────────────────

/// Check whether ffmpeg is available on this system. Mirrors
/// [`crate::engine::thumbnail::check_ffmpeg_available`] so callers can
/// gate `audio_encode`-using outputs at startup with a single boolean.
pub fn check_ffmpeg_available() -> bool {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Returns true if the local ffmpeg has the `libfdk_aac` encoder built in.
///
/// HE-AAC v1 / v2 encoding is only reliably supported by `libfdk_aac` —
/// ffmpeg's native `aac` encoder hard-rejects the `aac_he` and `aac_he_v2`
/// profiles with "Profile not supported!", and `aac_at` (Apple AudioToolbox)
/// silently downgrades to LC. We surface this at output startup so HE-AAC
/// configs fail loudly with a clear message instead of producing zero
/// segments / cryptic ffmpeg `-22` errors downstream.
///
/// Cached on first call; subsequent calls return the cached result so we
/// don't fork ffmpeg per output.
pub fn check_libfdk_aac_available() -> bool {
    use std::sync::OnceLock;
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let out = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output();
        match out {
            Ok(o) => {
                let stdout = String::from_utf8_lossy(&o.stdout);
                stdout.lines().any(|line| {
                    // ffmpeg lists encoders as "<flags> <name> ..."; look
                    // for the libfdk_aac entry specifically.
                    let trimmed = line.trim_start();
                    let mut parts = trimmed.split_whitespace();
                    parts.next(); // skip flag column
                    parts.next() == Some("libfdk_aac")
                })
            }
            Err(_) => false,
        }
    })
}

/// Audio encoder supporting two backends:
/// - **In-process fdk-aac** (when `fdk-aac` feature is enabled): AAC-LC,
///   HE-AAC v1, HE-AAC v2 encoded directly via the fdk-aac C library.
///   No subprocess, no pipes, no restart budget. Lower latency.
/// - **ffmpeg subprocess** (always available): All codecs including Opus,
///   MP2, AC-3, and AAC when fdk-aac is disabled.
pub struct AudioEncoder {
    params: EncoderParams,
    backend: EncoderBackend,
    /// Shared lock-free counters exposed to the parent
    /// [`OutputStatsAccumulator`] via [`Self::stats_handle`].
    encode_stats: Arc<EncodeStats>,
    /// Delay of the stages in front of this encoder (a channel / rate
    /// stage), in 90 kHz ticks: taken off at the anchor with the codec's
    /// own delay and its resampler's. See [`Self::set_upstream_delay`].
    upstream_delay_90k: u64,
}

/// A sample-rate converter in front of an in-process encoder, fed planar PCM
/// of any length.
///
/// rubato's fixed-input resampler takes exactly `chunk` frames per call, and
/// what arrives is whatever the decoder produced: 1024 for AAC-LC, 1536 for
/// AC-3, 1152 for MP2, 2048 for an HE-AAC element. Handing it those directly
/// errored on every frame whose size was not the chunk's — which the
/// libavcodec arm did, dropping the audio of any AC-3 source that needed a
/// rate change. Input is queued here and converted a chunk at a time.
struct PcmResampler {
    inner: rubato::Async<f32>,
    chunk: usize,
    pending: Vec<Vec<f32>>,
    out: Vec<Vec<f32>>,
    /// Output frames per input frame.
    ratio: f64,
    /// Input frames converted and output frames produced since the last
    /// [`Self::reset`]: where the content the filter still holds ends
    /// ([`Self::flush_into`]).
    consumed: u64,
    produced: u64,
}

impl PcmResampler {
    fn new(from_hz: u32, to_hz: u32, channels: usize) -> Result<Self, String> {
        use rubato::Resampler;
        let ratio = to_hz as f64 / from_hz as f64;
        let sinc_params = rubato::SincInterpolationParameters {
            sinc_len: 64,
            // Explicit cutoff — rubato 4's `None` would derive its own.
            f_cutoff: Some(0.92),
            interpolation: rubato::SincInterpolationType::Linear,
            oversampling_factor: 128,
            window: rubato::WindowFunction::Hann,
        };
        let chunk = 1024;
        let inner = rubato::Async::<f32>::new_sinc(
            ratio,
            2.0,
            &sinc_params,
            chunk,
            channels,
            rubato::FixedAsync::Input,
        )
        .map_err(|e| format!("rubato resampler init failed: {e}"))?;
        let max_out = inner.output_frames_max();
        Ok(Self {
            inner,
            chunk,
            pending: vec![Vec::with_capacity(chunk * 2); channels],
            out: (0..channels).map(|_| vec![0.0f32; max_out]).collect(),
            ratio,
            consumed: 0,
            produced: 0,
        })
    }

    /// The filter's delay in output frames: content at input frame `j`
    /// comes out at output frame `j * to / from + delay()`. rubato's figure
    /// for the filter it built (about `sinc_len / 2` scaled by the ratio —
    /// 32 frames at 44.1 → 48 kHz here, 0.7 ms), constant because the
    /// resampler is built once and fed fixed chunks.
    fn delay(&self) -> usize {
        use rubato::Resampler;
        self.inner.output_delay()
    }

    /// Forget queued input and the filter's history: a new anchor starts
    /// from nothing, exactly as the encoder's accumulator does, or up to a
    /// chunk of the old timeline would be converted first and come out
    /// under the new one.
    fn reset(&mut self) {
        use rubato::Resampler;
        for ch in self.pending.iter_mut() {
            ch.clear();
        }
        self.inner.reset();
        self.consumed = 0;
        self.produced = 0;
    }

    /// Convert what is still queued, and run out what the filter still
    /// holds of it, appending to `sink` exactly the output frames that
    /// carry that content — not the zeros fed to push it out — then start
    /// afresh ([`Self::reset`]). Returns how many frames were appended.
    ///
    /// What an encoder's re-anchor hands on under its old anchor
    /// ([`AudioEncoder::reanchor_pts`]); reset alone, it was dropped.
    fn flush_into(&mut self, sink: &mut [Vec<f32>]) -> Result<usize, String> {
        let queued = self.pending.first().map_or(0, Vec::len) as u64;
        let end = ((self.consumed + queued) as f64 * self.ratio).round() as u64 + self.delay() as u64;
        let want = end.saturating_sub(self.produced) as usize;
        let mut tail: Vec<Vec<f32>> = vec![Vec::new(); self.pending.len()];
        // Each round completes a chunk of zeros, which outruns the filter's
        // delay (about 32 frames) many times over: two rounds at most.
        for _ in 0..4 {
            if tail.first().map_or(0, Vec::len) >= want {
                break;
            }
            let fill = self.chunk - self.pending.first().map_or(0, Vec::len) % self.chunk;
            let zeros = vec![vec![0.0f32; fill]; self.pending.len()];
            self.push(&zeros, &mut tail)?;
        }
        let n = want.min(tail.first().map_or(0, Vec::len));
        for (dst, src) in sink.iter_mut().zip(tail.iter()) {
            dst.extend_from_slice(&src[..n]);
        }
        self.reset();
        Ok(n)
    }

    /// Queue `planar` and append whatever whole chunks it completes, converted,
    /// to `sink`. Returns how many output frames were appended.
    fn push(&mut self, planar: &[Vec<f32>], sink: &mut [Vec<f32>]) -> Result<usize, String> {
        use rubato::Resampler;
        use rubato::audioadapter_buffers::direct::SequentialSliceOfVecs;
        for (ch, samples) in planar.iter().enumerate() {
            self.pending[ch].extend_from_slice(samples);
        }
        let channels = self.pending.len();
        let mut appended = 0;
        while self.pending[0].len() >= self.chunk {
            let chunk: Vec<Vec<f32>> = self
                .pending
                .iter_mut()
                .map(|ch| ch.drain(..self.chunk).collect())
                .collect();
            let in_adapter = SequentialSliceOfVecs::new(&chunk, channels, self.chunk)
                .map_err(|e| format!("resampler input: {e}"))?;
            let out_max = self.out.first().map(|v| v.len()).unwrap_or(0);
            let mut out_adapter =
                SequentialSliceOfVecs::new_mut(self.out.as_mut_slice(), channels, out_max)
                    .map_err(|e| format!("resampler output: {e}"))?;
            let (_, produced) = self
                .inner
                .process_into_buffer(&in_adapter, &mut out_adapter, None)
                .map_err(|e| format!("resampler: {e}"))?;
            for (ch, buf) in self.out.iter().enumerate() {
                sink[ch].extend_from_slice(&buf[..produced]);
            }
            appended += produced;
            self.consumed += self.chunk as u64;
            self.produced += produced as u64;
        }
        Ok(appended)
    }
}

/// An in-process backend's accumulator and output timeline, borrowed from
/// its fields for one pass of encoding ([`encode_fdk_frames`],
/// [`encode_libav_frames`]): each frame is stamped from the anchor plus the
/// samples emitted since, as [`EncoderBackend::InProcess`] says.
#[cfg(any(feature = "fdk-aac", feature = "media-codecs"))]
struct FrameSink<'a> {
    accumulator: &'a mut [Vec<f32>],
    accumulated_samples: &'a mut usize,
    output_queue: &'a mut std::collections::VecDeque<EncodedFrame>,
    pts_90k: u64,
    samples_since_anchor: &'a mut u64,
    skip_frames: &'a mut usize,
    stats: &'a EncodeStats,
}

#[cfg(any(feature = "fdk-aac", feature = "media-codecs"))]
impl FrameSink<'_> {
    /// The next whole frame of `frame_size` samples off the accumulator.
    fn take_frame(&mut self, frame_size: usize) -> Option<Vec<Vec<f32>>> {
        if frame_size == 0 || *self.accumulated_samples < frame_size {
            return None;
        }
        *self.accumulated_samples -= frame_size;
        Some(self.accumulator.iter_mut().map(|ch| ch.drain(..frame_size).collect()).collect())
    }

    /// Queue an encoded frame of `samples` at `rate`, at its place on the
    /// timeline — unless it is one of the frames a re-anchor's flush left
    /// nothing but zeros in, which is counted and dropped.
    fn emit(&mut self, data: Bytes, samples: u64, rate: u32) {
        let pts = self
            .pts_90k
            .saturating_add(*self.samples_since_anchor * 90_000 / u64::from(rate.max(1)));
        *self.samples_since_anchor += samples;
        if *self.skip_frames > 0 {
            *self.skip_frames -= 1;
            return;
        }
        self.output_queue.push_back(EncodedFrame { data, pts });
        self.stats.inc_submitted();
    }

    /// Ready the old timeline's last content to be encoded under its own
    /// anchor ([`AudioEncoder::reanchor_pts`]): what `resampler` still holds
    /// of it, then zeros in whole frames of `frame_size` until all of it is
    /// through the codec's `delay`-sample delay line.
    fn run_out(&mut self, resampler: Option<&mut PcmResampler>, frame_size: usize, delay: usize) {
        if let Some(r) = resampler {
            match r.flush_into(self.accumulator) {
                Ok(n) => *self.accumulated_samples += n,
                Err(e) => tracing::debug!("audio encoder: resampler flush at a re-anchor failed: {e}"),
            }
        }
        let held = *self.accumulated_samples;
        let frame_size = frame_size.max(1);
        let zeros = (delay + held).div_ceil(frame_size) * frame_size - held;
        for ch in self.accumulator.iter_mut() {
            ch.resize(ch.len() + zeros, 0.0);
        }
        *self.accumulated_samples += zeros;
    }
}

/// Encode every whole frame `sink` holds through the fdk encoder. A 7.1
/// encoder's frames are rewritten to carry their layout
/// ([`with_7_1_layout`]).
#[cfg(feature = "fdk-aac")]
fn encode_fdk_frames(
    encoder: &mut aac_audio::AacEncoder,
    sink: &mut FrameSink<'_>,
    rate: u32,
    seven_one: bool,
) {
    let frame_size = encoder.frame_size() as usize;
    while let Some(frame) = sink.take_frame(frame_size) {
        match encoder.encode_frame(&frame) {
            Ok(encoded) => {
                let data = if seven_one { with_7_1_layout(encoded.bytes) } else { encoded.bytes };
                sink.emit(Bytes::from(data), u64::from(encoded.num_samples), rate)
            }
            Err(e) => {
                tracing::warn!("fdk-aac encode error: {e}");
                sink.stats.inc_dropped();
            }
        }
    }
}

/// Encode every whole frame `sink` holds through the libavcodec encoder.
#[cfg(feature = "media-codecs")]
fn encode_libav_frames(encoder: &mut video_engine::AudioEncoder, sink: &mut FrameSink<'_>) {
    let frame_size = encoder.frame_size();
    let rate = encoder.sample_rate();
    while let Some(frame) = sink.take_frame(frame_size) {
        match encoder.encode_frame(&frame) {
            Ok(encoded) => {
                for ef in encoded {
                    sink.emit(ef.data, ef.num_samples as u64, rate);
                }
            }
            Err(e) => {
                tracing::warn!("libavcodec audio encode error: {e}");
                sink.stats.inc_dropped();
            }
        }
    }
}

/// Internal backend variants. The public API is identical regardless.
enum EncoderBackend {
    /// ffmpeg subprocess with supervisor, channels, and process management.
    Ffmpeg {
        pcm_tx: mpsc::Sender<PcmChunk>,
        encoded_rx: mpsc::Receiver<EncodedFrame>,
        _supervisor: JoinHandle<()>,
        cancel: CancellationToken,
        bytes_per_frame: usize,
        pack_scratch: BytesMut,
    },
    /// In-process fdk-aac encoder. Synchronous — encode happens inline in
    /// `submit_planar`, no channels or background tasks.
    #[cfg(feature = "fdk-aac")]
    InProcess {
        encoder: aac_audio::AacEncoder,
        /// Accumulator for samples when the encoder's frame_size doesn't
        /// align with the decoder's output (e.g. HE-AAC needs 2048 samples
        /// but decoder outputs 1024 per frame).
        accumulator: Vec<Vec<f32>>,
        accumulated_samples: usize,
        /// Queue of encoded frames ready for drain/try_recv.
        output_queue: std::collections::VecDeque<EncodedFrame>,
        /// The output timeline's anchor in 90 kHz units — the delay-corrected
        /// PTS of the first submit — and how many output samples have been
        /// emitted since. Each frame is stamped `anchor + emitted * 90_000 /
        /// sr` from the running total, so the division's remainder is never
        /// dropped: advancing the stamp per frame instead truncated 0.8 tick
        /// on every 44.1 kHz frame, 1.37 s an hour.
        pts_90k: u64,
        samples_since_anchor: u64,
        pts_anchor_set: bool,
        /// Frames still to come out after a re-anchor that carry nothing
        /// but the zeros its flush left in the codec's delay line
        /// ([`AudioEncoder::reanchor_pts`]): counted on the new anchor's
        /// timeline and dropped.
        skip_frames: usize,
        cancel: CancellationToken,
        /// Rate conversion when the input PCM rate differs from the target's.
        /// The fdk encoder is opened at the target rate and consumed whatever
        /// it was given as if it were: a 44.1 kHz source through a 48 kHz
        /// encoder ran 8.8 % slow and a third of a semitone flat.
        resampler: Option<PcmResampler>,
    },
    /// In-process audio encoder via FFmpeg libavcodec (Opus, MP2, AC-3).
    /// Synchronous — encode happens inline in `submit_planar`.
    #[cfg(feature = "media-codecs")]
    InProcessLibav {
        encoder: video_engine::AudioEncoder,
        accumulator: Vec<Vec<f32>>,
        accumulated_samples: usize,
        output_queue: std::collections::VecDeque<EncodedFrame>,
        /// Anchor and running count, as on the fdk backend.
        pts_90k: u64,
        samples_since_anchor: u64,
        pts_anchor_set: bool,
        skip_frames: usize,
        cancel: CancellationToken,
        /// Optional sample rate converter when the input PCM rate differs
        /// from the encoder's target rate (e.g. 44.1 kHz AAC → 48 kHz Opus).
        /// `None` when rates match and no conversion is needed.
        resampler: Option<PcmResampler>,
    },
}

impl std::fmt::Debug for AudioEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let backend_name = match &self.backend {
            EncoderBackend::Ffmpeg { .. } => "ffmpeg",
            #[cfg(feature = "fdk-aac")]
            EncoderBackend::InProcess { .. } => "fdk-aac",
            #[cfg(feature = "media-codecs")]
            EncoderBackend::InProcessLibav { .. } => "libavcodec",
        };
        f.debug_struct("AudioEncoder")
            .field("params", &self.params)
            .field("backend", &backend_name)
            .finish_non_exhaustive()
    }
}

/// One fdk-aac 7.1 ADTS frame, its layout made explicit. fdk's 7.1 mode
/// (`MODE_7_1_BACK`) is channel configuration 12, which the 3-bit ADTS field
/// cannot hold: fdk writes it masked, as 4 (4.0), and no
/// program_config_element (it writes one only for channel configuration 0),
/// so every 7.1 AAC target — the TS replacer, HLS, CMAF, RTMP — told its
/// receivers 4.0 over five channel elements. Every fdk encode goes through
/// it: [`encode_fdk_frames`] here, and the TS audio replacer's own frame
/// loop, which owns its encoder. The frame is rewritten to
/// channel configuration 0 with the PCE fdk itself writes for that mode
/// where it writes one (`aac_config::pce_7_1_back`: centre, front pair,
/// surround pair, rear pair, LFE — the element tags its raw_data_block
/// carries), in every frame: ADTS has no other place for the layout, and a
/// decoder joining mid-stream needs it at once. Nine bytes a frame. A frame
/// of another shape (a CRC) is left as it was.
#[cfg(feature = "fdk-aac")]
pub(crate) fn with_7_1_layout(frame: Vec<u8>) -> Vec<u8> {
    if frame.len() < 7 {
        return frame;
    }
    let (profile, sr_idx) = (frame[2] >> 6, (frame[2] >> 2) & 0x0F);
    let pce = crate::engine::aac_config::pce_7_1_back(profile, sr_idx);
    crate::engine::aac_config::adts_with_pce(&frame, &pce).unwrap_or(frame)
}

impl AudioEncoder {
    /// Spawn the encoder. For AAC codecs with the `fdk-aac` feature enabled,
    /// uses an in-process fdk-aac encoder (no subprocess, no ffmpeg required).
    /// For all other codecs (Opus, MP2, AC-3), or when `fdk-aac` is disabled,
    /// spawns an ffmpeg subprocess with supervisor.
    ///
    /// `flow_id` and `output_id` are tracing labels only.
    pub fn spawn(
        params: EncoderParams,
        cancel: CancellationToken,
        flow_id: String,
        output_id: String,
        stats: Arc<OutputStatsAccumulator>,
        events: Option<EventSender>,
    ) -> Result<Self, AudioEncoderError> {
        // Reject obviously bad PCM formats early.
        if params.channels == 0 || params.channels > 8 {
            return Err(AudioEncoderError::InvalidPcmFormat {
                reason: format!("channels={} (must be 1..=8)", params.channels),
            });
        }
        if params.sample_rate == 0 || params.sample_rate > 192_000 {
            return Err(AudioEncoderError::InvalidPcmFormat {
                reason: format!("sample_rate={} (must be 1..=192000 Hz)", params.sample_rate),
            });
        }

        // The in-process backends convert rate but not layout: the
        // accumulator is sized by the target's channel count and indexed by
        // the input's, so a mismatch was an out-of-range drain on the first
        // frame — a panic on the output task — not a wrong mix. The caller
        // maps the layout (see `cmaf::encode::to_layout`); this refuses the
        // combination the backends cannot take.
        // Each guard mirrors the dispatch arm below it exactly: a codec that
        // falls through to the ffmpeg subprocess converts layout with `-ac`
        // and is not refused.
        #[cfg(feature = "fdk-aac")]
        if params.channels != params.target_channels
            && matches!(params.codec, AudioCodec::AacLc | AudioCodec::HeAacV1 | AudioCodec::HeAacV2)
        {
            return Err(AudioEncoderError::InvalidPcmFormat {
                reason: format!(
                    "the in-process encoder takes input at its output layout: channels={} \
                     but target_channels={}",
                    params.channels, params.target_channels
                ),
            });
        }
        #[cfg(feature = "media-codecs")]
        if params.channels != params.target_channels
            && matches!(params.codec, AudioCodec::Opus | AudioCodec::Mp2 | AudioCodec::Ac3)
        {
            return Err(AudioEncoderError::InvalidPcmFormat {
                reason: format!(
                    "the in-process encoder takes input at its output layout: channels={} \
                     but target_channels={}",
                    params.channels, params.target_channels
                ),
            });
        }

        // Try in-process fdk-aac for AAC codecs
        #[cfg(feature = "fdk-aac")]
        if matches!(params.codec, AudioCodec::AacLc | AudioCodec::HeAacV1 | AudioCodec::HeAacV2) {
            return Self::spawn_in_process(params, cancel, &flow_id, &output_id);
        }

        // Try in-process libavcodec for Opus/MP2/AC-3
        #[cfg(feature = "media-codecs")]
        if matches!(params.codec, AudioCodec::Opus | AudioCodec::Mp2 | AudioCodec::Ac3) {
            return Self::spawn_in_process_libav(params, cancel, &flow_id, &output_id);
        }

        // Fall through to ffmpeg subprocess for non-AAC codecs (or all codecs
        // when in-process features are disabled)
        Self::spawn_ffmpeg(params, cancel, flow_id, output_id, stats, events)
    }

    /// Spawn the ffmpeg subprocess backend. Used for Opus, MP2, AC-3, and
    /// as fallback for AAC when fdk-aac feature is disabled.
    fn spawn_ffmpeg(
        params: EncoderParams,
        cancel: CancellationToken,
        flow_id: String,
        output_id: String,
        stats: Arc<OutputStatsAccumulator>,
        events: Option<EventSender>,
    ) -> Result<Self, AudioEncoderError> {
        if !check_ffmpeg_available() {
            return Err(AudioEncoderError::FfmpegNotFound);
        }

        // HE-AAC needs libfdk_aac in ffmpeg — fail loudly if missing
        if matches!(params.codec, AudioCodec::HeAacV1 | AudioCodec::HeAacV2)
            && !check_libfdk_aac_available()
        {
            return Err(AudioEncoderError::HeAacRequiresLibfdk);
        }

        let (pcm_tx, pcm_rx) = mpsc::channel::<PcmChunk>(PCM_CHANNEL_DEPTH);
        let (encoded_tx, encoded_rx) = mpsc::channel::<EncodedFrame>(ENCODED_CHANNEL_DEPTH);

        let bytes_per_frame = (params.channels as usize) * 4;
        let encode_stats = Arc::new(EncodeStats::new());

        let supervisor = tokio::spawn(supervisor_loop(
            params.clone(),
            pcm_rx,
            encoded_tx,
            cancel.clone(),
            flow_id,
            output_id,
            stats,
            events,
            encode_stats.clone(),
        ));

        Ok(Self {
            params,
            backend: EncoderBackend::Ffmpeg {
                pcm_tx,
                encoded_rx,
                _supervisor: supervisor,
                cancel,
                bytes_per_frame,
                pack_scratch: BytesMut::new(),
            },
            encode_stats,
            upstream_delay_90k: 0,
        })
    }

    /// Spawn the in-process fdk-aac encoder backend. No subprocess, no
    /// pipes — encode happens synchronously in `submit_planar`.
    #[cfg(feature = "fdk-aac")]
    fn spawn_in_process(
        params: EncoderParams,
        cancel: CancellationToken,
        flow_id: &str,
        output_id: &str,
    ) -> Result<Self, AudioEncoderError> {
        let profile = match params.codec {
            AudioCodec::AacLc => aac_codec::AacProfile::AacLc,
            AudioCodec::HeAacV1 => aac_codec::AacProfile::HeAacV1,
            AudioCodec::HeAacV2 => aac_codec::AacProfile::HeAacV2,
            _ => unreachable!("spawn_in_process only called for AAC codecs"),
        };

        let config = aac_codec::EncoderConfig {
            profile,
            sample_rate: params.target_sample_rate,
            channels: params.target_channels,
            bitrate: params.target_bitrate_kbps * 1000, // kbps → bps
            afterburner: true,
            sbr_signaling: aac_codec::SbrSignaling::default(),
            transport: aac_codec::TransportType::Adts,
        };

        let encoder = aac_audio::AacEncoder::open(&config).map_err(|e| {
            AudioEncoderError::InvalidPcmFormat {
                reason: format!("fdk-aac encoder init failed: {e}"),
            }
        })?;

        let frame_size = encoder.frame_size() as usize;
        let channels = params.target_channels as usize;
        let resampler = Self::resampler_for(&params, channels, flow_id, output_id)?;

        tracing::info!(
            flow_id,
            output_id,
            codec = params.codec.as_str(),
            frame_size,
            "audio encoder: using in-process fdk-aac (no ffmpeg subprocess)"
        );

        let encode_stats = Arc::new(EncodeStats::new());

        Ok(Self {
            params,
            backend: EncoderBackend::InProcess {
                encoder,
                accumulator: vec![Vec::with_capacity(frame_size); channels],
                accumulated_samples: 0,
                output_queue: std::collections::VecDeque::new(),
                pts_90k: 0,
                samples_since_anchor: 0,
                pts_anchor_set: false,
                skip_frames: 0,
                cancel,
                resampler,
            },
            encode_stats,
            upstream_delay_90k: 0,
        })
    }

    /// A rate converter when the input and target rates differ, for either
    /// in-process backend.
    #[cfg(any(feature = "fdk-aac", feature = "media-codecs"))]
    fn resampler_for(
        params: &EncoderParams,
        channels: usize,
        flow_id: &str,
        output_id: &str,
    ) -> Result<Option<PcmResampler>, AudioEncoderError> {
        let needs_resample = params.sample_rate != params.target_sample_rate
            && params.sample_rate > 0
            && params.target_sample_rate > 0;
        if !needs_resample {
            return Ok(None);
        }
        let r = PcmResampler::new(params.sample_rate, params.target_sample_rate, channels)
            .map_err(|reason| AudioEncoderError::InvalidPcmFormat { reason })?;
        tracing::info!(
            flow_id,
            output_id,
            input_sr = params.sample_rate,
            target_sr = params.target_sample_rate,
            "audio encoder: resampling {} Hz → {} Hz",
            params.sample_rate,
            params.target_sample_rate
        );
        Ok(Some(r))
    }

    /// Spawn the in-process libavcodec encoder backend for Opus, MP2, AC-3.
    /// No subprocess, no pipes — encode happens synchronously in `submit_planar`.
    ///
    /// When the input sample rate differs from the target (e.g. 44.1 kHz AAC
    /// source → 48 kHz Opus), a `rubato` async resampler is created to convert
    /// the PCM before encoding. This mirrors the `-ar` flag in the ffmpeg
    /// subprocess path.
    #[cfg(feature = "media-codecs")]
    fn spawn_in_process_libav(
        params: EncoderParams,
        cancel: CancellationToken,
        flow_id: &str,
        output_id: &str,
    ) -> Result<Self, AudioEncoderError> {
        let codec_type = match params.codec {
            AudioCodec::Opus => video_codec::AudioCodecType::Opus,
            AudioCodec::Mp2 => video_codec::AudioCodecType::Mp2,
            AudioCodec::Ac3 => video_codec::AudioCodecType::Ac3,
            _ => unreachable!("spawn_in_process_libav only called for Opus/MP2/AC-3"),
        };

        let config = video_codec::AudioEncoderConfig {
            codec: codec_type,
            sample_rate: params.target_sample_rate,
            channels: params.target_channels,
            bitrate_kbps: params.target_bitrate_kbps,
        };

        let encoder = video_engine::AudioEncoder::open(&config).map_err(|e| {
            AudioEncoderError::InvalidPcmFormat {
                reason: format!("libavcodec audio encoder init failed: {e}"),
            }
        })?;

        let frame_size = encoder.frame_size();
        let channels = params.target_channels as usize;

        let resampler = Self::resampler_for(&params, channels, flow_id, output_id)?;

        tracing::info!(
            flow_id,
            output_id,
            codec = params.codec.as_str(),
            frame_size,
            "audio encoder: using in-process libavcodec (no ffmpeg subprocess)"
        );

        let encode_stats = Arc::new(EncodeStats::new());

        Ok(Self {
            params,
            backend: EncoderBackend::InProcessLibav {
                encoder,
                accumulator: vec![Vec::with_capacity(frame_size); channels],
                accumulated_samples: 0,
                output_queue: std::collections::VecDeque::new(),
                pts_90k: 0,
                samples_since_anchor: 0,
                pts_anchor_set: false,
                skip_frames: 0,
                cancel,
                resampler,
            },
            encode_stats,
            upstream_delay_90k: 0,
        })
    }

    /// Shared handle to the lock-free encode-stage counters.
    pub fn stats_handle(&self) -> Arc<EncodeStats> {
        self.encode_stats.clone()
    }

    /// Encoder parameters (mirrors what was passed to [`Self::spawn`]).
    pub fn params(&self) -> &EncoderParams {
        &self.params
    }

    /// Submit a planar f32 PCM frame from the upstream decoder.
    ///
    /// **Non-blocking.** Returns `true` if the chunk was accepted, `false` on drop.
    pub fn submit_planar(&mut self, planar: &[Vec<f32>], pts: u64) -> bool {
        if planar.is_empty() {
            return false;
        }
        if planar.len() != self.params.channels as usize {
            tracing::debug!(
                "audio_encode: planar channel count {} != configured {}, dropping",
                planar.len(),
                self.params.channels
            );
            return false;
        }
        let frames = planar[0].len();
        for ch in planar.iter().skip(1) {
            if ch.len() != frames {
                tracing::debug!(
                    "audio_encode: planar channel length mismatch ({} vs {}), dropping",
                    ch.len(),
                    frames
                );
                return false;
            }
        }

        match &mut self.backend {
            EncoderBackend::Ffmpeg {
                pcm_tx,
                bytes_per_frame,
                pack_scratch,
                ..
            } => {
                let total_bytes = frames * *bytes_per_frame;
                pack_scratch.clear();
                pack_scratch.reserve(total_bytes);
                pack_planar_to_s32le_interleaved(planar, frames, pack_scratch);

                let chunk = PcmChunk {
                    data: pack_scratch.clone().freeze(),
                    pts,
                };

                match pcm_tx.try_send(chunk) {
                    Ok(()) => {
                        self.encode_stats.inc_submitted();
                        true
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        self.encode_stats.inc_dropped();
                        false
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        self.encode_stats.inc_dropped();
                        false
                    }
                }
            }
            #[cfg(feature = "fdk-aac")]
            EncoderBackend::InProcess {
                encoder,
                accumulator,
                accumulated_samples,
                output_queue,
                pts_90k,
                samples_since_anchor,
                pts_anchor_set,
                skip_frames,
                resampler,
                ..
            } => {
                if !*pts_anchor_set {
                    // Content-true anchoring: the decoded content of
                    // each output frame starts `codec_delay` samples
                    // earlier than the input submitted for it (fdk
                    // AAC-LC 2048 samples = 1600 + the 448-sample metadata
                    // round-up, 42.7 ms at 48 kHz — the library's own
                    // figure, read at runtime).
                    // Anchoring at the raw input PTS labels every frame
                    // late by exactly that, which a lip-sync measure
                    // sees as a constant audio-late offset per encode
                    // hop (the 2026-06-12 2110 chain carried two hops
                    // ≈ +108 ms of its +160 ms).
                    // Its resampler, when the input is at another rate,
                    // delays the content by its filter's length too.
                    let sr = self.params.target_sample_rate.max(1) as u64;
                    let delay = encoder.codec_delay_samples() as u64
                        + resampler.as_ref().map_or(0, |r| r.delay() as u64);
                    let delay_ticks = delay * 90_000 / sr + self.upstream_delay_90k;
                    *pts_90k = pts.saturating_sub(delay_ticks);
                    *samples_since_anchor = 0;
                    *pts_anchor_set = true;
                }

                // Append incoming samples to the accumulator, converted to
                // the target rate first if the input is not at it.
                if let Some(r) = resampler {
                    match r.push(planar, accumulator) {
                        Ok(produced) => *accumulated_samples += produced,
                        Err(e) => {
                            tracing::debug!("fdk-aac resampler error: {e}");
                            self.encode_stats.inc_dropped();
                            return true;
                        }
                    }
                } else {
                    for (ch, samples) in planar.iter().enumerate() {
                        accumulator[ch].extend_from_slice(samples);
                    }
                    *accumulated_samples += frames;
                }

                // Encode complete frames
                let mut sink = FrameSink {
                    accumulator,
                    accumulated_samples,
                    output_queue,
                    pts_90k: *pts_90k,
                    samples_since_anchor,
                    skip_frames,
                    stats: &self.encode_stats,
                };
                encode_fdk_frames(encoder, &mut sink, self.params.target_sample_rate, self.params.target_channels == 8);

                true
            }
            #[cfg(feature = "media-codecs")]
            EncoderBackend::InProcessLibav {
                encoder,
                accumulator,
                accumulated_samples,
                output_queue,
                pts_90k,
                samples_since_anchor,
                pts_anchor_set,
                skip_frames,
                resampler,
                ..
            } => {
                if !*pts_anchor_set {
                    // Content-true anchoring, exactly as the fdk branch:
                    // libavcodec primes `initial_padding` samples (MP2 481,
                    // AC-3 256, libopus 312 at 48 kHz) — it stamps its own
                    // packets `pts - initial_padding` for that reason — so
                    // an anchor at the raw input PTS would present every
                    // frame that much late.
                    let sr = (encoder.sample_rate() as u64).max(1);
                    let delay = encoder.initial_padding() as u64
                        + resampler.as_ref().map_or(0, |r| r.delay() as u64);
                    let delay_ticks = delay * 90_000 / sr + self.upstream_delay_90k;
                    *pts_90k = pts.saturating_sub(delay_ticks);
                    *samples_since_anchor = 0;
                    *pts_anchor_set = true;
                }

                // If a resampler is active, convert the input PCM to the
                // target sample rate before accumulation. Otherwise pass
                // through directly.
                if let Some(r) = resampler {
                    match r.push(planar, accumulator) {
                        Ok(produced) => *accumulated_samples += produced,
                        Err(e) => {
                            tracing::debug!("libavcodec resampler error: {e}");
                            self.encode_stats.inc_dropped();
                            return true;
                        }
                    }
                } else {
                    for (ch, samples) in planar.iter().enumerate() {
                        accumulator[ch].extend_from_slice(samples);
                    }
                    *accumulated_samples += frames;
                }

                let mut sink = FrameSink {
                    accumulator,
                    accumulated_samples,
                    output_queue,
                    pts_90k: *pts_90k,
                    samples_since_anchor,
                    skip_frames,
                    stats: &self.encode_stats,
                };
                encode_libav_frames(encoder, &mut sink);

                true
            }
        }
    }

    /// Set a libavcodec private option on the encoder (an AC-3 re-encode's
    /// `dialnorm`, carried from its source). Only the in-process libavcodec
    /// backend (MP2 / AC-3 / Opus) has options to set.
    #[cfg_attr(not(feature = "media-codecs"), allow(unused_variables))]
    pub fn set_codec_option(&mut self, name: &str, value: &str) -> Result<(), String> {
        match &mut self.backend {
            #[cfg(feature = "media-codecs")]
            EncoderBackend::InProcessLibav { encoder, .. } => {
                encoder.set_option(name, value).map_err(|e| e.to_string())
            }
            _ => Err(format!("the {} backend takes no codec options", self.params.codec.as_str())),
        }
    }

    /// Declare the delay of what feeds this encoder — a channel / rate
    /// stage (`audio_transcode::EncoderStage`) whose resampler places input
    /// frame `j` at output frame `j * ratio + frames` — so the stamps take
    /// it off with the codec's own delay: `frames` at `rate`, the rate the
    /// stage emits (this encoder's input rate). Applied at the next anchor
    /// (the first submit, or the first after [`Self::reanchor_pts`]).
    pub fn set_upstream_delay(&mut self, frames: usize, rate: u32) {
        self.upstream_delay_90k = frames as u64 * 90_000 / rate.max(1) as u64;
    }

    /// Convert decoded PCM (`planar` at `rate`) through `stage` to this
    /// encoder's format and submit it at `pts` — declaring the stage's delay
    /// as it stands first ([`Self::set_upstream_delay`]). A stage built
    /// lazily (a silent fallback's, on the first real frame) or rebuilt for
    /// another source format gains or loses a resampler after the encoder
    /// was built; declared once at build time, its delay stayed on every
    /// stamp. It takes effect at the encoder's next anchor.
    pub fn submit_through(
        &mut self,
        stage: &mut crate::engine::audio_transcode::EncoderStage,
        planar: &[Vec<f32>],
        rate: u32,
        pts: u64,
    ) -> Result<bool, String> {
        let pcm = stage.process(planar, rate)?;
        if let Some((out_rate, _)) = stage.output() {
            self.set_upstream_delay(stage.delay(), out_rate);
        }
        Ok(self.submit_planar(&pcm, pts))
    }

    /// Re-anchor the output timeline at the next submitted PTS.
    ///
    /// The in-process backends anchor once, at the first submit, and then
    /// free-run: every output frame is stamped `frame_size` samples after the
    /// last, whatever PTS the input carried. That is what makes their output
    /// contiguous — a caller stamping frames from the input PTS instead gets
    /// zero-duration samples whenever the input frame is not the codec's
    /// (AC-3 is 1536 samples, MP2 1152, an HE-AAC LATM element 2048) — but it
    /// also means a source whose PTS jumps, a splice or a silence gap, is
    /// followed by nothing: the audio runs on the old timeline while the
    /// video moves, for the life of the flow. A caller that has seen the
    /// jump calls this.
    ///
    /// What the encoder still holds of the old timeline goes out under the
    /// old anchor first: the partial frame in the accumulator, what its own
    /// resampler has queued, and the codec's delay line — fdk AAC-LC 2048
    /// samples (42.7 ms at 48 kHz), libavcodec its `initial_padding` — run
    /// out with zeros, in whole frames, each frame stamped by the content
    /// it carries. Those frames used to come out first under the new anchor:
    /// the old programme's last 42.7 ms presented late by the whole jump
    /// (+320 ms at each loop of a file whose audio ends 320 ms before its
    /// picture), and the accumulator's partial frame was lost. The zeros
    /// then fill the delay line instead; the frames after the new anchor
    /// that carry nothing else are dropped, all but the last, whose window
    /// overlaps the new content's first frame — so an AAC-LC re-anchor's
    /// first frame is stamped one frame before the new PTS, and a
    /// libavcodec one (whose delay is under a frame) its delay before it.
    /// A caller feeding the encoder through a rate stage re-anchors with
    /// [`Self::reanchor_through`], which runs the stage out first.
    ///
    /// The ffmpeg subprocess backend cannot be re-anchored: it discards the
    /// PTS on every chunk and stamps from a framer anchored at zero, so its
    /// output is not on the media timeline in the first place. It is not the
    /// backend a CMAF output gets for AAC while `fdk-aac` is built in.
    pub fn reanchor_pts(&mut self) {
        match &mut self.backend {
            EncoderBackend::Ffmpeg { .. } => {}
            #[cfg(feature = "fdk-aac")]
            EncoderBackend::InProcess {
                encoder,
                accumulator,
                accumulated_samples,
                output_queue,
                pts_90k,
                samples_since_anchor,
                pts_anchor_set,
                skip_frames,
                resampler,
                ..
            } => {
                if *pts_anchor_set {
                    let frame = encoder.frame_size() as usize;
                    let delay = encoder.codec_delay_samples() as usize;
                    let mut sink = FrameSink {
                        accumulator,
                        accumulated_samples,
                        output_queue,
                        pts_90k: *pts_90k,
                        samples_since_anchor,
                        skip_frames,
                        stats: &self.encode_stats,
                    };
                    sink.run_out(resampler.as_mut(), frame, delay);
                    encode_fdk_frames(encoder, &mut sink, self.params.target_sample_rate, self.params.target_channels == 8);
                    *skip_frames = (delay / frame.max(1)).saturating_sub(1);
                }
                for ch in accumulator.iter_mut() {
                    ch.clear();
                }
                if let Some(r) = resampler {
                    r.reset();
                }
                *accumulated_samples = 0;
                *samples_since_anchor = 0;
                *pts_anchor_set = false;
            }
            #[cfg(feature = "media-codecs")]
            EncoderBackend::InProcessLibav {
                encoder,
                accumulator,
                accumulated_samples,
                output_queue,
                pts_90k,
                samples_since_anchor,
                pts_anchor_set,
                skip_frames,
                resampler,
                ..
            } => {
                if *pts_anchor_set {
                    let frame = encoder.frame_size();
                    let delay = encoder.initial_padding();
                    let mut sink = FrameSink {
                        accumulator,
                        accumulated_samples,
                        output_queue,
                        pts_90k: *pts_90k,
                        samples_since_anchor,
                        skip_frames,
                        stats: &self.encode_stats,
                    };
                    sink.run_out(resampler.as_mut(), frame, delay);
                    encode_libav_frames(encoder, &mut sink);
                    *skip_frames = (delay / frame.max(1)).saturating_sub(1);
                }
                for ch in accumulator.iter_mut() {
                    ch.clear();
                }
                if let Some(r) = resampler {
                    r.reset();
                }
                *accumulated_samples = 0;
                *samples_since_anchor = 0;
                *pts_anchor_set = false;
            }
        }
    }

    /// How far before the PTS it re-anchors on ([`Self::reanchor_pts`]) the
    /// first frame the encoder then hands out is stamped (90 kHz): the frame
    /// whose window overlaps the first one carrying the new content, its
    /// overlap partner. The anchor takes the codec's delay and its
    /// resampler's off the stamps, and the re-anchor drops the frames of
    /// zeros but the last: so one frame, the codec delay's remainder past
    /// whole frames and the resampler's delay — for fdk AAC-LC (a 2048-sample
    /// delay) one frame, for HE-AAC (5058, v2 7106) 2048 + 962 samples. An
    /// encoder rebuilt behind another's run-out puts the same frame no
    /// further back (`encode::Splice`). Worked out as the stamps are. `None`
    /// for the ffmpeg subprocess backend, whose stamps are not on the media
    /// timeline.
    pub fn anchor_lead_90k(&self) -> Option<u64> {
        let (frame, delay, resampled, rate): (u64, u64, u64, u64) = match &self.backend {
            EncoderBackend::Ffmpeg { .. } => return None,
            #[cfg(feature = "fdk-aac")]
            EncoderBackend::InProcess { encoder, resampler, .. } => (
                u64::from(encoder.frame_size()),
                u64::from(encoder.codec_delay_samples()),
                resampler.as_ref().map_or(0, |r| r.delay() as u64),
                u64::from(self.params.target_sample_rate.max(1)),
            ),
            #[cfg(feature = "media-codecs")]
            EncoderBackend::InProcessLibav { encoder, resampler, .. } => (
                encoder.frame_size() as u64,
                encoder.initial_padding() as u64,
                resampler.as_ref().map_or(0, |r| r.delay() as u64),
                u64::from(encoder.sample_rate().max(1)),
            ),
        };
        // `submit_planar`'s anchor, less the frames `reanchor_pts` skips.
        let skipped = (delay / frame.max(1)).saturating_sub(1) * frame;
        Some((delay + resampled) * 90_000 / rate + self.upstream_delay_90k - skipped * 90_000 / rate)
    }

    /// [`Self::reanchor_pts`] for an encoder fed through `stage`
    /// ([`Self::submit_through`]): what the stage's resampler still holds of
    /// the old timeline — its queue and its delay line, up to ~8 ms — goes
    /// into the encoder first, under the old anchor, and the stage starts
    /// afresh, so the delay the new anchor takes off its stamps is exactly
    /// what the stage now holds. Without it that tail came out after the new
    /// anchor, presented late by the jump, and the queue it held — up to a
    /// chunk — put every stamp after it that much late.
    pub fn reanchor_through(&mut self, stage: &mut crate::engine::audio_transcode::EncoderStage) {
        match stage.flush() {
            Ok(tail) if self.anchored() && tail.first().is_some_and(|c| !c.is_empty()) => {
                // Anchored, so the PTS is not read.
                self.submit_planar(&tail, 0);
            }
            Ok(_) => {}
            Err(e) => tracing::debug!("audio encoder: stage flush at a re-anchor failed: {e}"),
        }
        self.reanchor_pts();
    }

    /// Whether the output timeline is anchored: a submit has been taken
    /// since the encoder was built or last re-anchored. The ffmpeg backend
    /// never is.
    fn anchored(&self) -> bool {
        match &self.backend {
            EncoderBackend::Ffmpeg { .. } => false,
            #[cfg(feature = "fdk-aac")]
            EncoderBackend::InProcess { pts_anchor_set, .. } => *pts_anchor_set,
            #[cfg(feature = "media-codecs")]
            EncoderBackend::InProcessLibav { pts_anchor_set, .. } => *pts_anchor_set,
        }
    }

    /// Pull the next encoded frame, if any. Non-blocking.
    pub fn try_recv(&mut self) -> Option<EncodedFrame> {
        let frame = match &mut self.backend {
            EncoderBackend::Ffmpeg { encoded_rx, .. } => encoded_rx.try_recv().ok(),
            #[cfg(feature = "fdk-aac")]
            EncoderBackend::InProcess { output_queue, .. } => output_queue.pop_front(),
            #[cfg(feature = "media-codecs")]
            EncoderBackend::InProcessLibav { output_queue, .. } => output_queue.pop_front(),
        };
        if frame.is_some() {
            self.encode_stats.inc_out(1);
        }
        frame
    }

    /// Drain all currently-available encoded frames. Non-blocking.
    pub fn drain(&mut self) -> Vec<EncodedFrame> {
        let out: Vec<EncodedFrame> = match &mut self.backend {
            EncoderBackend::Ffmpeg { encoded_rx, .. } => {
                let mut frames = Vec::new();
                while let Ok(frame) = encoded_rx.try_recv() {
                    frames.push(frame);
                }
                frames
            }
            #[cfg(feature = "fdk-aac")]
            EncoderBackend::InProcess { output_queue, .. } => {
                output_queue.drain(..).collect()
            }
            #[cfg(feature = "media-codecs")]
            EncoderBackend::InProcessLibav { output_queue, .. } => {
                output_queue.drain(..).collect()
            }
        };
        if !out.is_empty() {
            self.encode_stats.inc_out(out.len() as u64);
        }
        out
    }

    /// Cancel the encoder. For ffmpeg backend, cancels the supervisor. For
    /// in-process, cancels the token (no cleanup needed).
    pub fn cancel(&self) {
        match &self.backend {
            EncoderBackend::Ffmpeg { cancel, .. } => cancel.cancel(),
            #[cfg(feature = "fdk-aac")]
            EncoderBackend::InProcess { cancel, .. } => cancel.cancel(),
            #[cfg(feature = "media-codecs")]
            EncoderBackend::InProcessLibav { cancel, .. } => cancel.cancel(),
        }
    }
}

// ── The encoder's input on the media timeline ───────────────────────────────

/// How far a submit's PTS may sit from where the encoder's input is before
/// the encoder's output timeline is re-anchored on it, or the submit held
/// back ([`EncoderInputClock::place`]).
///
/// The in-process encoder free-runs from one anchor (see
/// [`AudioEncoder::reanchor_pts`]), so a splice, a lost PES, a wrap the
/// timeline did not absorb, or silence inserted between two contiguous real
/// frames would otherwise leave the audio on a timeline the picture is no
/// longer on — for good. Compared against where the input *is* rather than
/// against the previous submit, so a source that packs half a second of
/// audio into one PES is not a jump, and a 200 ms silence burst between two
/// contiguous frames is. One 48 kHz frame plus the rounding a PES-to-frame
/// PTS carries; anything a seam lets through here is an offset the picture
/// never shares, so it has to sit inside the ±40 ms the A/V gate allows.
pub(crate) const SOURCE_PTS_SLACK_TICKS: u64 = 2_000;

/// How much silence one fill may emit before it is treated as a jump in the
/// picture rather than a gap to cover: a splice or a wrap on the video moves
/// the target by hours, and nobody wants hours of silence encoded to reach it.
pub(crate) const SILENCE_FILL_CAP_TICKS: u64 = 4 * 90_000;

/// Where an [`AudioEncoder`]'s input is on the media timeline: the time it
/// was (re-)anchored at and how many input samples, real and silent, it has
/// taken since at `rate` — a running count divided once, so a 44.1 kHz
/// rounding does not drift it. The encoder free-runs from one anchor
/// ([`AudioEncoder::reanchor_pts`]) and ignores every later PTS, so this is
/// the only way to know when the source and the encoder have parted company.
///
/// One rule for every output that re-encodes audio beside a picture — CMAF's
/// `AudioReencoder` and the RTMP output — so the two cannot drift apart: the
/// caller keeps the encoder and applies what this says (re-anchoring it,
/// filling a gap, holding a frame back), and tells it what the encoder took.
#[derive(Debug, Default)]
pub(crate) struct EncoderInputClock {
    anchor: Option<u64>,
    since: u64,
    rate: u32,
    /// A submit the clock was told of was refused: the position no longer
    /// says where the encoder's input is, so the next placement re-anchors.
    stale: bool,
    /// How far the newest video PTS runs ahead of the newest audio PTS, the
    /// largest seen over the current run of real audio. A hardware encoder
    /// sends video ahead of its DTS by its VBV delay and audio close to its
    /// PTS, so filling silence to the picture's position would run it past
    /// where the audio is, and every return of real audio would then step
    /// backwards. Silence is filled to the picture less this.
    video_lead_90k: u64,
    /// True while silence is being laid down, so the first real frame after
    /// it resets the lead measurement.
    in_silence: bool,
}

/// Where a real submit lands relative to the encoder's input
/// ([`EncoderInputClock::place`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Placement {
    /// Submit at [`EncoderInputClock::position`]; with `reanchor`, call
    /// [`AudioEncoder::reanchor_pts`] and [`EncoderInputClock::anchor`]
    /// (`pts`, rate) first.
    Submit { reanchor: bool },
    /// A forward gap the silent fallback covers: submit `samples` zeros at
    /// the position, then the frame at the position after them.
    FillThenSubmit { samples: u64 },
    /// Behind the input by no more than the fill cap: drop it.
    Skip,
}

impl EncoderInputClock {
    /// Where on the media timeline the encoder's next input sample belongs,
    /// once it has been anchored.
    pub(crate) fn position(&self) -> Option<u64> {
        let anchor = self.anchor?;
        Some(anchor.saturating_add(self.since.saturating_mul(90_000) / u64::from(self.rate.max(1))))
    }

    /// The input rate the position counts at.
    pub(crate) fn rate(&self) -> u32 {
        self.rate
    }

    /// Start the input timeline afresh at `pts`, at `rate` — with the
    /// encoder re-anchored beside it.
    pub(crate) fn anchor(&mut self, pts: u64, rate: u32) {
        self.anchor = Some(pts);
        self.since = 0;
        self.rate = rate;
        self.stale = false;
    }

    /// Count on at `rate` from where the input is: an encoder rebuilt for
    /// another input rate. The position is a property of what has been
    /// handed on, not of the encoder, so it carries over, and the new
    /// encoder is anchored there by the next submit.
    pub(crate) fn rebase(&mut self, rate: u32) {
        self.anchor = self.position();
        self.since = 0;
        self.rate = rate;
    }

    /// [`Self::rebase`] onto `rate` when it is not the rate counted at.
    pub(crate) fn set_rate(&mut self, rate: u32) {
        if rate != self.rate {
            self.rebase(rate);
        }
    }

    /// The encoder accepted `samples` more input samples.
    pub(crate) fn took(&mut self, samples: u64) {
        self.since = self.since.saturating_add(samples);
    }

    /// The encoder refused a submit: counted, the position would run ahead
    /// of what the encoder holds and every later frame be skipped as
    /// behind it, so the next placement re-anchors instead.
    pub(crate) fn refused(&mut self) {
        self.stale = true;
    }

    /// What to do with a real submit at `pts`, given where the input is (see
    /// [`SOURCE_PTS_SLACK_TICKS`]). `fill_gaps` (a silent fallback is
    /// running) covers a forward gap up to [`SILENCE_FILL_CAP_TICKS`] with
    /// zeros rather than re-anchoring and stretching the last sample over it.
    pub(crate) fn place(&self, pts: u64, fill_gaps: bool) -> Placement {
        let Some(at) = self.position().filter(|_| !self.stale) else {
            return Placement::Submit { reanchor: true };
        };
        if pts > at.saturating_add(SOURCE_PTS_SLACK_TICKS) {
            // A gap: the source moved on without the encoder. The silent
            // fallback covers one the fill stops a chunk short of —
            // continued with zeros; anything else re-anchors.
            let gap = pts - at;
            if fill_gaps && gap <= SILENCE_FILL_CAP_TICKS {
                Placement::FillThenSubmit { samples: gap * u64::from(self.rate.max(1)) / 90_000 }
            } else {
                Placement::Submit { reanchor: true }
            }
        } else if pts.saturating_add(SOURCE_PTS_SLACK_TICKS) < at {
            // The source is behind the encoder's input: silence overshot the
            // audio's return, or a seam repeated audio already encoded.
            // Going backwards would stamp this frame before what was already
            // handed on — a zero-duration sample, a tag stepping back. Hold
            // the source back until it catches up; what is lost is the
            // overlap, once. Behind by more than any fill, it is a jump.
            if at - pts > SILENCE_FILL_CAP_TICKS {
                Placement::Submit { reanchor: true }
            } else {
                Placement::Skip
            }
        } else {
            Placement::Submit { reanchor: false }
        }
    }

    /// [`Self::place`] just after an input switch, where the new source's
    /// audio replaces what the encoder has taken past it (CMAF's
    /// `AudioReencoder::note_switch`): a source behind the input by more than
    /// the slack, but no more than `reach` (90 kHz), is re-anchored on
    /// instead of held back — the caller's track takes the step back by
    /// trimming what it had not yet sent, which reaches only so far. Within
    /// the slack it is still placed at the input, past `reach` it is held
    /// back, and everything else is as [`Self::place`].
    pub(crate) fn place_after_switch(&self, pts: u64, fill_gaps: bool, reach: u64) -> Placement {
        match self.place(pts, fill_gaps) {
            // `Skip` only with a position more than the slack past `pts`.
            Placement::Skip if self.position().is_some_and(|at| at - pts <= reach) => {
                Placement::Submit { reanchor: true }
            }
            placement => placement,
        }
    }

    /// [`Self::place`] for an output whose audio track can never step back
    /// (an RTMP connection's FLV timeline): a frame behind the input is held
    /// back however far behind it is, where [`Self::place`] re-anchors on
    /// one more than the fill cap behind. Re-anchored there, the encoder
    /// stamped every frame behind what had been sent — all of it dropped —
    /// and left the input behind the silence already laid, so the audio's
    /// return was a step past the fill cap, re-anchored on with nothing
    /// filled: a hole. Held back, the frames cost the same and the input
    /// stays where the silence ends. A stale input re-anchors as before.
    pub(crate) fn place_forward_only(&self, pts: u64, fill_gaps: bool) -> Placement {
        if self.passed(pts) { Placement::Skip } else { self.place(pts, fill_gaps) }
    }

    /// Whether the input is already past a real frame at `pts` (by more than
    /// the slack), which [`Self::place_forward_only`] holds back.
    pub(crate) fn passed(&self, pts: u64) -> bool {
        !self.stale && self.position().is_some_and(|at| pts.saturating_add(SOURCE_PTS_SLACK_TICKS) < at)
    }

    /// Where silence laid beside the picture at `video` should stop: where
    /// the audio would be, the picture less its measured lead.
    pub(crate) fn silence_target(&self, video: u64) -> u64 {
        video.saturating_sub(self.video_lead_90k)
    }

    /// Ready the input to lay silence up to `target` at the encoder's
    /// `rate`: anchored at `target` when it has no position, a refused
    /// submit left it stale, or the target moved further than any gap a
    /// fill covers (a splice or a wrap on the picture, which the silence
    /// follows rather than chases). Returns whether it anchored, so the
    /// caller re-anchors the encoder too.
    pub(crate) fn silence_start(&mut self, target: u64, rate: u32) -> bool {
        self.silence_start_within(target, rate, SILENCE_FILL_CAP_TICKS)
    }

    /// [`Self::silence_start`] with the fill's reach `cap` the caller's: the
    /// furthest the target may run ahead of the input and still be filled.
    /// CMAF's timeline closes a forward step past a second, so its fill cap
    /// is [`SILENCE_FILL_CAP_TICKS`]; an RTMP connection's keeps a lone
    /// track's pause up to 10 s, and capped at 4 s the silence beside a
    /// source with a picture every 5 s would re-anchor at each picture and
    /// lay nothing at all.
    pub(crate) fn silence_start_within(&mut self, target: u64, rate: u32, cap: u64) -> bool {
        self.set_rate(rate);
        let anchor = match self.position().filter(|_| !self.stale) {
            None => true,
            Some(at) => target.saturating_sub(at) > cap,
        };
        if anchor {
            self.anchor(target, rate);
        }
        anchor
    }

    /// The position the next chunk of `samples` silent samples goes in at,
    /// while it still ends at or before `target`.
    pub(crate) fn next_silence(&self, samples: u64, target: u64) -> Option<u64> {
        let ticks = samples.saturating_mul(90_000) / u64::from(self.rate.max(1));
        self.position().filter(|at| at.saturating_add(ticks) <= target)
    }

    /// Silence is being laid down.
    pub(crate) fn mark_silence(&mut self) {
        self.in_silence = true;
    }

    /// A real source frame at `pts`, the newest picture at `video`: the
    /// picture's lead over the audio, measured afresh on the first real frame
    /// after silence, for the next fill to stop short by.
    pub(crate) fn mark_real_audio(&mut self, pts: u64, video: Option<u64>) {
        if std::mem::take(&mut self.in_silence) {
            self.video_lead_90k = 0;
        }
        if let Some(video) = video {
            self.video_lead_90k = self.video_lead_90k.max(video.saturating_sub(pts));
        }
    }
}

/// The most silence one tick of [`lay_silence`] lays beside a picture (46
/// AAC frames at 48 kHz): a longer pause is caught up over the next ticks,
/// at about 46 times real time, rather than encoded in one go.
pub(crate) const SILENCE_PER_TICK_90K: u64 = 90_000;

/// Lay `silent_fallback`'s silence while its watchdog says real audio is
/// absent, the rule RTMP and WebRTC share (CMAF's
/// `encode_silence_if_needed` is the same rule without a rate stage): up
/// to `picture` — the newest picture, unless the audio has run on past it
/// — less the video's lead over the audio, filling at most `per_tick` and
/// reaching at most `reach` ahead of the input (past it the silence
/// re-anchors at the picture); with no picture, one chunk a tick from the
/// encoder's input, else from `newest_audio`, each chunk's position handed
/// to `laid_alone`. `starting` is called ahead of a burst's first chunk.
/// The caller decides whether the watchdog allows any.
///
/// While the stage converts the rate the silence goes through it, at the
/// source's rate and channel count, so the real audio its resampler still
/// holds (up to ~8 ms) goes out ahead of the silence on time and the stage
/// runs on unbroken. Laid straight into the encoder, the silence went in
/// ahead of that audio, which came out after it — when the real audio
/// returned, late by the whole silence. A re-anchor runs the stage out
/// instead ([`AudioEncoder::reanchor_through`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn lay_silence(
    encoder: &mut AudioEncoder,
    stage: &mut crate::engine::audio_transcode::EncoderStage,
    sg: &mut crate::engine::audio_silence::SilenceGenerator,
    input: &mut EncoderInputClock,
    picture: Option<u64>,
    newest_audio: Option<u64>,
    reach: u64,
    per_tick: u64,
    mut starting: impl FnMut(),
    mut laid_alone: impl FnMut(u64),
) {
    let enc_rate = encoder.params().sample_rate.max(1);
    let through = stage.rate_converted_input();
    let (rate, chunk) = match through {
        Some((src_rate, _)) => {
            (src_rate, (sg.chunk_samples() as u64 * u64::from(src_rate) / u64::from(enc_rate)).max(1))
        }
        None => (enc_rate, sg.chunk_samples() as u64),
    };
    let mut submit = |encoder: &mut AudioEncoder,
                      stage: &mut crate::engine::audio_transcode::EncoderStage,
                      sg: &mut crate::engine::audio_silence::SilenceGenerator,
                      at: u64| {
        if !sg.is_emitting() {
            starting();
        }
        let (planar, _) = sg.next_chunk();
        match through {
            Some((src_rate, channels)) => {
                let zeros = vec![vec![0.0f32; chunk as usize]; channels as usize];
                matches!(encoder.submit_through(stage, &zeros, src_rate, at), Ok(true))
            }
            None => encoder.submit_planar(planar, at),
        }
    };
    match picture {
        Some(video) => {
            let target = input.silence_target(video);
            if input.silence_start_within(target, rate, reach) {
                encoder.reanchor_through(stage);
            }
            let end = input.position().map_or(target, |at| target.min(at.saturating_add(per_tick)));
            while let Some(at) = input.next_silence(chunk, end) {
                if !submit(encoder, stage, sg, at) {
                    input.refused();
                    break;
                }
                input.took(chunk);
                input.mark_silence();
            }
        }
        None => {
            let Some(start) = input.position().or(newest_audio) else {
                return;
            };
            if input.silence_start(start, rate) {
                encoder.reanchor_through(stage);
            }
            let Some(at) = input.position() else {
                return;
            };
            if submit(encoder, stage, sg, at) {
                input.took(chunk);
                input.mark_silence();
                laid_alone(at);
            } else {
                input.refused();
            }
        }
    }
}

// ── Internal: ffmpeg command line ───────────────────────────────────────────

/// Build the ffmpeg argv for the requested codec. All commands include
/// `-hide_banner -nostats -loglevel warning -flush_packets 1` to keep
/// stderr clean and minimise output latency.
fn build_ffmpeg_args(params: &EncoderParams) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostats".into(),
        "-loglevel".into(),
        "warning".into(),
        // -fflags +nobuffer reduces input-side buffering;
        // -avioflags direct disables the libavio output buffer entirely so
        //   each muxer write hits the pipe immediately;
        // -fflags +flush_packets is the format-level form of -flush_packets
        //   1; enables it explicitly here so the muxer flushes per packet;
        // -analyzeduration 0 -probesize 32 stops ffmpeg from buffering
        //   ~5 seconds of input before deciding what to do with raw PCM.
        //   Without these two, ffmpeg waits for default `analyzeduration`
        //   (5 s) of input before opening the decoder, which causes a
        //   ~4-5 second startup latency on the encoded stream.
        "-fflags".into(),
        "+nobuffer+flush_packets".into(),
        "-avioflags".into(),
        "direct".into(),
        "-analyzeduration".into(),
        "0".into(),
        "-probesize".into(),
        "32".into(),
        // Input: raw s32le PCM on stdin.
        "-f".into(),
        "s32le".into(),
        "-ar".into(),
        params.sample_rate.to_string(),
        "-ac".into(),
        params.channels.to_string(),
        "-i".into(),
        "pipe:0".into(),
    ];

    // Per-codec encoder + output container.
    let bitrate = format!("{}k", params.target_bitrate_kbps);
    let target_sr = params.target_sample_rate.to_string();
    let target_ch = params.target_channels.to_string();

    match params.codec {
        AudioCodec::AacLc => {
            args.extend([
                "-c:a".into(), "aac".into(),
                "-profile:a".into(), "aac_low".into(),
                "-b:a".into(), bitrate,
                "-ar".into(), target_sr,
                "-ac".into(), target_ch,
                "-f".into(), "adts".into(),
            ]);
        }
        AudioCodec::HeAacV1 => {
            // HE-AAC v1: requires libfdk_aac. The spawn() path checks
            // this and refuses to start if libfdk_aac is missing, so
            // by the time we build args we know it's available.
            args.extend([
                "-c:a".into(), "libfdk_aac".into(),
                "-profile:a".into(), "aac_he".into(),
                "-b:a".into(), bitrate,
                "-ar".into(), target_sr,
                "-ac".into(), target_ch,
                "-f".into(), "adts".into(),
            ]);
        }
        AudioCodec::HeAacV2 => {
            // HE-AAC v2 (PS): requires libfdk_aac. Same gating as v1.
            args.extend([
                "-c:a".into(), "libfdk_aac".into(),
                "-profile:a".into(), "aac_he_v2".into(),
                "-b:a".into(), bitrate,
                "-ar".into(), target_sr,
                "-ac".into(), target_ch,
                "-f".into(), "adts".into(),
            ]);
        }
        AudioCodec::Opus => {
            // Opus mandates 48 kHz on the wire (libopus internal rate).
            // Mux as ogg so each Opus packet lands in a discrete OGG page
            // we can frame on stdout.
            //
            // libopus rate-control modes via ffmpeg's `-vbr` flag:
            //   `on` (default)   — unconstrained VBR
            //   `constrained`    — VBR with a peak cap (bitrate-aware)
            //   `off`            — true CBR
            // Mapping `opus_vbr_mode`:
            //   None       → keep libopus default (unconstrained VBR)
            //   "vbr"      → `constrained` (better BWE behaviour over UDP)
            //   "cbr"      → `off`
            let vbr_flag = match params.opus_vbr_mode.as_deref() {
                Some("cbr") => Some("off"),
                Some("vbr") => Some("constrained"),
                _ => None,
            };
            let frame_dur = params.opus_frame_duration_ms.unwrap_or(20);
            args.extend([
                "-c:a".into(), "libopus".into(),
                "-b:a".into(), bitrate,
                "-application".into(), "audio".into(),
                "-frame_duration".into(), frame_dur.to_string(),
                "-ar".into(), "48000".into(),
                "-ac".into(), target_ch,
            ]);
            if let Some(mode) = vbr_flag {
                args.extend(["-vbr".into(), mode.into()]);
            }
            // FEC + DTX are encoder-level toggles; libopus exposes them
            // via the AVDictionary on the codec context, which ffmpeg
            // surfaces as bare `-fec on/off` and `-dtx on/off`.
            if params.opus_fec {
                args.extend(["-fec".into(), "on".into()]);
            }
            if params.opus_dtx {
                args.extend(["-dtx".into(), "on".into()]);
            }
            args.extend(["-f".into(), "ogg".into()]);
        }
        AudioCodec::Mp2 => {
            args.extend([
                "-c:a".into(), "mp2".into(),
                "-b:a".into(), bitrate,
                "-ar".into(), target_sr,
                "-ac".into(), target_ch,
                "-f".into(), "mp2".into(),
            ]);
        }
        AudioCodec::Ac3 => {
            args.extend([
                "-c:a".into(), "ac3".into(),
                "-b:a".into(), bitrate,
                "-ar".into(), target_sr,
                "-ac".into(), target_ch,
                "-f".into(), "ac3".into(),
            ]);
        }
    }

    args.extend([
        "-flush_packets".into(),
        "1".into(),
        "pipe:1".into(),
    ]);

    args
}

// ── Internal: planar → interleaved s32le packing ────────────────────────────

/// Convert planar f32 PCM (channel-major `Vec<Vec<f32>>`) into interleaved
/// s32le bytes, clipping to `[-1.0, 1.0]` and scaling by `i32::MAX`.
///
/// Output layout (for stereo): `[L0 R0 L1 R1 L2 R2 ...]` with each sample
/// little-endian s32. This is the canonical PCM exchange format used by
/// ffmpeg's `-f s32le` input.
fn pack_planar_to_s32le_interleaved(planar: &[Vec<f32>], frames: usize, out: &mut BytesMut) {
    let n_ch = planar.len();
    for f in 0..frames {
        for ch in 0..n_ch {
            let s = planar[ch][f].clamp(-1.0, 1.0);
            // i32::MAX (0x7FFF_FFFF) keeps positive full-scale exactly
            // representable; the negative side has one extra LSB headroom.
            let s32 = (s * i32::MAX as f32) as i32;
            out.extend_from_slice(&s32.to_le_bytes());
        }
    }
}

// ── Internal: per-codec stdout framers ──────────────────────────────────────

/// State held across stdout reads to support frame-spanning byte chunks.
struct FramerState {
    codec: AudioCodec,
    /// Sample rate at which the encoder runs (used to derive PTS deltas).
    target_sample_rate: u32,
    /// Bytes left from a previous read that didn't form a full frame.
    leftover: BytesMut,
    /// Running PTS counter in 90 kHz units. Initialised on the first
    /// frame from the upstream input PTS via [`set_anchor_pts`].
    pts_90k: u64,
    /// Whether the PTS anchor has been set.
    anchor_set: bool,
}

impl FramerState {
    fn new(codec: AudioCodec, target_sample_rate: u32) -> Self {
        Self {
            codec,
            target_sample_rate,
            leftover: BytesMut::new(),
            pts_90k: 0,
            anchor_set: false,
        }
    }

    fn set_anchor_pts(&mut self, pts: u64) {
        if !self.anchor_set {
            self.pts_90k = pts;
            self.anchor_set = true;
        }
    }

    /// Increment the running PTS by `samples` worth of duration at the
    /// target sample rate, expressed in 90 kHz ticks.
    fn advance_pts(&mut self, samples: u32) {
        if self.target_sample_rate == 0 {
            return;
        }
        let ticks = (samples as u64) * 90_000 / (self.target_sample_rate as u64);
        self.pts_90k = self.pts_90k.saturating_add(ticks);
    }

    /// Feed new bytes from ffmpeg stdout. Returns any complete frames
    /// extracted (possibly empty if more bytes are needed).
    fn feed(&mut self, new_bytes: &[u8]) -> Vec<EncodedFrame> {
        self.leftover.extend_from_slice(new_bytes);
        let mut out = Vec::new();
        match self.codec {
            AudioCodec::AacLc | AudioCodec::HeAacV1 | AudioCodec::HeAacV2 => {
                self.frame_adts(&mut out);
            }
            AudioCodec::Opus => {
                self.frame_ogg_opus(&mut out);
            }
            AudioCodec::Mp2 => {
                self.frame_mp2(&mut out);
            }
            AudioCodec::Ac3 => {
                self.frame_ac3(&mut out);
            }
        }
        out
    }

    /// ADTS framer: AAC frames are self-delimited via the 13-bit
    /// `frame_length` field starting 30 bits into the 7-byte header.
    /// Sync word = `0xFFF` in the top 12 bits of the first 2 bytes.
    fn frame_adts(&mut self, out: &mut Vec<EncodedFrame>) {
        loop {
            // Find sync word.
            let buf = &self.leftover[..];
            let mut start: Option<usize> = None;
            let mut i = 0;
            while i + 1 < buf.len() {
                if buf[i] == 0xFF && (buf[i + 1] & 0xF0) == 0xF0 {
                    start = Some(i);
                    break;
                }
                i += 1;
            }
            let Some(s) = start else {
                // No sync — discard everything (resync) but keep last
                // byte in case it's the start of a sync word.
                let keep = self.leftover.len().saturating_sub(1);
                let _ = self.leftover.split_to(keep);
                return;
            };
            if s > 0 {
                let _ = self.leftover.split_to(s);
            }
            if self.leftover.len() < 7 {
                return; // need more bytes for the header
            }
            // frame_length is bits 30..43 (13 bits) measured from MSB of
            // byte 0. That's: ((b3 & 0x03) << 11) | (b4 << 3) | (b5 >> 5).
            let b3 = self.leftover[3] as usize;
            let b4 = self.leftover[4] as usize;
            let b5 = self.leftover[5] as usize;
            let frame_len = ((b3 & 0x03) << 11) | (b4 << 3) | (b5 >> 5);
            if !(7..=8191).contains(&frame_len) {
                // Bogus length — skip one byte and resync.
                let _ = self.leftover.split_to(1);
                continue;
            }
            if self.leftover.len() < frame_len {
                return; // need more bytes for the body
            }
            let frame_bytes = self.leftover.split_to(frame_len).freeze();
            let pts = self.pts_90k;
            self.advance_pts(1024); // AAC-LC = 1024 samples per frame
            out.push(EncodedFrame { data: frame_bytes, pts });
        }
    }

    /// OGG/Opus framer: parses OGG pages and emits one EncodedFrame per
    /// Opus packet (one packet per RTP payload per RFC 7587).
    ///
    /// OGG page header (RFC 3533 §6):
    /// ```text
    ///   0 capture_pattern[4]   "OggS"
    ///   4 stream_structure_version (1)
    ///   5 header_type_flag       (1)
    ///   6 granule_position       (8 LE)
    ///  14 bitstream_serial       (4 LE)
    ///  18 page_sequence          (4 LE)
    ///  22 CRC32                  (4 LE)
    ///  26 page_segments          (1)
    ///  27 segment_table[page_segments]
    ///     payload follows
    /// ```
    /// Each Opus packet is one or more consecutive segments of length 255
    /// terminated by a segment of length < 255 (or by the page boundary if
    /// the packet is continued on the next page).
    fn frame_ogg_opus(&mut self, out: &mut Vec<EncodedFrame>) {
        loop {
            let buf = &self.leftover[..];
            // Find OggS.
            let mut start: Option<usize> = None;
            let mut i = 0;
            while i + 4 <= buf.len() {
                if &buf[i..i + 4] == b"OggS" {
                    start = Some(i);
                    break;
                }
                i += 1;
            }
            let Some(s) = start else {
                // No OggS in buffer — keep last 3 bytes in case they're
                // the start of a marker.
                let keep = self.leftover.len().saturating_sub(3);
                let _ = self.leftover.split_to(keep);
                return;
            };
            if s > 0 {
                let _ = self.leftover.split_to(s);
            }
            if self.leftover.len() < 27 {
                return; // need more bytes for the fixed header
            }
            let header_type = self.leftover[5];
            let n_segments = self.leftover[26] as usize;
            let header_len = 27 + n_segments;
            if self.leftover.len() < header_len {
                return; // need more bytes for the segment table
            }
            // Sum segment lengths to get the page payload size.
            let mut payload_len: usize = 0;
            for j in 0..n_segments {
                payload_len += self.leftover[27 + j] as usize;
            }
            if self.leftover.len() < header_len + payload_len {
                return; // need more bytes for the page payload
            }

            // We have a complete page. Copy the segment table and payload
            // out of the leftover buffer so we can mutate self while
            // processing them.
            let segment_table: Vec<usize> = (0..n_segments)
                .map(|j| self.leftover[27 + j] as usize)
                .collect();
            let payload_vec: Vec<u8> =
                self.leftover[header_len..header_len + payload_len].to_vec();

            // Consume the page from the buffer up front.
            let _ = self.leftover.split_to(header_len + payload_len);

            // Walk the segment table to extract individual Opus packets.
            // A packet is a run of 255-length segments terminated by a
            // < 255 segment. Skip OpusHead / OpusTags container metadata.
            let mut packet_buf: Vec<u8> = Vec::new();
            let mut packet_offset: usize = 0;
            for &seg_len in &segment_table {
                let seg = &payload_vec[packet_offset..packet_offset + seg_len];
                packet_buf.extend_from_slice(seg);
                packet_offset += seg_len;
                if seg_len < 255 {
                    // End of an Opus packet.
                    if !packet_buf.is_empty() && !is_opus_header(&packet_buf, header_type) {
                        let frame_data = Bytes::from(std::mem::take(&mut packet_buf));
                        let pts = self.pts_90k;
                        // Opus frame_duration=20ms ⇒ 960 samples @ 48 kHz.
                        let samples_per_frame =
                            (self.target_sample_rate / 50).max(1);
                        self.advance_pts(samples_per_frame);
                        out.push(EncodedFrame { data: frame_data, pts });
                    } else {
                        packet_buf.clear();
                    }
                }
            }
        }
    }

    /// MP2 framer: MPEG audio layer II frames. Sync word `0xFFF` (top 12
    /// bits). Frame size is computed from the bitrate and sample rate
    /// fields in the header.
    fn frame_mp2(&mut self, out: &mut Vec<EncodedFrame>) {
        loop {
            let buf = &self.leftover[..];
            // Find sync word.
            let mut start: Option<usize> = None;
            let mut i = 0;
            while i + 1 < buf.len() {
                if buf[i] == 0xFF && (buf[i + 1] & 0xF0) == 0xF0 {
                    start = Some(i);
                    break;
                }
                i += 1;
            }
            let Some(s) = start else {
                let keep = self.leftover.len().saturating_sub(1);
                let _ = self.leftover.split_to(keep);
                return;
            };
            if s > 0 {
                let _ = self.leftover.split_to(s);
            }
            if self.leftover.len() < 4 {
                return;
            }
            let h1 = self.leftover[1];
            let h2 = self.leftover[2];
            // version: bits 19-20: 11=MPEG-1, 10=MPEG-2, 00=MPEG-2.5
            let version_id = (h1 >> 3) & 0x03;
            // layer: bits 17-18: 10=Layer II
            let layer = (h1 >> 1) & 0x03;
            if layer != 0b10 {
                let _ = self.leftover.split_to(1);
                continue;
            }
            // bitrate index (4 bits) bits 12-15
            let br_idx = (h2 >> 4) & 0x0F;
            // sample rate index (2 bits) bits 10-11
            let sr_idx = (h2 >> 2) & 0x03;
            // padding bit, bit 9
            let padding = ((h2 >> 1) & 0x01) as usize;
            let bitrate_kbps = mp2_bitrate_kbps(version_id, br_idx);
            let sample_rate = mp2_sample_rate_hz(version_id, sr_idx);
            if bitrate_kbps == 0 || sample_rate == 0 {
                let _ = self.leftover.split_to(1);
                continue;
            }
            // Layer II frame size (bytes) = (144 * bitrate / sample_rate) + padding.
            let frame_len = (144 * bitrate_kbps * 1000 / sample_rate) as usize + padding;
            if frame_len < 4 || self.leftover.len() < frame_len {
                if frame_len < 4 {
                    let _ = self.leftover.split_to(1);
                    continue;
                }
                return;
            }
            let frame_bytes = self.leftover.split_to(frame_len).freeze();
            let pts = self.pts_90k;
            // MP2: 1152 samples per frame (Layer II).
            self.advance_pts(1152);
            out.push(EncodedFrame { data: frame_bytes, pts });
        }
    }

    /// AC-3 framer: sync word `0x0B77`. Frame size from `frmsizecod` field
    /// in byte 4 (top 6 bits). See ATSC A/52 §5.3.
    fn frame_ac3(&mut self, out: &mut Vec<EncodedFrame>) {
        loop {
            let buf = &self.leftover[..];
            // Find 0x0B77.
            let mut start: Option<usize> = None;
            let mut i = 0;
            while i + 1 < buf.len() {
                if buf[i] == 0x0B && buf[i + 1] == 0x77 {
                    start = Some(i);
                    break;
                }
                i += 1;
            }
            let Some(s) = start else {
                let keep = self.leftover.len().saturating_sub(1);
                let _ = self.leftover.split_to(keep);
                return;
            };
            if s > 0 {
                let _ = self.leftover.split_to(s);
            }
            if self.leftover.len() < 6 {
                return;
            }
            // fscod = byte 4 bits 6-7, frmsizecod = byte 4 bits 0-5.
            let fscod = (self.leftover[4] >> 6) & 0x03;
            let frmsizecod = self.leftover[4] & 0x3F;
            let frame_size_words = ac3_frame_size_words(fscod, frmsizecod);
            if frame_size_words == 0 {
                let _ = self.leftover.split_to(1);
                continue;
            }
            let frame_len = frame_size_words * 2;
            if self.leftover.len() < frame_len {
                return;
            }
            let frame_bytes = self.leftover.split_to(frame_len).freeze();
            let pts = self.pts_90k;
            // AC-3: 1536 samples per frame.
            self.advance_pts(1536);
            out.push(EncodedFrame { data: frame_bytes, pts });
        }
    }
}

/// Detect Opus header packets ("OpusHead" / "OpusTags") which the framer
/// must skip — they're container metadata, not audio frames. The first OGG
/// page in an Opus stream has the BOS flag (0x02) set.
fn is_opus_header(packet: &[u8], header_type_flag: u8) -> bool {
    if (header_type_flag & 0x02) != 0 {
        return true;
    }
    if packet.len() >= 8
        && (&packet[..8] == b"OpusHead" || &packet[..8] == b"OpusTags") {
            return true;
        }
    false
}

/// MP2 bitrate table (kbps). `version_id` and `bitrate_idx` are the 2-bit
/// version and 4-bit bitrate fields from the MPEG audio frame header.
/// Returns 0 for invalid combinations.
fn mp2_bitrate_kbps(version_id: u8, br_idx: u8) -> u32 {
    // Layer II bitrates per ISO/IEC 11172-3 (MPEG-1) and 13818-3 (MPEG-2/-2.5).
    // version_id: 11 = MPEG-1, 10 = MPEG-2, 00 = MPEG-2.5
    const MPEG1_L2: [u32; 16] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 0,
    ];
    const MPEG2_L2: [u32; 16] = [
        0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
    ];
    let idx = br_idx as usize;
    match version_id {
        0b11 => MPEG1_L2[idx],
        0b10 | 0b00 => MPEG2_L2[idx],
        _ => 0,
    }
}

/// MP2 sample rate table (Hz). Returns 0 for invalid combinations.
fn mp2_sample_rate_hz(version_id: u8, sr_idx: u8) -> u32 {
    match (version_id, sr_idx) {
        (0b11, 0) => 44_100,
        (0b11, 1) => 48_000,
        (0b11, 2) => 32_000,
        (0b10, 0) => 22_050,
        (0b10, 1) => 24_000,
        (0b10, 2) => 16_000,
        (0b00, 0) => 11_025,
        (0b00, 1) => 12_000,
        (0b00, 2) => 8_000,
        _ => 0,
    }
}

/// AC-3 frame size lookup (16-bit words). `fscod`/`frmsizecod` come from
/// the second 16 bits of the frame header. See ATSC A/52 Table 5.18.
/// Returns 0 for invalid combinations.
fn ac3_frame_size_words(fscod: u8, frmsizecod: u8) -> usize {
    // ATSC A/52 Table 5.18 — Frame Size Code Table (32-bit words shown here
    // halved into 16-bit words for the framer's split unit).
    // fscod: 0=48k, 1=44.1k, 2=32k, 3=reserved.
    // We index by frmsizecod (0..=37) and fscod.
    if frmsizecod >= 38 || fscod >= 3 {
        return 0;
    }
    // Words per syncframe (16-bit words) for each fscod×frmsizecod.
    // Row format: [fscod=0 (48k), fscod=1 (44.1k), fscod=2 (32k)]
    const TABLE: [[u32; 3]; 19] = [
        [64, 69, 96],     // 32 kbps
        [80, 87, 120],    // 40 kbps
        [96, 104, 144],   // 48 kbps
        [112, 121, 168],  // 56 kbps
        [128, 139, 192],  // 64 kbps
        [160, 174, 240],  // 80 kbps
        [192, 208, 288],  // 96 kbps
        [224, 243, 336],  // 112 kbps
        [256, 278, 384],  // 128 kbps
        [320, 348, 480],  // 160 kbps
        [384, 417, 576],  // 192 kbps
        [448, 487, 672],  // 224 kbps
        [512, 557, 768],  // 256 kbps
        [640, 696, 960],  // 320 kbps
        [768, 835, 1152], // 384 kbps
        [896, 975, 1344], // 448 kbps
        [1024, 1114, 1536], // 512 kbps
        [1152, 1253, 1728], // 576 kbps
        [1280, 1393, 1920], // 640 kbps
    ];
    // frmsizecod values come in pairs (one per bitrate, two per row, but
    // both halves of each pair give the same frame size). Map frmsizecod
    // to a row index by frmsizecod / 2.
    let row = (frmsizecod / 2) as usize;
    if row >= TABLE.len() {
        return 0;
    }
    TABLE[row][fscod as usize] as usize
}

// ── Internal: supervisor + driver tasks ─────────────────────────────────────

async fn supervisor_loop(
    params: EncoderParams,
    mut pcm_rx: mpsc::Receiver<PcmChunk>,
    encoded_tx: mpsc::Sender<EncodedFrame>,
    cancel: CancellationToken,
    flow_id: String,
    output_id: String,
    stats: Arc<OutputStatsAccumulator>,
    events: Option<EventSender>,
    encode_stats: Arc<EncodeStats>,
) {
    tracing::info!(
        "audio_encode supervisor started: flow={} output={} codec={} sr={}/{} ch={}/{} br={}k",
        flow_id, output_id,
        params.codec.as_str(),
        params.sample_rate, params.target_sample_rate,
        params.channels, params.target_channels,
        params.target_bitrate_kbps,
    );

    if let Some(ref ev) = events {
        ev.emit_flow_with_details(
            EventSeverity::Info,
            crate::manager::events::category::AUDIO_ENCODE,
            format!(
                "audio encoder started: output '{}' codec={} {} kbps",
                output_id, params.codec.as_str(), params.target_bitrate_kbps
            ),
            &flow_id,
            serde_json::json!({
                "output_id": output_id,
                "codec": params.codec.as_str(),
                "bitrate_kbps": params.target_bitrate_kbps,
                "sample_rate": params.target_sample_rate,
                "channels": params.target_channels,
            }),
        );
    }

    let mut restart_count: u32 = 0;
    let mut window_start = std::time::Instant::now();

    loop {
        if cancel.is_cancelled() {
            break;
        }

        // Reset the restart window if enough time has passed.
        if window_start.elapsed() >= RESTART_WINDOW {
            window_start = std::time::Instant::now();
            restart_count = 0;
        }

        // Spawn ffmpeg.
        let args = build_ffmpeg_args(&params);
        tracing::info!(
            "audio_encode '{}' about to spawn ffmpeg with {} args",
            output_id, args.len()
        );
        let mut cmd = Command::new("ffmpeg");
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(c) => {
                let pid = c.id().unwrap_or(0);
                tracing::info!(
                    "audio_encode '{}' ffmpeg sidecar spawned: pid={pid} args={:?}",
                    output_id, args
                );
                c
            }
            Err(e) => {
                tracing::error!(
                    "audio_encode '{}' failed to spawn ffmpeg: {e}",
                    output_id
                );
                restart_count += 1;
                encode_stats.inc_restart();
                if restart_count > MAX_RESTARTS {
                    break;
                }
                let backoff = compute_backoff(restart_count);
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = cancel.cancelled() => break,
                }
                continue;
            }
        };

        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");

        // Spawn the three driver tasks. We use a per-process cancellation
        // token so we can tear them down without affecting the supervisor's
        // outer cancel token (which gets re-used for the next restart).
        let proc_cancel = cancel.child_token();

        // We can't move pcm_rx into the writer task because we need to
        // keep using it after the process restarts. Use a per-process
        // bridging channel that the supervisor pumps from pcm_rx into.
        // For B.1 simplicity, use a take/restore pattern: move pcm_rx into
        // a small task that owns it for this process iteration, then
        // recover it on exit. We do this via an Option dance.
        let (writer_done_tx, writer_done_rx) = tokio::sync::oneshot::channel();
        let (reader_done_tx, reader_done_rx) = tokio::sync::oneshot::channel();
        let (stderr_done_tx, stderr_done_rx) = tokio::sync::oneshot::channel();

        let pcm_rx_for_writer = std::mem::replace(&mut pcm_rx, mpsc::channel(1).1);
        let writer_cancel = proc_cancel.clone();
        let writer_stats = stats.clone();
        let writer_handle = tokio::spawn(stdin_writer_task(
            stdin,
            pcm_rx_for_writer,
            writer_cancel,
            writer_done_tx,
            writer_stats,
        ));

        let reader_cancel = proc_cancel.clone();
        let encoded_tx_clone = encoded_tx.clone();
        let reader_params = params.clone();
        let reader_handle = tokio::spawn(stdout_reader_task(
            stdout,
            reader_params,
            encoded_tx_clone,
            reader_cancel,
            reader_done_tx,
        ));

        let stderr_cancel = proc_cancel.clone();
        let stderr_label = format!("flow={} output={}", flow_id, output_id);
        let stderr_handle = tokio::spawn(stderr_drainer_task(
            stderr,
            stderr_label,
            stderr_cancel,
            stderr_done_tx,
        ));

        // Wait for any of: cancel, child exit, or one of the driver tasks
        // to finish (which signals an error).
        let exit_status: std::process::ExitStatus;
        tokio::select! {
            _ = cancel.cancelled() => {
                tracing::debug!(
                    "audio_encode '{}': cancellation received, tearing down",
                    output_id
                );
                proc_cancel.cancel();
                let _ = wait_with_timeout(&mut child).await;
                let _ = writer_handle.await;
                let _ = reader_handle.await;
                let _ = stderr_handle.await;
                break;
            }
            r = child.wait() => {
                exit_status = match r {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::warn!(
                            "audio_encode '{}': child.wait error: {e}",
                            output_id
                        );
                        // Force a restart attempt.
                        restart_count += 1;
                        encode_stats.inc_restart();
                        proc_cancel.cancel();
                        let _ = writer_handle.await;
                        let _ = reader_handle.await;
                        let _ = stderr_handle.await;
                        if restart_count > MAX_RESTARTS {
                            break;
                        }
                        let backoff = compute_backoff(restart_count);
                        tokio::select! {
                            _ = tokio::time::sleep(backoff) => {}
                            _ = cancel.cancelled() => break,
                        }
                        // Recover the writer's pcm_rx from its done channel.
                        match writer_done_rx.await {
                            Ok(rx) => pcm_rx = rx,
                            Err(_) => break,
                        }
                        let _ = reader_done_rx.await;
                        let _ = stderr_done_rx.await;
                        continue;
                    }
                };
                proc_cancel.cancel();
                let _ = writer_handle.await;
                let _ = reader_handle.await;
                let _ = stderr_handle.await;
            }
        }

        if !exit_status.success() {
            tracing::warn!(
                "audio_encode '{}': ffmpeg exited with {} (restart {}/{})",
                output_id, exit_status, restart_count + 1, MAX_RESTARTS
            );
        } else {
            tracing::debug!(
                "audio_encode '{}': ffmpeg exited cleanly",
                output_id
            );
        }

        // Recover the writer task's pcm_rx so the next iteration can
        // re-use it. The writer task hands it back via a oneshot when it
        // exits.
        match writer_done_rx.await {
            Ok(rx) => pcm_rx = rx,
            Err(_) => {
                // Writer dropped the sender without sending — channel
                // permanently closed. Bail.
                break;
            }
        }
        let _ = reader_done_rx.await;
        let _ = stderr_done_rx.await;

        if cancel.is_cancelled() {
            break;
        }

        restart_count += 1;
        encode_stats.inc_restart();
        if restart_count > MAX_RESTARTS {
            tracing::error!(
                "audio_encode '{}': giving up after {} restarts in {} seconds",
                output_id, MAX_RESTARTS, RESTART_WINDOW.as_secs()
            );
            if let Some(ref ev) = events {
                ev.emit_flow(
                    EventSeverity::Critical,
                    crate::manager::events::category::AUDIO_ENCODE,
                    format!(
                        "audio encoder failed: output '{}' exhausted {} restarts in {} s",
                        output_id, MAX_RESTARTS, RESTART_WINDOW.as_secs()
                    ),
                    &flow_id,
                );
            }
            break;
        }
        if let Some(ref ev) = events {
            ev.emit_flow_with_details(
                EventSeverity::Warning,
                crate::manager::events::category::AUDIO_ENCODE,
                format!(
                    "audio encoder restarted: output '{}' restart {}/{}",
                    output_id, restart_count, MAX_RESTARTS
                ),
                &flow_id,
                serde_json::json!({
                    "output_id": output_id,
                    "restart_count": restart_count,
                    "max_restarts": MAX_RESTARTS,
                }),
            );
        }
        let backoff = compute_backoff(restart_count);
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = cancel.cancelled() => break,
        }
    }

    tracing::info!(
        "audio_encode supervisor stopped: flow={} output={}",
        flow_id, output_id
    );
}

fn compute_backoff(restart_count: u32) -> Duration {
    let secs = (1u64 << restart_count.min(5)).min(MAX_BACKOFF.as_secs());
    Duration::from_secs(secs)
}

async fn wait_with_timeout(child: &mut Child) {
    match tokio::time::timeout(GRACEFUL_EXIT_TIMEOUT, child.wait()).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::debug!("audio_encode child.wait error: {e}"),
        Err(_) => {
            tracing::debug!("audio_encode child did not exit, killing");
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

/// stdin writer task: pulls PCM chunks from the bounded channel and
/// writes them to ffmpeg stdin. Hands the receiver back via a oneshot
/// on exit so the supervisor can re-use it for the next process iteration.
async fn stdin_writer_task(
    mut stdin: ChildStdin,
    mut pcm_rx: mpsc::Receiver<PcmChunk>,
    cancel: CancellationToken,
    done_tx: tokio::sync::oneshot::Sender<mpsc::Receiver<PcmChunk>>,
    _stats: Arc<OutputStatsAccumulator>,
) {
    tracing::debug!("audio_encode stdin_writer_task started");
    let mut chunks_written = 0u64;
    let mut bytes_written = 0u64;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            opt = pcm_rx.recv() => {
                let Some(chunk) = opt else {
                    tracing::debug!(
                        "audio_encode stdin_writer_task: pcm_rx closed after {chunks_written} chunks / {bytes_written} bytes",
                    );
                    break;
                };
                let chunk_len = chunk.data.len();
                let write_fut = stdin.write_all(&chunk.data);
                match tokio::time::timeout(STDIN_WRITE_TIMEOUT, write_fut).await {
                    Ok(Ok(())) => {
                        chunks_written += 1;
                        bytes_written += chunk_len as u64;
                        if chunks_written == 1 || chunks_written.is_multiple_of(50) {
                            tracing::debug!(
                                "audio_encode stdin_writer_task: chunks={chunks_written} bytes={bytes_written}"
                            );
                        }
                        // Flush each chunk so ffmpeg sees it promptly. Without
                        // this, the OS pipe buffer can hold ~64 KB before
                        // ffmpeg ever runs its read loop, delaying the first
                        // encoded frame for several seconds.
                        if let Err(e) = stdin.flush().await {
                            tracing::debug!("audio_encode stdin flush failed: {e}");
                            break;
                        }
                    }
                    Ok(Err(e)) => {
                        tracing::debug!("audio_encode stdin write failed: {e}");
                        break;
                    }
                    Err(_) => {
                        tracing::warn!("audio_encode stdin write timed out");
                        break;
                    }
                }
            }
        }
    }
    tracing::debug!(
        "audio_encode stdin_writer_task exiting after {chunks_written} chunks / {bytes_written} bytes"
    );
    let _ = stdin.shutdown().await;
    drop(stdin);
    let _ = done_tx.send(pcm_rx);
}

/// stdout reader task: reads bytes from ffmpeg stdout, feeds them through
/// the per-codec framer, and pushes complete frames into encoded_tx.
async fn stdout_reader_task(
    stdout: ChildStdout,
    params: EncoderParams,
    encoded_tx: mpsc::Sender<EncodedFrame>,
    cancel: CancellationToken,
    done_tx: tokio::sync::oneshot::Sender<()>,
) {
    tracing::debug!("audio_encode stdout_reader_task started");
    let mut reader = BufReader::new(stdout);
    let mut buf = [0u8; 8192];
    let mut framer = FramerState::new(params.codec, params.target_sample_rate);
    // For Phase B's PTS anchor, the supervisor doesn't have a path to
    // pre-set the anchor PTS yet — the framer starts at PTS=0. The
    // consumer is responsible for re-stamping with upstream PTS as needed.
    framer.set_anchor_pts(0);

    let mut total_bytes_read = 0u64;
    let mut total_frames_emitted = 0u64;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            r = reader.read(&mut buf) => {
                match r {
                    Ok(0) => {
                        tracing::debug!(
                            "audio_encode stdout_reader_task: EOF after {total_bytes_read} bytes / {total_frames_emitted} frames"
                        );
                        break;
                    }
                    Ok(n) => {
                        total_bytes_read += n as u64;
                        let frames = framer.feed(&buf[..n]);
                        let n_frames = frames.len();
                        for f in frames {
                            // Drop on full — the consumer is too slow.
                            if encoded_tx.try_send(f).is_err() {
                                tracing::debug!("audio_encode encoded_tx full, dropping frame");
                            }
                        }
                        total_frames_emitted += n_frames as u64;
                        if total_frames_emitted == 1 || total_frames_emitted.is_multiple_of(50) {
                            tracing::debug!(
                                "audio_encode stdout_reader_task: bytes={total_bytes_read} frames={total_frames_emitted}"
                            );
                        }
                    }
                    Err(e) => {
                        tracing::debug!("audio_encode stdout read error: {e}");
                        break;
                    }
                }
            }
        }
    }
    tracing::debug!(
        "audio_encode stdout_reader_task exiting after {total_bytes_read} bytes / {total_frames_emitted} frames"
    );
    let _ = done_tx.send(());
}

/// stderr drainer task: continuously reads stderr to keep the pipe from
/// filling. Logs every line at debug level. Critical: ffmpeg deadlocks
/// when the stderr pipe fills (typically 64 KB on Linux), so this task
/// must always run alongside the stdin writer and stdout reader.
async fn stderr_drainer_task(
    stderr: ChildStderr,
    label: String,
    cancel: CancellationToken,
    done_tx: tokio::sync::oneshot::Sender<()>,
) {
    let mut reader = BufReader::new(stderr);
    let mut buf = [0u8; 4096];
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            r = reader.read(&mut buf) => {
                match r {
                    Ok(0) => break,
                    Ok(n) => {
                        let s = String::from_utf8_lossy(&buf[..n]);
                        for line in s.lines() {
                            if !line.is_empty() {
                                tracing::debug!("audio_encode[{label}] ffmpeg: {line}");
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
    let _ = done_tx.send(());
}

#[cfg(test)]
mod input_clock_tests {
    use super::*;

    const T: u64 = 900_000;

    fn anchored(rate: u32) -> EncoderInputClock {
        let mut c = EncoderInputClock::default();
        assert_eq!(c.place(T, false), Placement::Submit { reanchor: true }, "nothing to place against");
        c.anchor(T, rate);
        c
    }

    /// Frames handed over at their own PTS, one after another, stay on the
    /// encoder's input timeline — at 44.1 kHz too, where a frame is no whole
    /// number of ticks.
    #[test]
    fn contiguous_input_never_reanchors() {
        for rate in [48_000u32, 44_100] {
            let mut c = anchored(rate);
            for k in 0..2_000u64 {
                let pts = T + k * 1_024 * 90_000 / u64::from(rate);
                assert_eq!(c.place(pts, false), Placement::Submit { reanchor: false }, "{rate}: frame {k}");
                assert_eq!(c.place(pts, true), Placement::Submit { reanchor: false }, "{rate}: frame {k}");
                c.took(1_024);
            }
        }
    }

    /// A frame further ahead of the input than the slack is a gap: covered
    /// with zeros under the silent fallback when no longer than the fill
    /// cap, else re-anchored on. Within the slack it is the next frame.
    #[test]
    fn a_gap_past_the_slack_reanchors_or_is_filled_under_silent_fallback() {
        let c = anchored(48_000);
        assert_eq!(c.place(T + 9_000, false), Placement::Submit { reanchor: true });
        assert_eq!(c.place(T + 9_000, true), Placement::FillThenSubmit { samples: 4_800 });
        for fill in [false, true] {
            assert_eq!(c.place(T + 5 * 90_000, fill), Placement::Submit { reanchor: true }, "5 s ahead");
            assert_eq!(c.place(T + 1_920, fill), Placement::Submit { reanchor: false }, "a frame ahead");
        }
    }

    /// A frame behind the input — silence that overshot the audio's return,
    /// a seam repeating audio already encoded — is held back until the source
    /// catches up; behind by more than the fill cap it is a jump.
    #[test]
    fn input_behind_is_skipped_until_it_catches_up_and_reanchors_past_the_cap() {
        let mut c = anchored(48_000);
        c.took(48_000 * 10);
        let at = c.position().unwrap();
        assert_eq!(at, T + 10 * 90_000);
        for fill in [false, true] {
            assert_eq!(c.place(at - 9_000, fill), Placement::Skip, "100 ms behind");
            assert_eq!(c.place(at - 5 * 90_000, fill), Placement::Submit { reanchor: true }, "5 s behind");
            assert_eq!(c.place(at - 1_920, fill), Placement::Submit { reanchor: false }, "a frame behind");
        }
    }

    /// Just after an input switch a source behind the input past the slack
    /// is re-anchored on, not held back — as far back as the reach the
    /// caller gives, and held back past it; within the slack, forwards and
    /// past the cap the placement is [`EncoderInputClock::place`]'s.
    #[test]
    fn after_a_switch_a_source_behind_is_reanchored_on() {
        let mut c = anchored(48_000);
        c.took(48_000 * 10);
        let at = c.position().unwrap();
        for fill in [false, true] {
            assert_eq!(c.place(at - 9_000, fill), Placement::Skip);
            let reanchored = Placement::Submit { reanchor: true };
            assert_eq!(c.place_after_switch(at - 9_000, fill, 90_000), reanchored, "100 ms behind");
            assert_eq!(c.place_after_switch(at - 9_000, fill, 9_000), reanchored, "at the reach");
            assert_eq!(c.place_after_switch(at - 9_001, fill, 9_000), Placement::Skip, "past the reach");
            assert_eq!(c.place_after_switch(at - 2 * 90_000, fill, 90_000), Placement::Skip, "2 s behind");
            for pts in [at - 1_920, at, at + 9_000, at - 5 * 90_000] {
                for reach in [0, 90_000, u64::MAX] {
                    assert_eq!(c.place_after_switch(pts, fill, reach), c.place(pts, fill), "{pts}");
                }
            }
        }
    }

    /// An encoder rebuilt for a source at another rate counts on from where
    /// the input was: 48 kHz silence, then 44.1 kHz frames, the position
    /// continuous across the change and running at the new rate.
    #[test]
    fn a_rate_change_carries_the_position_over() {
        let mut c = anchored(48_000);
        for _ in 0..10 {
            c.took(1_024);
        }
        let before = c.position().unwrap();
        assert_eq!(before, T + 19_200);
        c.set_rate(48_000);
        assert_eq!(c.position(), Some(before), "the same rate changes nothing");
        c.set_rate(44_100);
        assert_eq!((c.position(), c.rate()), (Some(before), 44_100));
        for n in 1..=100u64 {
            c.took(1_024);
            let want = before + n * 1_024 * 90_000 / 44_100;
            assert!(c.position().unwrap().abs_diff(want) <= 1, "frame {n}: {:?} vs {want}", c.position());
            assert_eq!(c.place(want, false), Placement::Submit { reanchor: false });
        }
    }

    /// A submit the encoder refused was never taken: the next placement
    /// re-anchors, where counting it ran the input ahead of the encoder and
    /// every later frame read as behind it.
    #[test]
    fn a_refused_submit_reanchors_the_next_placement() {
        let mut c = anchored(48_000);
        c.took(1_024);
        assert_eq!(c.place(T + 1_920, false), Placement::Submit { reanchor: false });
        c.refused();
        assert_eq!(c.place(T + 1_920, false), Placement::Submit { reanchor: true });
        assert_eq!(c.place(T + 1_920, true), Placement::Submit { reanchor: true });
        c.anchor(T + 1_920, 48_000);
        assert_eq!(c.place(T + 1_920, false), Placement::Submit { reanchor: false }, "anchored afresh");
        // A silence start re-anchors a stale input too.
        c.refused();
        assert!(c.silence_start(T + 1_920, 48_000));
        assert_eq!(c.place(T + 1_920, false), Placement::Submit { reanchor: false });
    }

    /// Silence starts at its target, with nothing laid until the target moves
    /// on; it is then laid in whole chunks up to the target, never past it,
    /// and a target moving further than any fill re-anchors it there.
    #[test]
    fn silence_starts_at_the_target_and_follows_a_jump_past_the_cap() {
        let mut c = EncoderInputClock::default();
        assert!(c.silence_start(T, 48_000), "no position: anchored at the target");
        assert_eq!((c.position(), c.rate()), (Some(T), 48_000));
        assert_eq!(c.next_silence(1_024, T), None, "nothing to lay yet");
        let target = T + 90_000;
        assert!(!c.silence_start(target, 48_000), "a second on: laid, not re-anchored");
        let mut laid = Vec::new();
        while let Some(at) = c.next_silence(1_024, target) {
            laid.push(at);
            c.took(1_024);
            c.mark_silence();
        }
        assert_eq!(laid.len(), 46, "46 chunks of 1 920 ticks fit in a second");
        assert!(laid.windows(2).all(|w| w[1] - w[0] == 1_920));
        assert_eq!(laid[0], T);
        assert!(c.position().unwrap() <= target && target - c.position().unwrap() < 1_920);
        // The picture jumps an hour: the silence follows it.
        let jumped = target + 3_600 * 90_000;
        assert!(c.silence_start(jumped, 48_000));
        assert_eq!(c.position(), Some(jumped));
        // Within the cap it is a gap, filled.
        assert!(!c.silence_start(jumped + 3 * 90_000, 48_000));
    }

    /// The picture's lead over the audio is the largest seen over a run of
    /// real audio, and measured afresh on the first real frame after
    /// silence: silence stops short of the picture by it.
    #[test]
    fn the_lead_is_measured_afresh_after_silence() {
        let mut c = EncoderInputClock::default();
        assert_eq!(c.silence_target(T), T, "no lead measured");
        c.mark_real_audio(T, Some(T + 27_000));
        c.mark_real_audio(T + 1_920, Some(T + 1_920 + 9_000));
        c.mark_real_audio(T + 3_840, None);
        assert_eq!(c.silence_target(T + 90_000), T + 90_000 - 27_000, "the largest lead of the run");
        c.mark_silence();
        c.mark_real_audio(T + 90_000, Some(T + 90_000 + 9_000));
        assert_eq!(c.silence_target(T + 180_000), T + 180_000 - 9_000, "a new run, measured afresh");
        assert_eq!(c.silence_target(1_000), 0, "never below zero");
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// edge#210: fdk's 7.1 is channel configuration 12, which ADTS cannot
    /// hold — every 7.1 AAC frame went out saying 4 (4.0), with no PCE. Each
    /// frame now says 0 and opens with the PCE fdk writes for that layout
    /// (centre, front pair, surround pair, rear pair, LFE), so its
    /// configuration names eight channels, and the frames decode as eight,
    /// each input's tone on a channel of its own (the LFE input's 900 Hz is
    /// filtered out by the encoder's LFE band limit, so that input is the
    /// one not told apart). ffmpeg decodes them as 7.1 too, each input on its
    /// own channel in WAV order (checked by hand).
    #[cfg(feature = "fdk-aac")]
    #[test]
    fn a_7_1_aac_frame_carries_its_layout() {
        let mut enc = AudioEncoder::spawn(
            EncoderParams {
                codec: AudioCodec::AacLc,
                sample_rate: 48_000,
                channels: 8,
                target_bitrate_kbps: 448,
                target_sample_rate: 48_000,
                target_channels: 8,
                opus_vbr_mode: None,
                opus_fec: false,
                opus_dtx: false,
                opus_frame_duration_ms: None,
            },
            CancellationToken::new(),
            "f".into(),
            "o".into(),
            Arc::new(OutputStatsAccumulator::new("o".into(), "o".into(), "ts".into())),
            None,
        )
        .expect("an 8-channel fdk encoder");
        let tone = |ch: usize, k: usize| -> Vec<f32> {
            let f = 300.0 + 200.0 * ch as f32;
            (0..1024).map(|i| 0.2 * (2.0 * std::f32::consts::PI * f * (k * 1024 + i) as f32 / 48_000.0).sin()).collect()
        };
        for k in 0..24 {
            let planar: Vec<Vec<f32>> = (0..8).map(|ch| tone(ch, k)).collect();
            assert!(enc.submit_planar(&planar, k as u64 * 1_920));
        }
        let frames: Vec<EncodedFrame> = enc.drain().into_iter().filter(|f| !f.data.is_empty()).collect();
        assert!(frames.len() >= 20, "{} frames", frames.len());
        let mut dec = aac_audio::AacDecoder::open_adts().expect("an ADTS decoder");
        dec.set_max_output_channels(None).expect("no downmix");
        let mut power = [[0.0f64; 8]; 8];
        for (i, f) in frames.iter().enumerate() {
            let (au, (profile, sr_idx, ch_cfg)) =
                crate::engine::audio_au::adts_access_unit(&f.data).expect("one whole ADTS frame");
            assert_eq!(ch_cfg, 0, "frame {i}: channel configuration 0, not 12 masked to 4");
            let cfg = crate::engine::aac_config::AacConfig::from_adts(profile, sr_idx, ch_cfg, au)
                .unwrap_or_else(|| panic!("frame {i}: its raw_data_block opens with the PCE"));
            assert_eq!(cfg.channels(), 8, "frame {i}: the PCE names eight channels");
            let pcm = dec.decode_frame(&f.data).unwrap_or_else(|e| panic!("frame {i}: {e}"));
            assert_eq!(pcm.planar.len(), 8, "frame {i}: eight channels");
            if i < 4 {
                continue;
            }
            // Goertzel power of each input's tone on each output channel.
            for (out, samples) in pcm.planar.iter().enumerate() {
                for (input, p) in power[out].iter_mut().enumerate() {
                    let c = 2.0 * (2.0 * std::f64::consts::PI * (300.0 + 200.0 * input as f64) / 48_000.0).cos();
                    let (mut s1, mut s2) = (0.0f64, 0.0f64);
                    for &x in samples {
                        let s0 = f64::from(x) + c * s1 - s2;
                        s2 = s1;
                        s1 = s0;
                    }
                    *p += s1 * s1 + s2 * s2 - c * s1 * s2;
                }
            }
        }
        let loudest: Vec<usize> =
            power.iter().map(|p| (0..8).max_by(|&a, &b| p[a].total_cmp(&p[b])).unwrap()).collect();
        let mut heard: Vec<usize> = loudest.iter().copied().filter(|&input| input != 3).collect();
        heard.sort_unstable();
        heard.dedup();
        assert_eq!(heard, [0, 1, 2, 4, 5, 6, 7], "each input but the LFE on its own channel: {loudest:?}");
    }

    #[test]
    fn parse_codec_round_trip() {
        for (s, c) in [
            ("aac_lc", AudioCodec::AacLc),
            ("he_aac_v1", AudioCodec::HeAacV1),
            ("he_aac_v2", AudioCodec::HeAacV2),
            ("opus", AudioCodec::Opus),
            ("mp2", AudioCodec::Mp2),
            ("ac3", AudioCodec::Ac3),
        ] {
            assert_eq!(AudioCodec::parse(s), Some(c));
            assert_eq!(c.as_str(), s);
        }
        assert!(AudioCodec::parse("flac").is_none());
        assert!(AudioCodec::parse("").is_none());
    }

    #[test]
    fn default_bitrates_are_sane() {
        assert_eq!(AudioCodec::AacLc.default_bitrate_kbps(), 128);
        assert_eq!(AudioCodec::HeAacV1.default_bitrate_kbps(), 64);
        assert_eq!(AudioCodec::HeAacV2.default_bitrate_kbps(), 32);
        assert_eq!(AudioCodec::Opus.default_bitrate_kbps(), 96);
        assert_eq!(AudioCodec::Mp2.default_bitrate_kbps(), 192);
        assert_eq!(AudioCodec::Ac3.default_bitrate_kbps(), 192);
    }

    #[test]
    fn pack_planar_stereo_zero_silence() {
        let planar = vec![vec![0.0_f32; 4], vec![0.0_f32; 4]];
        let mut out = BytesMut::new();
        pack_planar_to_s32le_interleaved(&planar, 4, &mut out);
        // 4 frames × 2 channels × 4 bytes = 32 bytes of zeros.
        assert_eq!(out.len(), 32);
        assert!(out.iter().all(|&b| b == 0));
    }

    #[test]
    fn pack_planar_stereo_full_scale() {
        // L = +1.0, R = -1.0. Scaling by i32::MAX (which becomes
        // 2147483648.0 once promoted to f32 due to f32 rounding) and then
        // saturating-casting back to i32 gives i32::MAX for +1.0 and
        // i32::MIN for -1.0. That uses the full range and is what
        // ffmpeg's `-f s32le` consumer expects.
        let planar = vec![vec![1.0_f32; 1], vec![-1.0_f32; 1]];
        let mut out = BytesMut::new();
        pack_planar_to_s32le_interleaved(&planar, 1, &mut out);
        assert_eq!(out.len(), 8);
        assert_eq!(&out[0..4], &i32::MAX.to_le_bytes());
        assert_eq!(&out[4..8], &i32::MIN.to_le_bytes());
    }

    #[test]
    fn pack_planar_clips_overflow() {
        // 2.0 must clip to +1.0, not wrap.
        let planar = vec![vec![2.0_f32; 1]];
        let mut out = BytesMut::new();
        pack_planar_to_s32le_interleaved(&planar, 1, &mut out);
        assert_eq!(&out[..], &i32::MAX.to_le_bytes());
    }

    #[test]
    fn ffmpeg_args_aac_lc_contain_essentials() {
        let params = EncoderParams {
            codec: AudioCodec::AacLc,
            sample_rate: 48_000,
            channels: 2,
            target_bitrate_kbps: 128,
            target_sample_rate: 48_000,
            target_channels: 2,
            opus_vbr_mode: None,
            opus_fec: false,
            opus_dtx: false,
            opus_frame_duration_ms: None,
        };
        let args = build_ffmpeg_args(&params);
        let joined = args.join(" ");
        assert!(joined.contains("-f s32le"));
        assert!(joined.contains("-ar 48000"));
        assert!(joined.contains("-ac 2"));
        assert!(joined.contains("-i pipe:0"));
        assert!(joined.contains("-c:a aac"));
        assert!(joined.contains("-profile:a aac_low"));
        assert!(joined.contains("-b:a 128k"));
        assert!(joined.contains("-f adts"));
        assert!(joined.ends_with("pipe:1"));
    }

    #[test]
    fn ffmpeg_args_opus_force_48k() {
        let params = EncoderParams {
            codec: AudioCodec::Opus,
            sample_rate: 44_100,
            channels: 2,
            target_bitrate_kbps: 96,
            target_sample_rate: 44_100, // ignored — Opus forces 48 kHz
            target_channels: 2,
            opus_vbr_mode: None,
            opus_fec: false,
            opus_dtx: false,
            opus_frame_duration_ms: None,
        };
        let args = build_ffmpeg_args(&params);
        let joined = args.join(" ");
        assert!(joined.contains("-c:a libopus"));
        assert!(joined.contains("-b:a 96k"));
        assert!(joined.contains("-frame_duration 20"));
        // Output sample rate must be forced to 48 kHz on the wire.
        assert!(joined.contains("-ar 48000 -ac 2 -f ogg"));
    }

    #[test]
    fn ffmpeg_args_he_aac_v1_v2_use_libfdk() {
        // HE-AAC v1/v2 must request the libfdk_aac encoder, not the
        // native `aac` encoder which hard-rejects the aac_he profile.
        for (codec, profile) in [
            (AudioCodec::HeAacV1, "aac_he"),
            (AudioCodec::HeAacV2, "aac_he_v2"),
        ] {
            let params = EncoderParams {
                codec,
                sample_rate: 48_000,
                channels: 2,
                target_bitrate_kbps: 64,
                target_sample_rate: 48_000,
                target_channels: 2,
                opus_vbr_mode: None,
                opus_fec: false,
                opus_dtx: false,
                opus_frame_duration_ms: None,
            };
            let args = build_ffmpeg_args(&params);
            let joined = args.join(" ");
            assert!(joined.contains("-c:a libfdk_aac"), "args = {joined}");
            assert!(joined.contains(&format!("-profile:a {profile}")));
            assert!(joined.contains("-f adts"));
        }
    }

    #[test]
    fn adts_framer_extracts_synthetic_frames() {
        // Build a minimal valid ADTS header for a 16-byte frame
        // (header=7, body=9). frame_length=16.
        // ADTS header layout (no CRC):
        //   syncword(12) | id(1) | layer(2) | protection_absent(1)
        //   profile(2) | sampling_frequency_index(4) | private_bit(1)
        //   channel_configuration(3) | original_copy(1) | home(1)
        //   copyright_id_bit(1) | copyright_id_start(1) | frame_length(13)
        //   buffer_fullness(11) | number_of_raw_data_blocks(2)
        let frame_len: u16 = 16;
        let mut hdr = [0u8; 7];
        hdr[0] = 0xFF;
        hdr[1] = 0xF1; // sync(top12)+id=0+layer=00+protection_absent=1
        hdr[2] = 0x4C; // profile=AAC-LC(01) | sr_idx=0011 | private=0 | ch_cfg=0 (high bit)
        // ch_cfg(3) finishes in byte3 high bits. We want ch_cfg=2:
        // ch_cfg=010, original=0, home=0, copyright_id_bit=0, copyright_id_start=0,
        // then frame_length(13) = 16 = 0b0000000010000.
        // Byte3: ch_cfg(3 lsb) | original(1) | home(1) | cb(1) | cs(1) | fl[12] (1)
        //        = 010 0 0 0 0 0 = 0x40
        hdr[3] = 0x40 | (((frame_len >> 11) & 0x03) as u8);
        // Byte4 = fl[11..3] (8 bits)
        hdr[4] = ((frame_len >> 3) & 0xFF) as u8;
        // Byte5 = fl[2..0] in top 3 bits, then buffer_fullness top 5
        hdr[5] = (((frame_len & 0x07) << 5) as u8) | 0x1F;
        // Byte6 = buffer_fullness bottom 6 bits + nrdb(2)
        hdr[6] = 0xFC;

        let mut frame_a = hdr.to_vec();
        frame_a.extend_from_slice(&[0xAA; 9]);
        let mut frame_b = hdr.to_vec();
        frame_b.extend_from_slice(&[0xBB; 9]);

        let mut framer = FramerState::new(AudioCodec::AacLc, 48_000);
        let mut combined = Vec::new();
        combined.extend_from_slice(&frame_a);
        combined.extend_from_slice(&frame_b);

        let frames = framer.feed(&combined);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].data.len(), 16);
        assert_eq!(frames[1].data.len(), 16);
        // PTS should advance by 1024 samples worth of 90 kHz ticks.
        // 1024 * 90000 / 48000 = 1920.
        assert_eq!(frames[0].pts, 0);
        assert_eq!(frames[1].pts, 1920);
    }

    #[test]
    fn adts_framer_handles_partial_writes() {
        // Same frame as above, but feed it byte-by-byte.
        let frame_len: u16 = 16;
        let mut hdr = [0u8; 7];
        hdr[0] = 0xFF;
        hdr[1] = 0xF1;
        hdr[2] = 0x4C;
        hdr[3] = 0x40 | (((frame_len >> 11) & 0x03) as u8);
        hdr[4] = ((frame_len >> 3) & 0xFF) as u8;
        hdr[5] = (((frame_len & 0x07) << 5) as u8) | 0x1F;
        hdr[6] = 0xFC;
        let mut frame = hdr.to_vec();
        frame.extend_from_slice(&[0xCC; 9]);

        let mut framer = FramerState::new(AudioCodec::AacLc, 48_000);
        let mut all_frames = Vec::new();
        for byte in &frame {
            all_frames.extend(framer.feed(&[*byte]));
        }
        assert_eq!(all_frames.len(), 1);
        assert_eq!(all_frames[0].data.len(), 16);
    }

    #[test]
    fn adts_framer_resyncs_on_garbage() {
        // Garbage prefix + valid frame. The framer should skip the garbage
        // and recover the frame.
        let frame_len: u16 = 16;
        let mut hdr = [0u8; 7];
        hdr[0] = 0xFF;
        hdr[1] = 0xF1;
        hdr[2] = 0x4C;
        hdr[3] = 0x40 | (((frame_len >> 11) & 0x03) as u8);
        hdr[4] = ((frame_len >> 3) & 0xFF) as u8;
        hdr[5] = (((frame_len & 0x07) << 5) as u8) | 0x1F;
        hdr[6] = 0xFC;
        let mut payload = vec![0x00, 0x11, 0x22, 0x33, 0x44]; // garbage
        payload.extend_from_slice(&hdr);
        payload.extend_from_slice(&[0xDD; 9]);

        let mut framer = FramerState::new(AudioCodec::AacLc, 48_000);
        let frames = framer.feed(&payload);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data.len(), 16);
    }

    #[test]
    fn mp2_bitrate_table_known_values() {
        // MPEG-1 Layer II, bitrate idx 1 = 32 kbps
        assert_eq!(mp2_bitrate_kbps(0b11, 1), 32);
        // MPEG-1 Layer II, bitrate idx 14 = 384 kbps
        assert_eq!(mp2_bitrate_kbps(0b11, 14), 384);
        // Invalid bitrate (15) returns 0
        assert_eq!(mp2_bitrate_kbps(0b11, 15), 0);
        // Free format (0) returns 0
        assert_eq!(mp2_bitrate_kbps(0b11, 0), 0);
    }

    #[test]
    fn mp2_sample_rate_table_known_values() {
        assert_eq!(mp2_sample_rate_hz(0b11, 0), 44_100); // MPEG-1
        assert_eq!(mp2_sample_rate_hz(0b11, 1), 48_000);
        assert_eq!(mp2_sample_rate_hz(0b11, 2), 32_000);
        assert_eq!(mp2_sample_rate_hz(0b10, 1), 24_000); // MPEG-2
        assert_eq!(mp2_sample_rate_hz(0b11, 3), 0); // reserved
    }

    #[test]
    fn ac3_frame_size_table_known_values() {
        // 192 kbps @ 48 kHz: 384 16-bit words = 768 bytes.
        // frmsizecod 20 / 2 = row 10 (192 kbps), fscod 0 (48 kHz)
        assert_eq!(ac3_frame_size_words(0, 20), 384);
        // 192 kbps @ 44.1 kHz: 417 words = 834 bytes
        assert_eq!(ac3_frame_size_words(1, 20), 417);
        // 192 kbps @ 32 kHz: 576 words = 1152 bytes
        assert_eq!(ac3_frame_size_words(2, 20), 576);
        // Invalid frmsizecod
        assert_eq!(ac3_frame_size_words(0, 100), 0);
        // Reserved fscod
        assert_eq!(ac3_frame_size_words(3, 20), 0);
    }

    #[test]
    fn compute_backoff_caps_at_max() {
        assert_eq!(compute_backoff(1), Duration::from_secs(2));
        assert_eq!(compute_backoff(2), Duration::from_secs(4));
        assert_eq!(compute_backoff(3), Duration::from_secs(8));
        assert_eq!(compute_backoff(4), Duration::from_secs(16));
        assert_eq!(compute_backoff(5), Duration::from_secs(30)); // capped
        assert_eq!(compute_backoff(99), Duration::from_secs(30));
    }

    #[test]
    fn check_ffmpeg_available_doesnt_panic() {
        // We don't assert the result — depends on the host machine.
        let _ = check_ffmpeg_available();
    }

    /// Bare-metal sanity test: spawn ffmpeg directly via tokio, feed it
    /// raw PCM, and verify ADTS frames come out of stdout. This bypasses
    /// the AudioEncoder framework entirely so we can isolate tokio/pipe
    /// issues from bilbycast wiring issues.
    #[tokio::test]
    async fn raw_ffmpeg_pipe_produces_adts_bytes() {
        if !check_ffmpeg_available() {
            eprintln!("SKIPPED: ffmpeg not on PATH");
            return;
        }

        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(std::io::stderr)
            .with_test_writer()
            .try_init();

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut child = tokio::process::Command::new("ffmpeg")
            .args([
                "-hide_banner", "-nostats", "-loglevel", "error",
                "-f", "s32le", "-ar", "48000", "-ac", "2", "-i", "pipe:0",
                "-c:a", "aac", "-profile:a", "aac_low", "-b:a", "64k",
                "-ar", "48000", "-ac", "2",
                "-f", "adts", "-flush_packets", "1", "pipe:1",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("ffmpeg must spawn");

        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();

        // Drain stderr in the background.
        let stderr_handle = tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            let mut all = Vec::new();
            while let Ok(n) = stderr.read(&mut buf).await {
                if n == 0 { break; }
                all.extend_from_slice(&buf[..n]);
            }
            all
        });

        // Reader: pull bytes from stdout for up to 5 s.
        let reader_handle = tokio::spawn(async move {
            let mut bytes = Vec::new();
            let mut buf = [0u8; 8192];
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                tokio::select! {
                    r = stdout.read(&mut buf) => {
                        match r {
                            Ok(0) => break,
                            Ok(n) => bytes.extend_from_slice(&buf[..n]),
                            Err(_) => break,
                        }
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                        if !bytes.is_empty() { break; }
                    }
                }
                if bytes.len() >= 64 {
                    // Got at least one ADTS frame's worth — done.
                    break;
                }
            }
            bytes
        });

        // Writer: up to 1 second of stereo s32 PCM (a 1kHz tone), paced
        // at real time so ffmpeg's encoder sees a normal data rate.
        //
        // Once the reader has collected enough ADTS bytes (64+) it
        // breaks out early and stops draining ffmpeg's stdout. With
        // stdout backpressured, ffmpeg eventually exits — at which
        // point writes to stdin return `BrokenPipe`. That's a **normal
        // end condition** for this test (we've already proven ADTS
        // comes out); treat any write error as a graceful stop rather
        // than a panic.
        for i in 0..50 {
            let mut chunk = Vec::with_capacity(1024 * 2 * 4);
            for n in 0..1024 {
                let t = (i * 1024 + n) as f32 / 48_000.0;
                let v = (0.5 * (2.0 * std::f32::consts::PI * 1000.0 * t).sin() * i32::MAX as f32) as i32;
                chunk.extend_from_slice(&v.to_le_bytes());
                chunk.extend_from_slice(&v.to_le_bytes());
            }
            if stdin.write_all(&chunk).await.is_err() {
                break;
            }
            if stdin.flush().await.is_err() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // Drop stdin so ffmpeg can flush its encoder buffer and exit. The
        // reader will see the flushed bytes plus EOF.
        drop(stdin);

        let bytes = reader_handle.await.unwrap();
        eprintln!("got {} bytes from ffmpeg stdout", bytes.len());
        if bytes.len() < 7 {
            let _ = child.wait().await;
            let stderr_bytes = stderr_handle.await.unwrap();
            eprintln!("ffmpeg stderr:\n{}", String::from_utf8_lossy(&stderr_bytes));
            panic!("ffmpeg produced no ADTS bytes within 5 s of receiving 1 s of PCM");
        }

        // Verify the first bytes are ADTS sync (0xFF 0xFx).
        assert_eq!(bytes[0], 0xFF, "first byte not 0xFF: {:#x}", bytes[0]);
        assert_eq!(bytes[1] & 0xF0, 0xF0, "second byte not 0xFx: {:#x}", bytes[1]);

        // Cleanup.
        let _ = child.wait().await;
        let _ = stderr_handle.await;
    }

    /// End-to-end integration test that proves the AudioEncoder pipeline
    /// actually produces encoded ADTS frames when fed PCM. This test was
    /// added to catch the Bug #7 regression: the supervisor was logged as
    /// "started" but no encoded frames ever made it through to drain().
    /// The bug turned out to be a wiring issue elsewhere; this test guards
    /// against future regressions of the encoder data path itself.
    #[tokio::test]
    async fn encoder_produces_aac_frames_from_pcm_input() {
        // Pipe tracing logs to stderr so test diagnostics are visible.
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(std::io::stderr)
            .with_test_writer()
            .try_init();

        if !check_ffmpeg_available() {
            eprintln!("SKIPPED: ffmpeg not on PATH");
            return;
        }

        let params = EncoderParams {
            codec: AudioCodec::AacLc,
            sample_rate: 48_000,
            channels: 2,
            target_bitrate_kbps: 64,
            target_sample_rate: 48_000,
            target_channels: 2,
            opus_vbr_mode: None,
            opus_fec: false,
            opus_dtx: false,
            opus_frame_duration_ms: None,
        };
        let cancel = CancellationToken::new();
        let stats = Arc::new(OutputStatsAccumulator::new(
            "test-output".into(),
            "test output".into(),
            "rtmp".into(),
        ));

        let mut encoder = AudioEncoder::spawn(
            params, cancel.clone(), "test-flow".into(), "test-output".into(),
            stats, None,
        ).expect("encoder must spawn");

        // Push PCM at near-real-time pace (one 1024-frame chunk every 21 ms,
        // matching the 48 kHz frame rate). After each submit, drain any
        // available encoded frames; succeed as soon as we see one.
        let frames_per_chunk = 1024usize;
        let chunks_target = 500; // ~10.7 s of audio at most
        let mut got_drained: Option<Vec<EncodedFrame>> = None;
        for i in 0..chunks_target {
            let mut planar: Vec<Vec<f32>> = vec![vec![0.0; frames_per_chunk]; 2];
            for ch in 0..2 {
                for n in 0..frames_per_chunk {
                    let t = (i * frames_per_chunk + n) as f32 / 48_000.0;
                    planar[ch][n] =
                        0.5 * (2.0 * std::f32::consts::PI * 1000.0 * t).sin();
                }
            }
            encoder.submit_planar(&planar, (i * frames_per_chunk * 90_000 / 48_000) as u64);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let drained = encoder.drain();
            if !drained.is_empty() {
                got_drained = Some(drained);
                break;
            }
        }

        let drained = got_drained.expect(
            "AudioEncoder did not produce any encoded ADTS frames within 10 s of \
             real-time PCM input — check ffmpeg encoder buffering / flush settings",
        );

        let first = &drained[0];
        assert!(
            first.data.len() >= 7,
            "ADTS frame too short: {} bytes",
            first.data.len()
        );
        assert_eq!(
            first.data[0], 0xFF,
            "ADTS sync word byte 0 wrong: {:#x}",
            first.data[0]
        );
        assert_eq!(
            first.data[1] & 0xF0,
            0xF0,
            "ADTS sync word byte 1 wrong: {:#x}",
            first.data[1]
        );
        eprintln!("got {} ADTS frames", drained.len());
        cancel.cancel();
    }

    #[test]
    fn spawn_without_ffmpeg_returns_clean_error() {
        // Even if ffmpeg IS available, this test exercises the validation
        // path: passing channels=0 should error before spawning.
        let params = EncoderParams {
            codec: AudioCodec::AacLc,
            sample_rate: 48_000,
            channels: 0,
            target_bitrate_kbps: 128,
            target_sample_rate: 48_000,
            target_channels: 2,
            opus_vbr_mode: None,
            opus_fec: false,
            opus_dtx: false,
            opus_frame_duration_ms: None,
        };
        let cancel = CancellationToken::new();
        let stats = Arc::new(OutputStatsAccumulator::new(
            "test-output".into(),
            "test output".into(),
            "rtmp".into(),
        ));
        let err = AudioEncoder::spawn(
            params, cancel, "test-flow".into(), "test-output".into(), stats, None,
        ).unwrap_err();
        match err {
            AudioEncoderError::InvalidPcmFormat { .. } => {}
            other => panic!("expected InvalidPcmFormat, got {other:?}"),
        }
    }

    /// Test the in-process fdk-aac encoder path. Submits silence frames
    /// and verifies encoded ADTS output is produced.
    #[cfg(feature = "fdk-aac")]
    #[test]
    fn in_process_fdk_aac_encodes_silence() {
        let params = EncoderParams {
            codec: AudioCodec::AacLc,
            sample_rate: 48_000,
            channels: 2,
            target_bitrate_kbps: 128,
            target_sample_rate: 48_000,
            target_channels: 2,
            opus_vbr_mode: None,
            opus_fec: false,
            opus_dtx: false,
            opus_frame_duration_ms: None,
        };
        let cancel = CancellationToken::new();
        let stats = Arc::new(OutputStatsAccumulator::new(
            "test-output".into(),
            "test output".into(),
            "rtmp".into(),
        ));
        let mut enc = AudioEncoder::spawn(
            params, cancel, "test-flow".into(), "test-output".into(), stats, None,
        )
        .expect("in-process fdk-aac encoder should open");

        // Verify it chose the in-process backend
        assert!(
            matches!(&enc.backend, EncoderBackend::InProcess { .. }),
            "should use in-process backend for AAC-LC with fdk-aac feature"
        );

        // Submit several frames of silence (1024 samples per frame, matching AAC-LC)
        let silence = vec![vec![0.0f32; 1024]; 2];
        for _ in 0..5 {
            assert!(enc.submit_planar(&silence, 0));
        }

        // Drain encoded frames
        let frames = enc.drain();
        assert!(
            !frames.is_empty(),
            "should have produced encoded frames from silence"
        );

        // Verify ADTS sync word on first frame
        let first = &frames[0];
        assert!(first.data.len() >= 7, "encoded frame too small for ADTS");
        assert_eq!(first.data[0], 0xFF, "ADTS sync byte 0");
        assert_eq!(first.data[1] & 0xF0, 0xF0, "ADTS sync byte 1");
    }

    /// The output timeline is exact at any rate, and a re-anchor restarts
    /// it where the caller says.
    ///
    /// Stamping each frame one truncated step after the last dropped 0.8 of
    /// a tick on every 44.1 kHz frame — 1.37 s an hour, a slow drift the
    /// picture never shares. From an anchor plus a running sample count the
    /// error is bounded below one tick for the life of the anchor.
    #[cfg(feature = "fdk-aac")]
    #[test]
    fn in_process_timeline_does_not_accumulate_truncation() {
        let params = EncoderParams {
            codec: AudioCodec::AacLc,
            sample_rate: 44_100,
            channels: 2,
            target_bitrate_kbps: 128,
            target_sample_rate: 44_100,
            target_channels: 2,
            opus_vbr_mode: None,
            opus_fec: false,
            opus_dtx: false,
            opus_frame_duration_ms: None,
        };
        let cancel = CancellationToken::new();
        let stats = Arc::new(OutputStatsAccumulator::new(
            "test-output".into(),
            "test output".into(),
            "cmaf".into(),
        ));
        let mut enc = AudioEncoder::spawn(
            params, cancel, "test-flow".into(), "test-output".into(), stats, None,
        )
        .expect("in-process fdk-aac encoder should open");
        let silence = vec![vec![0.0f32; 1024]; 2];
        // Ten minutes at 44.1 kHz.
        let n = 25_840u64;
        for _ in 0..n {
            assert!(enc.submit_planar(&silence, 1_000_000));
        }
        let frames = enc.drain();
        assert!(frames.len() >= n as usize - 4, "{} frames", frames.len());
        let first = frames[0].pts;
        let last = frames[frames.len() - 1].pts;
        let k = (frames.len() - 1) as u128;
        let exact = first as u128 + k * 1024 * 90_000 / 44_100;
        assert!(
            (last as i128 - exact as i128).abs() <= 1,
            "after {k} frames the stamp is {last}, exact is {exact}: {} ticks adrift",
            last as i128 - exact as i128
        );
        // Per-frame truncation would have been 0.8 tick a frame behind.
        assert!(exact - last as u128 <= 1, "the old drift would read {}", k * 8 / 10);

        // A re-anchor runs the old timeline out on it, then lands the next
        // frame where the caller says, less the codec delay (the first frame
        // of the zeros it left there dropped), and counts from there.
        enc.reanchor_pts();
        let flushed = enc.drain();
        let next = (first as u128 + (k + 1) * 1024 * 90_000 / 44_100) as u64;
        assert_eq!(flushed.first().map(|f| f.pts), Some(next), "continuing the old timeline");
        for _ in 0..8 {
            assert!(enc.submit_planar(&silence, 50_000_000));
        }
        let after = enc.drain();
        assert!(!after.is_empty());
        let delay = match &enc.backend {
            EncoderBackend::InProcess { encoder, .. } => encoder.codec_delay_samples() as u64,
            _ => unreachable!(),
        };
        assert_eq!(after[0].pts, 50_000_000 - delay * 90_000 / 44_100 + 1024 * 90_000 / 44_100);
    }

    /// The libavcodec backend (WebRTC Opus, RTMP / CMAF MP2 / AC-3) anchors
    /// at the submitted PTS minus the encoder's `initial_padding`, as the fdk
    /// backend does with its delay: libavcodec's output presents input
    /// sample `n` at output sample `n + initial_padding`, so stamping from
    /// the raw input PTS presented MP2 10.0 ms, AC-3 5.3 ms and Opus 6.5 ms
    /// late.
    #[cfg(feature = "media-codecs")]
    #[test]
    fn in_process_libav_anchors_at_pts_minus_initial_padding() {
        for (codec, padding) in [(AudioCodec::Mp2, 481u64), (AudioCodec::Ac3, 256), (AudioCodec::Opus, 312)] {
            let params = EncoderParams {
                codec,
                sample_rate: 48_000,
                channels: 2,
                target_bitrate_kbps: 128,
                target_sample_rate: 48_000,
                target_channels: 2,
                opus_vbr_mode: None,
                opus_fec: false,
                opus_dtx: false,
                opus_frame_duration_ms: None,
            };
            let stats = Arc::new(OutputStatsAccumulator::new(
                "test-output".into(),
                "test output".into(),
                "cmaf".into(),
            ));
            let mut enc = AudioEncoder::spawn(
                params, CancellationToken::new(), "test-flow".into(), "test-output".into(), stats, None,
            )
            .expect("in-process libavcodec encoder should open");
            assert!(matches!(&enc.backend, EncoderBackend::InProcessLibav { .. }), "{codec:?}");
            let silence = vec![vec![0.0f32; 960]; 2];
            for _ in 0..12 {
                assert!(enc.submit_planar(&silence, 1_000_000));
            }
            let frames = enc.drain();
            assert!(!frames.is_empty(), "{codec:?}");
            assert_eq!(frames[0].pts, 1_000_000 - padding * 90_000 / 48_000, "{codec:?}");
        }
    }

    /// Test that HE-AAC v1 uses the in-process path when fdk-aac is enabled.
    #[cfg(feature = "fdk-aac")]
    #[test]
    fn in_process_he_aac_v1_encodes() {
        let params = EncoderParams {
            codec: AudioCodec::HeAacV1,
            sample_rate: 44_100,
            channels: 2,
            target_bitrate_kbps: 64,
            target_sample_rate: 44_100,
            target_channels: 2,
            opus_vbr_mode: None,
            opus_fec: false,
            opus_dtx: false,
            opus_frame_duration_ms: None,
        };
        let cancel = CancellationToken::new();
        let stats = Arc::new(OutputStatsAccumulator::new(
            "test-output".into(),
            "test output".into(),
            "rtmp".into(),
        ));
        let mut enc = AudioEncoder::spawn(
            params, cancel, "test-flow".into(), "test-output".into(), stats, None,
        )
        .expect("HE-AAC v1 in-process encoder should open");

        assert!(matches!(&enc.backend, EncoderBackend::InProcess { .. }));

        // HE-AAC v1 frame_size is 2048 (SBR doubles), so we need to submit
        // at least 2 × 1024-sample blocks before a frame is produced.
        let silence = vec![vec![0.0f32; 1024]; 2];
        for _ in 0..10 {
            enc.submit_planar(&silence, 0);
        }

        let frames = enc.drain();
        assert!(
            !frames.is_empty(),
            "HE-AAC v1 should produce encoded frames after accumulating enough samples"
        );
    }

    /// Where a burst the encoder was fed at input sample `at` (input clock
    /// `in_rate`, first submit stamped `P0`) is presented after a decode, as
    /// an error in output samples. Each decoded sample is timed from its own
    /// frame's stamp.
    #[cfg(all(feature = "fdk-aac", feature = "media-codecs"))]
    fn burst_error_samples(enc: &mut AudioEncoder, in_rate: u32, upstream: Option<(usize, u32)>) -> f64 {
        const P0: u64 = 900_000;
        let burst = |rate: u32| -> Vec<f32> {
            let n = (rate / 100) as usize;
            (0..n)
                .map(|k| {
                    let w = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * k as f32 / (n - 1) as f32).cos();
                    0.5 * w * (2.0 * std::f32::consts::PI * 1000.0 * k as f32 / rate as f32).sin()
                })
                .collect()
        };
        if let Some((frames, rate)) = upstream {
            enc.set_upstream_delay(frames, rate);
        }
        let at = in_rate as usize + 333;
        let mut pcm = vec![0.0f32; in_rate as usize * 3];
        let b = burst(in_rate);
        pcm[at..at + b.len()].copy_from_slice(&b);
        let mut submitted = 0u64;
        let mut frames = Vec::new();
        for chunk in pcm.chunks(1000) {
            let pts = P0 + submitted * 90_000 / in_rate as u64;
            assert!(enc.submit_planar(&[chunk.to_vec(), chunk.to_vec()], pts));
            submitted += chunk.len() as u64;
            frames.extend(enc.drain());
        }
        let out_rate = enc.params().target_sample_rate;
        let mut times = Vec::new();
        let mut decoded = Vec::new();
        match enc.params().codec {
            AudioCodec::AacLc => {
                let mut d = aac_audio::AacDecoder::open_adts().unwrap();
                for f in &frames {
                    let p = d.decode_frame(&f.data).unwrap().planar[0].clone();
                    times.extend((0..p.len()).map(|i| f.pts as f64 + i as f64 * 90_000.0 / out_rate as f64));
                    decoded.extend(p);
                }
            }
            codec => {
                let c = match codec {
                    AudioCodec::Mp2 => video_codec::AudioDecoderCodec::Mp2,
                    _ => video_codec::AudioDecoderCodec::Ac3,
                };
                let mut d = video_engine::AudioDecoder::open(c).unwrap();
                for f in &frames {
                    d.send_packet(&f.data, 0).unwrap();
                    while let Ok(o) = d.receive_frame() {
                        let p = o.planar[0].clone();
                        times.extend((0..p.len()).map(|i| f.pts as f64 + i as f64 * 90_000.0 / out_rate as f64));
                        decoded.extend(p);
                    }
                }
            }
        }
        let expected = P0 as f64 + at as f64 * 90_000.0 / in_rate as f64;
        let b = burst(out_rate);
        let best = (0..decoded.len() - b.len())
            .max_by(|&x, &y| {
                let s = |k: usize| -> f32 { b.iter().zip(&decoded[k..]).map(|(p, q)| p * q).sum() };
                s(x).total_cmp(&s(y))
            })
            .unwrap();
        (times[best] - expected) * out_rate as f64 / 90_000.0
    }

    #[cfg(all(feature = "fdk-aac", feature = "media-codecs"))]
    fn resampling_encoder(codec: AudioCodec, in_rate: u32, out_rate: u32) -> AudioEncoder {
        let params = EncoderParams {
            codec,
            sample_rate: in_rate,
            channels: 2,
            target_bitrate_kbps: 192,
            target_sample_rate: out_rate,
            target_channels: 2,
            opus_vbr_mode: None,
            opus_fec: false,
            opus_dtx: false,
            opus_frame_duration_ms: None,
        };
        let stats = Arc::new(OutputStatsAccumulator::new("t".into(), "t".into(), "cmaf".into()));
        AudioEncoder::spawn(params, CancellationToken::new(), "f".into(), "o".into(), stats, None).unwrap()
    }

    /// The encoder's own resampler (input at another rate than the target)
    /// delays the content by its filter's length — 32 frames and more,
    /// 0.7 ms — which the stamps now take off with the codec's priming.
    /// Before, a 44.1 kHz source re-encoded at 48 kHz presented that much
    /// late.
    #[cfg(all(feature = "fdk-aac", feature = "media-codecs"))]
    #[test]
    fn the_encoder_resampler_delay_is_taken_off_the_stamps() {
        for codec in [AudioCodec::AacLc, AudioCodec::Mp2, AudioCodec::Ac3] {
            for (in_rate, out_rate) in [(44_100, 48_000), (48_000, 44_100), (48_000, 32_000)] {
                let mut enc = resampling_encoder(codec, in_rate, out_rate);
                let e = burst_error_samples(&mut enc, in_rate, None);
                assert!(e.abs() <= 2.0, "{codec:?} {in_rate} -> {out_rate}: {e:.1} samples off");
            }
        }
    }

    /// A stage that gains its resampler after the encoder was built (a
    /// silent fallback's, pinned to 48 kHz, meeting a 44.1 kHz source on its
    /// first real frame) has that delay declared on the submit that goes
    /// through it — it used to be declared once, as 0, when the encoder was
    /// built, and stayed on every stamp.
    #[cfg(all(feature = "fdk-aac", feature = "media-codecs"))]
    #[test]
    fn a_stage_built_after_the_encoder_declares_its_delay() {
        let mut enc = resampling_encoder(AudioCodec::AacLc, 48_000, 48_000);
        let mut stage = crate::engine::audio_transcode::EncoderStage::new(None, None, None);
        stage.pin_output(48_000, 2);
        assert_eq!(enc.upstream_delay_90k, 0);
        let pcm = vec![vec![0.1f32; 1_000]; 2];
        assert!(enc.submit_through(&mut stage, &pcm, 44_100, 900_000).unwrap());
        assert!(stage.delay() > 0, "the stage resamples");
        assert_eq!(enc.upstream_delay_90k, stage.delay() as u64 * 90_000 / 48_000);
    }

    /// A stage in front of the encoder (`set_upstream_delay`) is taken off
    /// too: a burst fed 128 frames late by it is presented on time.
    #[cfg(all(feature = "fdk-aac", feature = "media-codecs"))]
    #[test]
    fn an_upstream_delay_is_taken_off_the_stamps() {
        let mut enc = resampling_encoder(AudioCodec::AacLc, 48_000, 48_000);
        let e = burst_error_samples(&mut enc, 48_000, Some((128, 48_000)));
        // The burst went in on time; declaring 128 frames of upstream delay
        // presents it 128 early.
        assert!((e + 128.0).abs() <= 2.0, "{e:.1}");
    }

    /// A 10 ms Hann-windowed tone burst at `rate`, of frequency `hz`.
    #[cfg(all(feature = "fdk-aac", feature = "media-codecs"))]
    fn tone_burst(rate: u32, hz: f32) -> Vec<f32> {
        let n = (rate / 100) as usize;
        (0..n)
            .map(|k| {
                let w = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * k as f32 / (n - 1) as f32).cos();
                0.5 * w * (2.0 * std::f32::consts::PI * hz * k as f32 / rate as f32).sin()
            })
            .collect()
    }

    /// Decode `frames` with a reference decoder: every decoded sample of
    /// channel 0, each timed from its own frame's stamp at `rate`.
    #[cfg(all(feature = "fdk-aac", feature = "media-codecs"))]
    fn decode_timed(codec: AudioCodec, frames: &[EncodedFrame], rate: u32) -> (Vec<f64>, Vec<f32>) {
        let mut times = Vec::new();
        let mut pcm = Vec::new();
        let mut put = |pts: u64, p: &[f32]| {
            times.extend((0..p.len()).map(|i| pts as f64 + i as f64 * 90_000.0 / rate as f64));
            pcm.extend_from_slice(p);
        };
        match codec {
            AudioCodec::AacLc => {
                let mut d = aac_audio::AacDecoder::open_adts().unwrap();
                for f in frames {
                    put(f.pts, &d.decode_frame(&f.data).unwrap().planar[0]);
                }
            }
            codec => {
                let c = match codec {
                    AudioCodec::Mp2 => video_codec::AudioDecoderCodec::Mp2,
                    _ => video_codec::AudioDecoderCodec::Ac3,
                };
                let mut d = video_engine::AudioDecoder::open(c).unwrap();
                for f in frames {
                    d.send_packet(&f.data, 0).unwrap();
                    while let Ok(o) = d.receive_frame() {
                        put(f.pts, &o.planar[0]);
                    }
                }
            }
        }
        (times, pcm)
    }

    /// Where `burst` is presented in a decoded, timed stream, searched within
    /// 50 ms of `expected`, as an error in samples at `rate`.
    #[cfg(all(feature = "fdk-aac", feature = "media-codecs"))]
    fn burst_error_near(times: &[f64], pcm: &[f32], burst: &[f32], expected: f64, rate: u32) -> f64 {
        let radius = 50.0 * 90.0;
        let best = (0..pcm.len().saturating_sub(burst.len()))
            .filter(|&k| (times[k] - expected).abs() <= radius)
            .max_by(|&x, &y| {
                let s = |k: usize| -> f32 { burst.iter().zip(&pcm[k..]).map(|(p, q)| p * q).sum() };
                s(x).total_cmp(&s(y))
            });
        match best {
            Some(k) => (times[k] - expected) * rate as f64 / 90_000.0,
            None => f64::INFINITY,
        }
    }

    /// One seam: an old programme at `P0` whose last samples carry two
    /// bursts — one in what the codec's delay line holds at the seam, one in
    /// the accumulator's partial frame — then a 320 ms jump in the source
    /// PTS (a `media_player` loop whose audio ends before its picture),
    /// re-anchored on as `EncoderInputClock::place` says, and a new
    /// programme with a third burst, each burst a tone of its own. Returns each burst's error
    /// in output samples, and the stamps.
    #[cfg(all(feature = "fdk-aac", feature = "media-codecs"))]
    fn seam_errors(
        enc: &mut AudioEncoder,
        mut stage: Option<&mut crate::engine::audio_transcode::EncoderStage>,
        in_rate: u32,
    ) -> ([f64; 3], Vec<u64>) {
        const P0: u64 = 900_000;
        const GAP: u64 = 320 * 90;
        let out_rate = enc.params().target_sample_rate;
        let frame = match &enc.backend {
            EncoderBackend::InProcess { encoder, .. } => encoder.frame_size() as usize,
            EncoderBackend::InProcessLibav { encoder, .. } => encoder.frame_size(),
            EncoderBackend::Ffmpeg { .. } => unreachable!(),
        };
        // The old programme ends a sample short of a whole frame: the
        // accumulator holds the most it can at the seam.
        let old_len = (2 * in_rate as usize / frame + 1) * frame - 1;
        // A tone of its own for each burst, so none is found for another.
        let tones = [1_000.0, 2_000.0, 3_000.0];
        let len = tone_burst(in_rate, tones[0]).len();
        // Not right at the end: fdk places a burst ending on the last sample
        // before digital silence 24 samples early at 44.1 -> 48 kHz, seam or
        // none.
        let at = [old_len - len - 1_500, old_len - len - 50];
        let mut old = vec![0.0f32; old_len];
        for (&a, &hz) in at.iter().zip(&tones) {
            old[a..a + len].copy_from_slice(&tone_burst(in_rate, hz));
        }
        let new_burst = tone_burst(in_rate, tones[2]);
        let new_at = 333usize;
        let mut new = vec![0.0f32; in_rate as usize];
        new[new_at..new_at + new_burst.len()].copy_from_slice(&new_burst);
        let p1 = P0 + old_len as u64 * 90_000 / in_rate as u64 + GAP;

        let submit = |enc: &mut AudioEncoder,
                      stage: &mut Option<&mut crate::engine::audio_transcode::EncoderStage>,
                      pcm: &[f32],
                      base: u64| {
            let mut fed = 0u64;
            for chunk in pcm.chunks(1_000) {
                let pts = base + fed * 90_000 / in_rate as u64;
                let planar = [chunk.to_vec(), chunk.to_vec()];
                match stage.as_deref_mut() {
                    Some(st) => assert!(enc.submit_through(st, &planar, in_rate, pts).unwrap()),
                    None => assert!(enc.submit_planar(&planar, pts)),
                }
                fed += chunk.len() as u64;
            }
        };
        let mut frames = Vec::new();
        submit(enc, &mut stage, &old, P0);
        frames.extend(enc.drain());
        match stage.as_deref_mut() {
            Some(st) => enc.reanchor_through(st),
            None => enc.reanchor_pts(),
        }
        submit(enc, &mut stage, &new, p1);
        frames.extend(enc.drain());

        let (times, pcm) = decode_timed(enc.params().codec, &frames, out_rate);
        let src = |base: u64, j: usize| base as f64 + j as f64 * 90_000.0 / in_rate as f64;
        let found = |k: usize, expected: f64| {
            burst_error_near(&times, &pcm, &tone_burst(out_rate, tones[k]), expected, out_rate)
        };
        let errors = [found(0, src(P0, at[0])), found(1, src(P0, at[1])), found(2, src(p1, new_at))];
        (errors, frames.iter().map(|f| f.pts).collect())
    }

    /// At a re-anchor the old programme's last samples — those the codec's
    /// delay line holds (fdk AAC-LC 2048, libavcodec its `initial_padding`)
    /// and the accumulator's partial frame, and with a resampler in front
    /// what it has queued — go out under the old anchor, each frame stamped
    /// by the content it carries, and the new programme lands on its own
    /// PTS. The delay line used to come out first under the new anchor,
    /// presented late by the whole jump (+320 ms at each loop of a file
    /// whose audio ends 320 ms before its picture, on RTMP, CMAF and HLS),
    /// and the partial frame and the resampler's queue were dropped.
    #[cfg(all(feature = "fdk-aac", feature = "media-codecs"))]
    #[test]
    fn a_reanchor_keeps_the_old_programmes_last_samples_on_its_timeline() {
        for (codec, in_rate, out_rate) in [
            (AudioCodec::AacLc, 48_000, 48_000),
            (AudioCodec::AacLc, 44_100, 48_000),
            (AudioCodec::Mp2, 48_000, 48_000),
            (AudioCodec::Ac3, 48_000, 48_000),
            (AudioCodec::Ac3, 44_100, 48_000),
        ] {
            let mut enc = resampling_encoder(codec, in_rate, out_rate);
            let (errors, stamps) = seam_errors(&mut enc, None, in_rate);
            for (which, e) in ["in the delay line", "in the partial frame", "after the seam"].iter().zip(errors) {
                assert!(e.abs() <= 2.0, "{codec:?} {in_rate} -> {out_rate}: the burst {which} is {e:.1} samples off");
            }
            assert!(stamps.windows(2).all(|w| w[1] > w[0]), "{codec:?}: the stamps never step back");
        }
    }

    /// The same through a rate stage in front of the encoder (RTMP, HLS):
    /// `reanchor_through` runs the stage's queue and delay line out under
    /// the old anchor too, and restarts it, so the delay the new anchor
    /// takes off is what the stage holds.
    #[cfg(all(feature = "fdk-aac", feature = "media-codecs"))]
    #[test]
    fn a_reanchor_through_a_rate_stage_keeps_what_the_stage_held_on_the_old_timeline() {
        for codec in [AudioCodec::AacLc, AudioCodec::Mp2] {
            let mut enc = resampling_encoder(codec, 48_000, 48_000);
            let mut stage = crate::engine::audio_transcode::EncoderStage::new(None, Some(48_000), None);
            let (errors, stamps) = seam_errors(&mut enc, Some(&mut stage), 44_100);
            for (which, e) in ["in the delay line", "in the partial frame", "after the seam"].iter().zip(errors) {
                assert!(e.abs() <= 2.0, "{codec:?}: the burst {which} is {e:.1} samples off");
            }
            assert!(stamps.windows(2).all(|w| w[1] > w[0]), "{codec:?}: the stamps never step back");
        }
    }

    /// A re-anchor's flush leaves zeros in the codec's delay line: of the
    /// frames that carry nothing else, all but the last are dropped, so an
    /// AAC-LC re-anchor's first frame is one frame before the new PTS.
    #[cfg(all(feature = "fdk-aac", feature = "media-codecs"))]
    #[test]
    fn after_a_reanchor_only_the_last_frame_of_flush_zeros_goes_out() {
        let mut enc = resampling_encoder(AudioCodec::AacLc, 48_000, 48_000);
        let pcm = vec![vec![0.1f32; 1_000]; 2];
        for k in 0..20u64 {
            assert!(enc.submit_planar(&pcm, 900_000 + k * 1_875));
        }
        let before = enc.drain();
        enc.reanchor_pts();
        let flushed = enc.drain();
        // 20 000 samples in, 19 frames out: the 544 in the accumulator and
        // the 2048 in the delay line take three more, on the old timeline.
        assert_eq!((before.len(), flushed.len()), (19, 3));
        assert_eq!(flushed[0].pts, before[18].pts + 1_920);
        assert!(flushed.windows(2).all(|w| w[1].pts - w[0].pts == 1_920));
        for _ in 0..4 {
            assert!(enc.submit_planar(&pcm, 50_000_000));
        }
        let after = enc.drain();
        assert_eq!(after[0].pts, 50_000_000 - 1_920, "one frame before the new PTS");
        assert!(after.windows(2).all(|w| w[1].pts - w[0].pts == 1_920));
    }
}

