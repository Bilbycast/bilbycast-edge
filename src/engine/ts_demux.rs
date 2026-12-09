// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! MPEG-TS demuxer for WebRTC output.
//!
//! Extracts H.264 NAL units and Opus audio frames from an MPEG-TS stream
//! carried in `RtpPacket` broadcast channel messages. Uses PAT/PMT parsing
//! from `ts_parse.rs` to discover elementary stream PIDs.

use std::collections::HashMap;

use crate::engine::ts_parse::*;

/// Stream type constants from ISO/IEC 13818-1.
const STREAM_TYPE_MPEG1_VIDEO: u8 = 0x01;
const STREAM_TYPE_MPEG2_VIDEO: u8 = 0x02;
const STREAM_TYPE_H264: u8 = 0x1B;
const STREAM_TYPE_H265: u8 = 0x24;
const STREAM_TYPE_PRIVATE: u8 = 0x06;
const STREAM_TYPE_AAC_ADTS: u8 = 0x0F;
/// MPEG-TS `stream_type` for AAC carried over LATM/LOAS — the framing
/// every Australian / Asian DVB-T AAC service uses (e.g. Seven AU
/// program 1334) and a common HE-AAC contribution carriage. Each PES
/// is a sequence of LOAS audio-sync-stream frames: 11-bit sync `0x2B7`
/// + 13-bit length + LATM `AudioMuxElement`. Decoded via libavcodec's
/// `AAC_LATM` codec (see `bilbycast-ffmpeg-video-rs`); fdk-aac stays on
/// ADTS.
const STREAM_TYPE_AAC_LATM: u8 = 0x11;

/// Audio codec carried on `stream_type = 0x06` (PES private data),
/// disambiguated by a DVB / Opus / AC-4 descriptor in the PMT ES-info loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrivateAudioKind {
    /// DVB AC-3 — ETSI TS 101 154 § 5.3, descriptor tag `0x6A`.
    Ac3,
    /// DVB E-AC-3 — ETSI TS 101 154 § 5.3, descriptor tag `0x7A`.
    Eac3,
    /// Opus — registration descriptor `0x05` with `Opus` identifier.
    Opus,
    /// LATM/LOAS AAC — DVB AAC descriptor (tag `0x7C`) on a private
    /// stream. Routed as effective `stream_type = 0x11` so the LATM
    /// PES + decoder paths handle it.
    AacLatm,
    /// Dolby AC-4 — ETSI TS 101 154 § 5.7 / ATSC A/342-2, descriptor
    /// tag `0xAC` (also signalled via registration descriptor `0x05`
    /// with `AC-4` identifier). Always carried on `stream_type = 0x06`;
    /// no ATSC private stream-type is assigned. Detect-and-passthrough
    /// only — bilbycast cannot decode or encode AC-4 (no open-source
    /// codec exists; FFmpeg ships only an AC-4 raw demuxer/parser).
    Ac4,
}

/// Synthetic MPEG-TS stream-type marker we attach to AC-4 PIDs so the
/// downstream pipeline (PES routing, assembler keying, libavcodec
/// selection) has a single non-`0x06` value to dispatch on. ISO/IEC
/// 13818-1 leaves `0xAC` unassigned, and we deliberately reuse the
/// AC-4 descriptor tag value to make tracing self-documenting.
pub const SYNTHETIC_STREAM_TYPE_AC4: u8 = 0xAC;

/// The codec an audio track the demuxer routes as `stream_type` carries
/// (the effective type [`TsDemuxer::audio_track`] reports), for logs and
/// operator-facing events.
pub fn audio_codec_name(stream_type: u8) -> &'static str {
    match stream_type {
        STREAM_TYPE_AAC_ADTS => "AAC",
        STREAM_TYPE_AAC_LATM => "AAC-LATM",
        STREAM_TYPE_PRIVATE => "Opus",
        0x03 | 0x04 => "MP2",
        0x80 | 0x81 | 0xC1 => "AC-3",
        0x87 | 0xC2 => "E-AC-3",
        SYNTHETIC_STREAM_TYPE_AC4 => "AC-4",
        _ => "unknown",
    }
}

/// Extracted media frame from the TS demuxer.
pub enum DemuxedFrame {
    /// Stream discontinuity signal — the demuxer detected that the upstream
    /// source changed (today: PMT `version_number` advanced, which is what
    /// `TsContinuityFixer::on_switch` guarantees on every operator switch via
    /// its monotonic counter, or the PAT moved the program to another PMT
    /// PID). Consumers that own decoder state (the local-display output)
    /// should flush their decoders and reset PTS / clock anchors so the new
    /// stream starts cleanly without waiting for the next natural IDR to
    /// time out a stale reference-frame queue. The RTMP output restarts its
    /// passthrough parameter-set table on it, and its FLV timeline
    /// (`output_rtmp::FlvTimeline`) deliberately ignores it, judging the
    /// timestamps themselves. The CMAF output waits for the new source's
    /// first random-access point. The WebRTC TS demuxer can ignore this
    /// variant; its downstream encoder pipelines re-anchor on the next IDR
    /// independently.
    ///
    /// **It is a clean cut** (edge#212). Every frame before it is the old
    /// source's and every frame after it the new one's: emitted exactly
    /// where the PSI that signalled it was, once per discontinuity. An
    /// access unit the old source had in flight there comes out *before* it
    /// when it is provably whole — its PES ran to its `PES_packet_length`,
    /// or its last packet ended in adaptation-field stuffing, which is how a
    /// muxer pads a PES's last packet — and is dropped otherwise, never
    /// completed with the new source's bytes. The new source's packets
    /// continuing a PES it began before the cut are dropped until its first
    /// PES start (PUSI) on that PID. A PES that exactly fills its last
    /// packet cannot be told from a cut one and is dropped too: at most one
    /// of the old source's pictures. Before, the old source's last access
    /// unit came out after this frame, completed by the new source's first
    /// PES: on a feed cut at a packet boundary rather than an access-unit
    /// one (a datagram source, a media player's packet bundles), one
    /// picture made of both sources.
    ///
    /// A PMT version change the source makes itself, with no switch (an
    /// encoder adding an audio track or an SCTE-35 PID), cannot be told
    /// from one and is cut the same way: what was in flight on each PID
    /// then, usually a picture and an audio frame of the one source, is
    /// lost to every consumer, where the demuxer used to carry on across
    /// it. The WebRTC output, which ignores this variant, decodes with
    /// artefacts until the next IDR when that picture was a reference. A
    /// PAT or PMT announcing the table the source will apply next
    /// (`current_next_indicator` 0) is no change and is ignored; the change
    /// is the source applying it.
    Discontinuity,
    /// Complete SCTE-35 `splice_info_section` from a PMT stream_type 0x86 PID.
    // The section bytes are read only by the SDI VANC SCTE-35 injection path
    // (`engine::output_sdi`, `#[cfg(feature = "sdi-decklink")]`); every other
    // consumer matches `Scte35(_)`. The variant is always constructed, so keep
    // the payload and silence the unused-field lint when SDI is compiled out.
    #[cfg_attr(not(feature = "sdi-decklink"), allow(dead_code))]
    Scte35(Vec<u8>),
    /// Complete H.264 access unit (one or more NALUs in Annex B format).
    H264 {
        /// NAL units with 0x00000001 start codes stripped.
        /// Each entry is a single NALU (header byte + body).
        nalus: Vec<Vec<u8>>,
        /// Presentation timestamp in 90 kHz clock ticks — 0 when the PES
        /// carried none (see `pts_known`).
        pts: u64,
        /// Whether this is a keyframe (contains IDR NALU).
        is_keyframe: bool,
        /// Whether the PES carried a PTS. MPEG-TS needs one only every
        /// 700 ms, and some encoders stamp only their I pictures: a
        /// decoder fed `pts` for such an AU hands its picture back stamped
        /// 0, which is neither the picture's time nor a frame to measure a
        /// rate on.
        pts_known: bool,
        /// Decode timestamp (90 kHz), when the PES carried one apart from
        /// its PTS (`PTS_DTS_flags` = 3). `None` means the DTS equals the
        /// PTS — MPEG-TS leaves it out then, which is every picture of a
        /// stream without B-frames and every B-picture of one with them —
        /// or that the PES carried no timestamp at all. Only a consumer that
        /// writes decode order needs it (CMAF and RTMP passthrough; the replay
        /// export's no-encoder fallback would, but does not read it yet); one
        /// that decodes does not, since the decoder reorders by PTS.
        dts: Option<u64>,
    },
    /// Complete H.265 / HEVC access unit (one or more NALUs in Annex B format).
    H265 {
        /// NAL units with 0x00000001 start codes stripped.
        nalus: Vec<Vec<u8>>,
        /// Presentation timestamp in 90 kHz clock ticks — 0 when the PES
        /// carried none (see `pts_known`).
        pts: u64,
        /// Whether this is a keyframe: any IRAP — BLA (16-18), IDR_W_RADL,
        /// IDR_N_LP, or CRA_NUT.
        is_keyframe: bool,
        /// Whether the PES carried a PTS (see `H264::pts_known`).
        pts_known: bool,
        /// Decode timestamp when the PES carried one (see `H264::dts`).
        dts: Option<u64>,
    },
    /// Complete MPEG-1 / MPEG-2 video access unit. The bitstream is fed
    /// to the libavcodec `mpeg2video` decoder verbatim — there are no
    /// parameter-set NALUs in this codec; instead each GoP starts with
    /// a `sequence_header` (`0x000001B3`) optionally followed by a
    /// `sequence_extension` (`0x000001B5`) and the first I-picture, and
    /// the decoder picks them off the input bytestream itself.
    Mpeg2 {
        /// Raw elementary stream bytes — the payload after the PES
        /// header, with no further framing.
        es: Vec<u8>,
        /// Presentation timestamp in 90 kHz clock ticks — 0 when the PES
        /// carried none (see `pts_known`).
        pts: u64,
        /// `true` when this AU contains an I-picture
        /// (`picture_coding_type == 1` in the picture header). Drives
        /// thumbnail-anchor and replay-IDR-index selection.
        is_keyframe: bool,
        /// Whether the PES carried a PTS (see `H264::pts_known`).
        pts_known: bool,
    },
    /// Opus audio access unit, payload-bearing. Carries one or more
    /// Opus-in-MPEG-TS packetised frames (per the Opus-in-MPEG-TS spec —
    /// 11-bit `control_header_prefix = 0x3FF` sentinel, followed by
    /// flag-driven optional fields, followed by a self-delimited Opus
    /// frame). Consumers walk the PES payload, strip control headers,
    /// and feed each Opus frame to libopus / libavcodec one at a time.
    Opus {
        /// PES payload bytes (post-PES-header). The ETSI / ISO opus-in-TS
        /// control headers ride in front of each Opus frame inside this
        /// buffer.
        #[cfg(any(all(feature = "display", target_os = "linux"), feature = "webrtc"))]
        data: Vec<u8>,
        /// Presentation timestamp in 90 kHz clock ticks — 0 when the PES
        /// carried none (see `pts_known`).
        #[cfg(any(all(feature = "display", target_os = "linux"), feature = "webrtc"))]
        pts: u64,
        /// Whether the PES carried a PTS. The WebRTC passthrough continues
        /// a PES without one from where the previous one's packets ended
        /// rather than stamping it 0.
        #[cfg(any(all(feature = "display", target_os = "linux"), feature = "webrtc"))]
        #[cfg_attr(not(feature = "webrtc"), allow(dead_code))]
        pts_known: bool,
    },
    /// One AAC access unit (raw, ADTS header stripped), emitted as soon as
    /// it is complete — cut across PES boundaries, so an AU that straddles
    /// two PES is one frame like any other.
    Aac {
        /// Raw AAC frame data (without ADTS header).
        data: Vec<u8>,
        /// Presentation timestamp in 90 kHz clock ticks: its PES's PTS when
        /// it is the first AU that commences in that PES, else where the
        /// samples before it end.
        pts: u64,
        /// The stream's configuration as of this frame: its own ADTS
        /// header's, with the PCE the stream last carried for channel
        /// configuration 0 — what [`TsDemuxer::cached_aac_specific_config`]
        /// said when it was cut, `None` while such a stream's layout is
        /// pending. Read from the demuxer after a whole chunk was demuxed,
        /// the cache had already moved to the newest frame's, so the frames
        /// of the old configuration in the chunk of a change (a feed switch)
        /// were sent, or decoded, under the new one.
        config: Option<crate::engine::aac_config::AacConfig>,
    },
    /// Non-AAC compressed audio frame (MP2 / AC-3 / E-AC-3 / AC-4) —
    /// payload is the elementary stream the FFmpeg audio decoder consumes
    /// (concatenated frames pre-PES). Only emitted when the audio PID's
    /// stream type is one we recognise. Consumers that don't handle the
    /// reported codec should ignore the variant — AC-4 in particular has
    /// no decoder available and is surfaced solely for passthrough,
    /// labelling, and per-PID stats.
    OtherAudio {
        /// MPEG-TS stream_type from the PMT (0x03/0x04 = MP2,
        /// 0x80/0x81/0xC1 = AC-3, 0x87/0xC2 = E-AC-3,
        /// 0xAC = AC-4 [synthetic — see [`SYNTHETIC_STREAM_TYPE_AC4`]]).
        stream_type: u8,
        /// The whole access units that commenced in one PES —
        /// concatenated, an AU that straddles into the next PES included,
        /// never a fragment (MP2 / AC-3 / E-AC-3 / LATM, cut by the shared
        /// `audio_au` cutter). AC-4 is the whole PES payload. The receiver
        /// splits on codec sync words (0x0B 0x77 for AC-3 / E-AC-3,
        /// MPEG-1 sync for MP2, LOAS sync for LATM).
        data: Vec<u8>,
        /// Presentation timestamp in 90 kHz clock ticks: that PES's PTS.
        pts: u64,
    },
}

/// Verdict of [`sniff_annexb_codec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SniffedVideoCodec {
    H264,
    Hevc,
}

/// Best-effort H.264-vs-HEVC discrimination from one access unit's
/// Annex-B NAL units, independent of the PMT `stream_type` byte.
///
/// The demuxer labels access units purely from the PMT, so a PMT that
/// lies (assembly config typo, external encoder fault, source codec
/// change without a PMT update) feeds wrong-codec NALs to downstream
/// decoders, which fail silently. This sniffer gives consumers an
/// independent opinion so they can raise an event and recover.
///
/// Scoring uses NAL-header shapes that are valid in one codec and
/// invalid (or spec-reserved) in the other:
/// - H.264 (1-byte header `f(1) | nal_ref_idc(2) | type(5)`): SPS (7),
///   PPS (8) and IDR (5) must carry `nal_ref_idc != 0`; the equivalent
///   byte values land on reserved HEVC types (50–52).
/// - HEVC (2-byte header `f(1) | type(6) | layer(6) | tid+1(3)`):
///   VPS/SPS/PPS/AUD (32–35) and IRAP slices (16–21) with a valid
///   `nuh_temporal_id_plus1 != 0` and `layer_id == 0`; their first
///   bytes decode as H.264 types that either violate `nal_ref_idc`
///   constraints (e.g. SEI with ref_idc set) or are rare partitions.
///
/// Returns `None` when the AU carries no decisive NALU (pure
/// inter-frame AUs without parameter sets often don't) — callers
/// accumulate over multiple AUs.
pub fn sniff_annexb_codec(nalus: &[Vec<u8>]) -> Option<SniffedVideoCodec> {
    let mut h264: u32 = 0;
    let mut hevc: u32 = 0;
    for nalu in nalus {
        if nalu.len() < 2 {
            continue;
        }
        let b0 = nalu[0];
        if b0 & 0x80 != 0 {
            continue; // forbidden_zero_bit set — corrupt either way
        }
        let h264_type = b0 & 0x1F;
        let h264_ref_idc = (b0 >> 5) & 0x03;
        let hevc_type = (b0 >> 1) & 0x3F;
        let hevc_layer_id = ((b0 & 0x01) << 5) | (nalu[1] >> 3);
        let hevc_tid_ok = nalu[1] & 0x07 != 0;

        if matches!(h264_type, 5 | 7 | 8) && h264_ref_idc != 0 {
            h264 += 2;
        }
        if hevc_tid_ok && hevc_layer_id == 0 {
            if matches!(hevc_type, 32..=35) {
                hevc += 2;
            } else if matches!(hevc_type, 16..=21) {
                hevc += 1;
            }
        }
    }
    // Unanimous evidence decides outright; otherwise require a strong
    // majority. The majority arm matters because one decisive HEVC NAL
    // aliases an H.264-voting byte: IDR_N_LP (type 20, layer 0) is
    // first-byte 0x28 = H.264 PPS with nal_ref_idc=1 — so an AUD-less
    // closed-GOP HEVC IRAP AU ([VPS, SPS, PPS, IDR_N_LP] = hevc 7,
    // h264 2) would never reach a unanimous verdict and a lying PMT
    // over that bitstream class would stay undetected forever.
    if h264 >= 2 && hevc == 0 {
        Some(SniffedVideoCodec::H264)
    } else if hevc >= 2 && h264 == 0 {
        Some(SniffedVideoCodec::Hevc)
    } else if h264 >= 4 && h264 >= 3 * hevc {
        Some(SniffedVideoCodec::H264)
    } else if hevc >= 4 && hevc >= 3 * h264 {
        Some(SniffedVideoCodec::Hevc)
    } else {
        None
    }
}

/// Access-unit framing of the selected audio PID, for the formats the
/// shared cutter frames (ADTS, LATM / LOAS, MPEG-1 audio, AC-3 / E-AC-3).
///
/// The audio PES are not parsed one by one: an AU that straddles two PES
/// (legal whenever `data_alignment_indicator` is 0, and done by some
/// broadcast muxers — Sky Sports Arena three times a loop) was lost, and
/// with it, the next PES then opening on its tail, every AU of the next PES
/// (the ADTS walk stopped at the first byte that was not a sync word). The
/// TS audio replacer's cutter (`engine::audio_au`) rebuilds the stream and
/// cuts whole AUs across PES boundaries, for every consumer of this
/// demuxer: the display, SDI, CMAF, RTMP, WebRTC, ST 2110-30 and replay
/// export.
struct AudioAuFramer {
    stream_type: u8,
    cutter: crate::engine::audio_au::AuCutter,
    /// `OtherAudio`: the AUs that commenced in the current PES, not yet
    /// emitted, and that PES's presentation time.
    group: Vec<u8>,
    group_pts: u64,
    /// Where the next AU is presented: the last PES PTS, the samples since
    /// it, at `rate` (0 = unknown — LATM does not say in its header).
    anchor: Option<(u64, u64, u32)>,
}

impl AudioAuFramer {
    fn new(stream_type: u8, fmt: crate::engine::audio_au::AuFormat) -> Self {
        Self {
            stream_type,
            cutter: crate::engine::audio_au::AuCutter::new(fmt),
            group: Vec::new(),
            group_pts: 0,
            anchor: None,
        }
    }

    /// Presentation time of `au` — its PES's PTS when it is the first AU
    /// that commences there, else where the samples before it end — and
    /// count its samples on. 0 until a PTS has been seen, as a PES without
    /// one always read.
    fn place(&mut self, au: &crate::engine::audio_au::CutAu) -> u64 {
        let h = au.header;
        if au.pes_start
            && let Some(pts) = au.pts
        {
            self.anchor = Some((pts, 0, h.sample_rate));
        }
        let Some((base, samples, rate)) = self.anchor.as_mut() else {
            return 0;
        };
        if *rate != h.sample_rate && h.sample_rate != 0 {
            // A rate change: count on from here at the new rate.
            let at = if *rate == 0 { *base } else { *base + *samples * 90_000 / *rate as u64 };
            *base = at;
            *samples = 0;
            *rate = h.sample_rate;
        }
        let pts = if *rate == 0 { *base } else { *base + *samples * 90_000 / *rate as u64 };
        *samples += h.samples as u64;
        pts & 0x1_FFFF_FFFF
    }

    /// The pending `OtherAudio` group, if any.
    fn take_group(&mut self) -> Option<DemuxedFrame> {
        if self.group.is_empty() {
            return None;
        }
        Some(DemuxedFrame::OtherAudio {
            stream_type: self.stream_type,
            data: std::mem::take(&mut self.group),
            pts: self.group_pts,
        })
    }
}

/// Per-PID PES reassembly state.
struct PesAssembler {
    /// Accumulated PES data.
    buffer: Vec<u8>,
    /// Whether we've seen the start of a PES packet.
    started: bool,
    /// Stream type from PMT.
    stream_type: u8,
    /// The PES in `buffer` is provably whole: it reached its
    /// `PES_packet_length`, or the last packet appended to it ended in
    /// adaptation-field stuffing. What a cut at a discontinuity keeps
    /// ([`TsDemuxer::cut_at_discontinuity`]).
    ends_unit: bool,
}

impl PesAssembler {
    fn new(capacity: usize, stream_type: u8) -> Self {
        Self { buffer: Vec::with_capacity(capacity), started: false, stream_type, ends_unit: false }
    }
}

/// Hard cap on a single PES reassembly buffer for a video elementary stream.
/// A stream that stops emitting a payload-unit-start (PUSI) — malformed or
/// adversarial — would otherwise grow this buffer at line rate until the
/// process is OOM-killed.
///
/// This bounds ONE coded access unit (frame), not throughput: 100s-of-Mbps
/// feeds pass through fine because each frame is flushed on the next PUSI.
/// The cap is sized well above the largest single I-frame of a high-bitrate
/// (~500 Mbps, long-GOP, low-fps) contribution feed (~20–25 MiB worst case),
/// while still fully defeating the unbounded-growth DoS.
const PES_ASSEMBLER_CAP_VIDEO: usize = 64 * 1024 * 1024;

/// Hard cap for non-video (audio / data / subtitle) PES reassembly. These
/// access units are small; the cap only exists to bound the same DoS.
const PES_ASSEMBLER_CAP_OTHER: usize = 1024 * 1024;

/// Cap for a PES buffer given its PMT `stream_type`.
fn pes_assembler_cap(stream_type: u8) -> usize {
    match stream_type {
        // MPEG-1/2 video, MPEG-4 part 2, H.264, HEVC, VVC, AVS2/AVS3, VC-1.
        0x01 | 0x02 | 0x10 | 0x1B | 0x24 | 0x33 | 0x42 | 0xD1 | 0xEA => PES_ASSEMBLER_CAP_VIDEO,
        _ => PES_ASSEMBLER_CAP_OTHER,
    }
}

/// The configuration an ADTS header `(profile, sampling_frequency_index,
/// channel_configuration)` names, with `pce` for channel configuration 0 —
/// `None` for that without one, which no decoder opens.
fn aac_config_of(
    (profile, sr_idx, ch_cfg): (u8, u8, u8),
    pce: Option<&crate::engine::aac_config::ProgramConfig>,
) -> Option<crate::engine::aac_config::AacConfig> {
    use crate::engine::aac_config::AacConfig;
    match pce {
        Some(pce) if ch_cfg == 0 => Some(AacConfig::with_pce(profile, sr_idx, pce.clone())),
        _ => AacConfig::new(profile, sr_idx, ch_cfg),
    }
}

/// MPEG-TS demuxer that extracts elementary stream frames.
pub struct TsDemuxer {
    /// Optional MPEG-TS program_number selector. If `None`, the demuxer
    /// locks onto the program with the lowest program_number found in the
    /// PAT (deterministic default for MPTS inputs). If `Some(N)`, only the
    /// PMT for program N is honoured; other programs are ignored.
    target_program: Option<u16>,
    /// Audio track selector for multi-audio-track programs. If `None`, the
    /// first audio PID in the PMT is used (default). If `Some(N)`, the Nth
    /// audio track (0-based) is selected.
    audio_track_index: Option<u8>,
    /// Audio PID pinned by the consumer (`audio_encode.source_audio_pid`).
    /// When set, selection follows [`Self::with_audio_pid`] in place of
    /// `audio_track_index`.
    audio_pid_pin: Option<u16>,
    /// Which audio tracks, by the stream type [`Self::audio_track`] reports,
    /// the consumer can publish ([`Self::with_audio_pid`]; every track for
    /// the other constructors). Selection without an `audio_track_index`
    /// prefers these, so the consumer is not left on a track it would have
    /// to drop while the program carries one it can publish.
    audio_usable: fn(u8) -> bool,
    /// Which of the `audio_usable` tracks the consumer publishes as it is
    /// configured ([`Self::preferring`]; every track otherwise). Selection
    /// takes the first of these ahead of a track it could publish only with
    /// another block — an RTMP output without `audio_encode` passes AAC
    /// through and drops anything it would have to re-encode.
    audio_preferred: fn(u8) -> bool,
    /// PMT PID we're locked onto (set after the first PAT is parsed).
    selected_pmt_pid: Option<u16>,
    /// Video PID (H.264 or H.265) discovered from the selected PMT.
    video_pid: Option<u16>,
    /// Video stream type.
    video_stream_type: u8,
    /// Audio PID discovered from the selected PMT (after track selection).
    audio_pid: Option<u16>,
    /// SCTE-35 section PID discovered from stream_type 0x86.
    scte35_pid: Option<u16>,
    /// Per-PID PES reassembly.
    pes_assemblers: HashMap<u16, PesAssembler>,
    /// AU framing of the audio PID, for the formats the shared cutter frames
    /// (`None`: its PES go through `pes_assemblers`, as Opus and AC-4 do).
    audio_au: Option<AudioAuFramer>,
    /// Cached SPS NALU for late joiners.
    cached_sps: Option<Vec<u8>>,
    /// Cached PPS NALU for late joiners.
    cached_pps: Option<Vec<u8>>,
    /// Cached HEVC VPS NALU.
    cached_h265_vps: Option<Vec<u8>>,
    /// Cached HEVC SPS NALU (distinct from `cached_sps` to avoid collision
    /// with H.264 when the PMT codec changes mid-flow).
    cached_h265_sps: Option<Vec<u8>>,
    /// Cached HEVC PPS NALU.
    cached_h265_pps: Option<Vec<u8>>,
    /// Cached AAC config: (profile, sample_rate_index, channel_config). Refreshed
    /// from each ADTS header so it always reflects the most recent AAC parameters
    /// and is preserved across PMT codec changes (an export window that crosses
    /// an input switch from AAC → AC-3 still has the AAC config available for
    /// the AAC samples it captured before the switch).
    cached_aac_config: Option<(u8, u8, u8)>,
    /// The program_config_element the AAC stream last opened a frame with,
    /// while its header says channel_configuration 0 — the layout a raw-AAC
    /// writer's AudioSpecificConfig must carry
    /// ([`Self::cached_aac_specific_config`]). Not every frame carries it
    /// (ISDB-T 1seg: about one in twelve), so it is kept from frame to frame;
    /// cleared when the configuration changes.
    cached_aac_pce: Option<crate::engine::aac_config::ProgramConfig>,
    /// The `channel_config_code` the PMT signals for the selected audio
    /// track when it is Opus (`ts_parse::opus_channel_config_code`), `None`
    /// when that track is not Opus or its PMT entry carries no Opus
    /// extension descriptor. Refreshed on every PMT, so a switch to a 5.1
    /// Opus source on the same PID is seen.
    opus_channel_config: Option<u8>,
    /// Last PMT `version_number` (5 bits) seen for the locked program. A change
    /// trips `pending_discontinuity`, which surfaces a single
    /// [`DemuxedFrame::Discontinuity`] right after the PMT's packet.
    /// `TsContinuityFixer::on_switch` advances this value monotonically on every
    /// operator switch, so this is a reliable "input switched" signal.
    pmt_version: Option<u8>,
    /// Set when a stream discontinuity has been observed (a PMT version
    /// change, or the program moved to another PMT PID) and a
    /// [`DemuxedFrame::Discontinuity`] is owed, right after the packet that
    /// signalled it. Cleared after that emission.
    pending_discontinuity: bool,
    /// The old source's whole access units the cut at that discontinuity
    /// kept ([`Self::cut_at_discontinuity`]), emitted just before it.
    switch_frames: Vec<DemuxedFrame>,
    /// Cross-packet section reassembly for the PAT. Without this, a PAT
    /// or PMT spanning more than one TS packet (real broadcast MPTS
    /// muxes — e.g. a 214-byte PMT with HEVC + AC-4 + 3× E-AC-3 +
    /// subtitle descriptor loops) silently truncated at 188 bytes and
    /// the demuxer never discovered the audio PIDs.
    pat_section: crate::engine::ts_parse::SectionAssembler,
    /// Cross-packet section reassembly for the selected PMT.
    pmt_section: crate::engine::ts_parse::SectionAssembler,
    /// program_number of the locked program (PMT sections are matched on
    /// it; a PMT PID may be shared by several programs).
    selected_program: Option<u16>,
    /// True when the PAT maps more than one program to the selected PMT
    /// PID. Only then must a PMT's program_number match exactly; on an
    /// unshared PID the first PMT is accepted as before (a mux whose PMT
    /// program_number disagrees with its PAT keeps working).
    selected_pmt_pid_shared: bool,
    scte35_section: crate::engine::ts_parse::SectionAssembler,
}

impl TsDemuxer {
    /// Create a new demuxer.
    ///
    /// `target_program` selects the MPEG-TS program to extract elementary
    /// streams from:
    /// - `None` — lock onto the lowest program_number in the PAT (deterministic
    ///   default; behaves identically for single-program TS).
    /// - `Some(N)` — extract only program N. If N is not present in the PAT,
    ///   no frames are produced until N appears.
    pub fn new(target_program: Option<u16>) -> Self {
        Self {
            target_program,
            audio_track_index: None,
            audio_pid_pin: None,
            audio_usable: |_| true,
            audio_preferred: |_| true,
            selected_pmt_pid: None,
            video_pid: None,
            video_stream_type: 0,
            audio_pid: None,
            scte35_pid: None,
            pes_assemblers: HashMap::new(),
            audio_au: None,
            cached_sps: None,
            cached_pps: None,
            cached_h265_vps: None,
            cached_h265_sps: None,
            cached_h265_pps: None,
            cached_aac_config: None,
            cached_aac_pce: None,
            opus_channel_config: None,
            pmt_version: None,
            pending_discontinuity: false,
            switch_frames: Vec::new(),
            pat_section: crate::engine::ts_parse::SectionAssembler::new(),
            pmt_section: crate::engine::ts_parse::SectionAssembler::new(),
            selected_program: None,
            selected_pmt_pid_shared: false,
            scte35_section: crate::engine::ts_parse::SectionAssembler::new(),
        }
    }

    /// Create a new demuxer with audio track selection.
    ///
    /// `audio_track_index` selects which audio track to extract when the
    /// PMT contains multiple audio elementary streams:
    /// - `None` — use the first audio track found (default).
    /// - `Some(0)` — first audio track, `Some(1)` — second, etc.
    ///
    /// If the requested track index exceeds the number of audio tracks in
    /// the PMT, the first audio track is used as a fallback.
    pub fn with_audio_track(target_program: Option<u16>, audio_track_index: Option<u8>) -> Self {
        Self {
            target_program,
            audio_track_index,
            audio_pid_pin: None,
            audio_usable: |_| true,
            audio_preferred: |_| true,
            selected_pmt_pid: None,
            video_pid: None,
            video_stream_type: 0,
            audio_pid: None,
            scte35_pid: None,
            pes_assemblers: HashMap::new(),
            audio_au: None,
            cached_sps: None,
            cached_pps: None,
            cached_h265_vps: None,
            cached_h265_sps: None,
            cached_h265_pps: None,
            cached_aac_config: None,
            cached_aac_pce: None,
            opus_channel_config: None,
            pmt_version: None,
            pending_discontinuity: false,
            switch_frames: Vec::new(),
            pat_section: crate::engine::ts_parse::SectionAssembler::new(),
            pmt_section: crate::engine::ts_parse::SectionAssembler::new(),
            selected_program: None,
            selected_pmt_pid_shared: false,
            scte35_section: crate::engine::ts_parse::SectionAssembler::new(),
        }
    }

    /// Create a new demuxer whose audio is pinned to one elementary PID —
    /// what an output with `audio_encode.source_audio_pid` builds. `usable`
    /// says which audio stream types (as [`Self::audio_track`] reports them)
    /// the output can publish.
    ///
    /// - `None` — the first audio track `usable` accepts, and the first
    ///   audio track when it accepts none (where [`Self::new`] takes the
    ///   first audio track whatever its codec). That is the replacers'
    ///   unpinned rule — `ts_audio_replace::select_audio_es` locks only onto
    ///   audio it can decode — so an MPTS whose first audio track is AC-4
    ///   publishes the E-AC-3 behind it rather than silence.
    /// - `Some(pid)` — the track on `pid` when the program's PMT carries it
    ///   as audio `usable` accepts. Otherwise (the PID is missing, is not
    ///   audio, or is a codec the output cannot publish) the track `None`
    ///   would take. That is how `select_audio_es` treats a pin, so an
    ///   output never trades a track it could publish for one it cannot.
    ///   The consumer compares [`Self::audio_track`] with its pin to tell
    ///   the operator (`audio_source_pid_not_found`). A later PMT that
    ///   carries the pin moves back onto it.
    pub fn with_audio_pid(
        target_program: Option<u16>,
        audio_pid: Option<u16>,
        usable: fn(u8) -> bool,
    ) -> Self {
        Self {
            audio_pid_pin: audio_pid,
            audio_usable: usable,
            ..Self::new(target_program)
        }
    }

    /// Prefer, among the audio tracks the consumer can publish, those
    /// `preferred` accepts — what it publishes as configured — when it
    /// takes a track other than its pin: an RTMP output without
    /// `audio_encode` on an AC-3 + AAC program takes the AAC it passes
    /// through, not the AC-3 it would drop with `codec_needs_encode`. With
    /// none of them in the program, the first track it can publish (so that
    /// Warning names the block to add), then the first of all.
    pub fn preferring(self, preferred: fn(u8) -> bool) -> Self {
        Self { audio_preferred: preferred, ..self }
    }

    /// Get the cached SPS NALU (for SDP or late-joiner keyframe injection).
    pub fn cached_sps(&self) -> Option<&[u8]> {
        self.cached_sps.as_deref()
    }

    /// Get the cached PPS NALU.
    pub fn cached_pps(&self) -> Option<&[u8]> {
        self.cached_pps.as_deref()
    }

    /// Get the cached HEVC VPS NALU.
    pub fn cached_h265_vps(&self) -> Option<&[u8]> {
        self.cached_h265_vps.as_deref()
    }

    /// Get the cached HEVC SPS NALU.
    pub fn cached_h265_sps(&self) -> Option<&[u8]> {
        self.cached_h265_sps.as_deref()
    }

    /// Get the cached HEVC PPS NALU.
    pub fn cached_h265_pps(&self) -> Option<&[u8]> {
        self.cached_h265_pps.as_deref()
    }

    /// Source video stream_type as seen in the PMT (0x1B = H.264, 0x24 = HEVC, 0 = unknown).
    #[allow(dead_code)]
    pub fn video_stream_type(&self) -> u8 {
        self.video_stream_type
    }

    /// Video PID currently locked from the selected program's PMT.
    /// `None` until the first PMT carrying a video ES is parsed.
    /// Used by the local-display output to surface the active video PID
    /// on the confidence overlay for broadcast-pro monitoring.
    #[allow(dead_code)]
    pub fn video_pid(&self) -> Option<u16> {
        self.video_pid
    }

    /// Audio PID currently locked from the selected program's PMT
    /// (post-`audio_track_index` selection). `None` until the first PMT
    /// carrying audio ES (or before track selection lands on an audio
    /// stream) is parsed. Same display-overlay use case as
    /// [`Self::video_pid`].
    #[allow(dead_code)]
    pub fn audio_pid(&self) -> Option<u16> {
        self.audio_pid
    }

    /// The audio track the demuxer is on: its PID and the stream type it is
    /// routed as — the PMT's, or for a `0x06` private stream the one its
    /// descriptor resolves to (`0x81` AC-3, `0x87` E-AC-3, `0x11` LATM,
    /// [`SYNTHETIC_STREAM_TYPE_AC4`]; Opus stays `0x06`). `None` until a PMT
    /// carrying audio has been read.
    pub fn audio_track(&self) -> Option<(u16, u8)> {
        let pid = self.audio_pid?;
        Some((pid, self.pes_assemblers.get(&pid)?.stream_type))
    }

    /// Active program number, if the demuxer was constructed with one.
    /// Returns `None` when defaulting to the lowest program in the PAT.
    #[allow(dead_code)]
    pub fn target_program(&self) -> Option<u16> {
        self.target_program
    }

    /// Get the cached AAC config: (profile, sample_rate_index, channel_config).
    /// Parsed from the first ADTS header encountered.
    pub fn cached_aac_config(&self) -> Option<(u8, u8, u8)> {
        self.cached_aac_config
    }

    /// `Some(sampling-frequency index)` while the AAC stream signals its
    /// layout in a program_config_element (channel_configuration 0) and no
    /// frame has carried one yet — what a writer holding its header back
    /// measures the wait by; `None` otherwise.
    pub fn aac_layout_pending(&self) -> Option<u8> {
        match self.cached_aac_config {
            Some((_, sr_idx, 0)) if self.cached_aac_pce.is_none() => Some(sr_idx),
            _ => None,
        }
    }

    /// The cached AAC configuration as a raw-AAC writer (FLV, MP4) or a raw
    /// decoder needs it: the ADTS header's alone, or — for
    /// channel_configuration 0 — with the program_config_element the stream
    /// last carried. `None` before any AAC, and for channel_configuration 0
    /// until a frame has opened with its PCE: a header without it is one no
    /// decoder opens.
    pub fn cached_aac_specific_config(&self) -> Option<crate::engine::aac_config::AacConfig> {
        aac_config_of(self.cached_aac_config?, self.cached_aac_pce.as_ref())
    }

    /// The Opus `channel_config_code` the PMT signals for the selected
    /// audio track — `None` when it is not Opus or signals none (see
    /// `opus_channel_config`).
    #[cfg(feature = "webrtc")]
    pub fn opus_channel_config(&self) -> Option<u8> {
        self.opus_channel_config
    }

    /// Whether the selected audio track is Opus (`stream_type` 0x06 with the
    /// `Opus` registration descriptor) — the one audio a WebRTC output can
    /// pass through without an `audio_encode`.
    #[cfg(feature = "webrtc")]
    pub fn audio_is_opus(&self) -> bool {
        self.audio_pid
            .and_then(|pid| self.pes_assemblers.get(&pid))
            .is_some_and(|a| a.stream_type == STREAM_TYPE_PRIVATE)
    }

    /// Whether the selected program's PMT has been read. Until it has,
    /// [`Self::audio_is_opus`] cannot know what the audio is: its `false`
    /// then means "not known yet", not "not Opus".
    #[cfg(feature = "webrtc")]
    pub fn pmt_seen(&self) -> bool {
        self.pmt_version.is_some()
    }

    /// Follow the stream's PAT and selected PMT, and nothing else: what
    /// [`Self::audio_is_opus`] and [`Self::opus_channel_config`] read, kept
    /// current at the cost of a PID check per TS packet. No elementary stream
    /// is reassembled and no frame produced.
    #[cfg(feature = "webrtc")]
    pub fn observe_psi(&mut self, ts_data: &[u8]) {
        for pkt in ts_data.chunks_exact(TS_PACKET_SIZE) {
            let pid = ts_pid(pkt);
            if pkt[0] == TS_SYNC_BYTE && (pid == PAT_PID || Some(pid) == self.selected_pmt_pid) {
                self.process_ts_packet(pkt);
            }
        }
    }

    /// Process TS payload bytes (from an RtpPacket, after RTP header stripping).
    /// Returns any completed frames, in stream order.
    ///
    /// A stream discontinuity (PMT `version_number` change — what
    /// `TsContinuityFixer::on_switch` produces on every operator switch — or
    /// the program moving to another PMT PID) is emitted as exactly one
    /// [`DemuxedFrame::Discontinuity`] where the packet that signalled it
    /// was: after every frame of the packets before it and the old source's
    /// whole access units the cut kept, before any frame of the packets
    /// after it, so consumers flush decoder state between the two sources.
    pub fn demux(&mut self, ts_data: &[u8]) -> Vec<DemuxedFrame> {
        let mut frames = Vec::new();
        let mut offset = 0;

        while offset + TS_PACKET_SIZE <= ts_data.len() {
            let pkt = &ts_data[offset..offset + TS_PACKET_SIZE];
            if pkt[0] == TS_SYNC_BYTE {
                let mut new_frames = self.process_ts_packet(pkt);
                if self.pending_discontinuity {
                    frames.append(&mut self.switch_frames);
                    frames.push(DemuxedFrame::Discontinuity);
                    self.pending_discontinuity = false;
                }
                frames.append(&mut new_frames);
            }
            offset += TS_PACKET_SIZE;
        }

        frames
    }

    /// Extract a TS packet's PSI payload slice (after the adaptation
    /// field, pointer_field still included — `SectionAssembler::feed`
    /// honours it), or `None` when the packet carries no payload.
    fn psi_payload(pkt: &[u8]) -> Option<&[u8]> {
        if !ts_has_payload(pkt) {
            return None;
        }
        let offset = if ts_has_adaptation(pkt) {
            5 + pkt[4] as usize
        } else {
            4
        };
        if offset >= TS_PACKET_SIZE {
            return None;
        }
        Some(&pkt[offset..])
    }

    fn process_ts_packet(&mut self, pkt: &[u8]) -> Vec<DemuxedFrame> {
        let pid = ts_pid(pkt);

        // PAT — pick the program we want to lock onto. Sections are
        // reassembled across TS packets so muxes whose PAT / PMT exceed
        // one packet (big DTT / cable line-ups) still parse. A PAT with
        // `current_next_indicator` 0, the one the source will apply next,
        // is passed over as the PMT is below: read as the PAT, one naming
        // another PMT PID for the program re-pointed the demuxer there,
        // cutting what each PID had in flight and emitting a Discontinuity,
        // and back at the next PAT in force — at every repetition.
        if pid == PAT_PID {
            let Some(payload) = Self::psi_payload(pkt) else {
                return Vec::new();
            };
            // The assembler yields every section the packet completed;
            // keep the last complete PAT in force.
            let Some(mut programs) = self
                .pat_section
                .feed(ts_pusi(pkt), payload)
                .filter(|s| s.first() == Some(&0x00))
                .filter(|s| !announces_next(s, 0))
                .map(crate::engine::ts_parse::parse_pat_section_programs)
                .last()
            else {
                return Vec::new();
            };
            if programs.is_empty() {
                return Vec::new();
            }
            // Sort by program_number ascending so the default (lowest) is
            // deterministic across runs.
            programs.sort_by_key(|(num, _)| *num);
            let selected = match self.target_program {
                Some(target) => programs.iter().find(|(num, _)| *num == target).copied(),
                None => programs.first().copied(),
            };
            self.selected_program = selected.map(|(num, _)| num);
            let new_pmt_pid = selected.map(|(_, pid)| pid);
            self.selected_pmt_pid_shared = new_pmt_pid
                .is_some_and(|pmt| programs.iter().filter(|(_, p)| *p == pmt).count() > 1);
            if new_pmt_pid != self.selected_pmt_pid {
                if let Some(new_pid) = new_pmt_pid {
                    tracing::info!(
                        "TS demux: locked onto program{} (PMT PID 0x{:04X})",
                        self.target_program
                            .map(|n| format!(" {}", n))
                            .unwrap_or_default(),
                        new_pid
                    );
                }
                // PMT PID change after we'd already locked onto a different
                // one is a stream discontinuity (operator switched program,
                // or a re-mux re-numbered PIDs). The very first lock-on
                // (`selected_pmt_pid` was None) is not — there's nothing
                // for the consumer to flush yet.
                let was_locked = self.selected_pmt_pid.is_some();
                if was_locked {
                    let cut = self.cut_at_discontinuity();
                    self.switch_frames.extend(cut);
                }
                self.selected_pmt_pid = new_pmt_pid;
                self.video_pid = None;
                self.audio_pid = None;
                self.scte35_pid = None;
                self.pes_assemblers.clear();
                self.audio_au = None;
                self.pmt_version = None;
                if was_locked {
                    self.pending_discontinuity = true;
                }
            }
            return Vec::new();
        }

        // PMT — only honour the PMT for our locked program. The PID may
        // carry other tables ahead of it (ATSC / DigiCipher 0xC0 sections)
        // and other programs' PMTs. The program's PMT is chosen exactly as
        // the transcode stages choose it (`ts_pmt_edit::pmt_index`): an
        // exact program_number match wins; on a PID the PAT gives to no
        // other program the first PMT is accepted too. Only a section whose
        // CRC_32 checks is acted on, as in the transcode stages: the
        // assembler checks no continuity, so a multi-packet PMT that lost a
        // middle packet completes from the next one's bytes, and parsed, a
        // section whose ES loop no longer listed the video or the audio let
        // go of it — the in-flight access unit lost, the parameter sets
        // forgotten when the next good PMT brought it back. Nor is one with
        // `current_next_indicator` 0, the table the source will apply next,
        // which it may announce beside the one in force, as ffmpeg's demuxer
        // drops it: its version is not the table's. Read as one, a source
        // repeating its PMT and announcing the next alternated two versions,
        // and since a version change is a cut (edge#212) every repetition
        // cut what each PID had in flight and set CMAF passthrough video
        // waiting for a random-access point — no switch, and next to no
        // picture out. The change is the source applying it, at version
        // `current_next_indicator` 1.
        if Some(pid) == self.selected_pmt_pid {
            if let Some(payload) = Self::psi_payload(pkt) {
                let sections: Vec<Vec<u8>> = self
                    .pmt_section
                    .feed(ts_pusi(pkt), payload)
                    .filter(|s| s.first() == Some(&0x02))
                    .filter(|s| mpeg2_crc32(s) == 0)
                    .filter(|s| !announces_next(s, 0))
                    .map(|s| s.to_vec())
                    .collect();
                let chosen = match self.selected_program {
                    Some(p) => crate::engine::ts_pmt_edit::pmt_index(
                        &sections,
                        p,
                        self.selected_pmt_pid_shared,
                    ),
                    None => (!sections.is_empty()).then_some(0),
                };
                if let Some(i) = chosen {
                    self.parse_pmt(&sections[i]);
                }
            }
            return Vec::new();
        }

        // Video PID
        if Some(pid) == self.video_pid {
            return self.process_es_packet(pkt, pid);
        }

        // Audio PID
        if Some(pid) == self.audio_pid {
            if self.audio_au.is_some() {
                return self.process_audio_packet(pkt);
            }
            return self.process_es_packet(pkt, pid);
        }

        if Some(pid) == self.scte35_pid {
            let Some(payload) = Self::psi_payload(pkt) else { return Vec::new(); };
            return self.scte35_section
                .feed(ts_pusi(pkt), payload)
                .filter(|section| section.first() == Some(&0xfc))
                .map(|section| DemuxedFrame::Scte35(section.to_vec()))
                .collect();
        }

        Vec::new()
    }

    /// Parse a complete PMT **section** (starting at `table_id`, as
    /// delivered by the `SectionAssembler`) to discover video and audio
    /// PIDs. Multi-packet PMTs parse in full — the previous
    /// packet-level parser truncated at 188 bytes and never saw ES
    /// entries past the first packet on real broadcast MPTS muxes.
    ///
    /// Collects all audio elementary streams in PMT order, then selects the
    /// one at `audio_track_index` (or the first if unset / out of range).
    fn parse_pmt(&mut self, pkt: &[u8]) {
        let offset = 0usize;
        if pkt.len() < 16 || pkt[offset] != 0x02 {
            return; // Not a complete PMT section
        }

        let section_length =
            (((pkt[offset + 1] & 0x0F) as usize) << 8) | (pkt[offset + 2] as usize);
        if offset + 3 + section_length > pkt.len() || section_length < 13 {
            return;
        }
        // PMT version_number — 5 bits at offset+5, bits [5:1].
        // `TsContinuityFixer::on_switch` advances this monotonically (mod 32)
        // on every operator switch, including switches to dead inputs, so any
        // change is a reliable "input switched" signal. The first PMT we see
        // is recorded but does NOT trigger a discontinuity (consumers haven't
        // started decoding yet).
        let version = (pkt[offset + 5] >> 1) & 0x1F;
        match self.pmt_version {
            Some(prev) if prev != version => {
                tracing::debug!(
                    prev_version = prev,
                    new_version = version,
                    "TS demux: PMT version change → discontinuity",
                );
                // Cut before this PMT re-points or replaces any assembler.
                let cut = self.cut_at_discontinuity();
                self.switch_frames.extend(cut);
                self.pending_discontinuity = true;
            }
            _ => {}
        }
        self.pmt_version = Some(version);
        let program_info_length =
            (((pkt[offset + 10] & 0x0F) as usize) << 8) | (pkt[offset + 11] as usize);

        let data_start = offset + 12 + program_info_length;
        let data_end = (offset + 3 + section_length)
            .min(pkt.len())
            .saturating_sub(4);

        // Collect all audio tracks in PMT order for track selection.
        let mut audio_tracks: Vec<(u16, u8)> = Vec::new(); // (es_pid, stream_type)
        // The Opus tracks' channel_config_code, if signalled.
        let mut opus_codes: Vec<(u16, Option<u8>)> = Vec::new();
        // Whether this PMT lists a video stream, and its SCTE-35 PID.
        let mut video_in_pmt = false;
        let mut scte35_in_pmt: Option<u16> = None;

        let mut pos = data_start;
        while pos + 5 <= data_end {
            let stream_type = pkt[pos];
            let es_pid = ((pkt[pos + 1] as u16 & 0x1F) << 8) | pkt[pos + 2] as u16;
            let es_info_length =
                (((pkt[pos + 3] & 0x0F) as usize) << 8) | (pkt[pos + 4] as usize);

            // Walk ES-info descriptors. DVB carries AC-3 / E-AC-3 / Opus on
            // `stream_type = 0x06` (PES private data) plus a codec-specific
            // descriptor — that's how every non-ATSC broadcaster (UK Sky,
            // European DTT, AU DVB-S/T) signals these. ATSC additionally
            // uses 0x80/0x81/0x87/etc. directly. Detect the descriptor and
            // synthesise the matching ATSC-style stream_type so the rest
            // of the pipeline (assembler keying, parse_pes routing,
            // libavcodec selection) handles both signalling styles
            // uniformly. Tags per ETSI TS 101 154 § 5.3 (AC-3 0x6A,
            // E-AC-3 0x7A) and the Opus-in-MPEG-TS spec (registration
            // descriptor with `Opus` identifier).
            let desc_start = pos + 5;
            let desc_end = (desc_start + es_info_length).min(data_end);
            let descriptors = &pkt[desc_start..desc_end];
            let dvb_audio_kind = if stream_type == STREAM_TYPE_PRIVATE {
                self.detect_private_audio_descriptor(descriptors)
            } else {
                None
            };
            // Effective stream_type used for routing / assembler keying.
            let effective_type = match dvb_audio_kind {
                Some(PrivateAudioKind::Ac3) => 0x81,
                Some(PrivateAudioKind::Eac3) => 0x87,
                Some(PrivateAudioKind::Opus) => STREAM_TYPE_PRIVATE,
                Some(PrivateAudioKind::AacLatm) => STREAM_TYPE_AAC_LATM,
                Some(PrivateAudioKind::Ac4) => SYNTHETIC_STREAM_TYPE_AC4,
                None => stream_type,
            };

            match stream_type {
                0x86 => {
                    scte35_in_pmt = Some(es_pid);
                }
                STREAM_TYPE_MPEG1_VIDEO | STREAM_TYPE_MPEG2_VIDEO => {
                    video_in_pmt = true;
                    let pid_changed = self.video_pid != Some(es_pid);
                    let codec_changed = self.video_stream_type != stream_type;
                    if pid_changed || codec_changed {
                        tracing::info!(
                            "TS demux: video PID 0x{:04X} (stream_type=0x{:02X}, MPEG-2)",
                            es_pid,
                            stream_type
                        );
                        self.video_pid = Some(es_pid);
                        self.video_stream_type = stream_type;
                        self.pes_assemblers.insert(
                            es_pid,
                            PesAssembler::new(256 * 1024, stream_type),
                        );
                        // No SPS/PPS to drop for MPEG-2, but the H.264 /
                        // H.265 caches must clear so a previous-stream
                        // anchor doesn't bleed into the new bitstream.
                        self.cached_sps = None;
                        self.cached_pps = None;
                        self.cached_h265_vps = None;
                        self.cached_h265_sps = None;
                        self.cached_h265_pps = None;
                    }
                }
                STREAM_TYPE_H264 | STREAM_TYPE_H265 => {
                    // PID change OR codec change on the same PID — both
                    // happen on operator input switching (HEVC source ↔
                    // H.264 source often share PID 0x100). The PES
                    // assembler caches the codec, so a stale stream_type
                    // routes the new bitstream through the wrong NALU
                    // parser and decoded frames stop flowing.
                    video_in_pmt = true;
                    let pid_changed = self.video_pid != Some(es_pid);
                    let codec_changed = self.video_stream_type != stream_type;
                    if pid_changed || codec_changed {
                        tracing::info!(
                            "TS demux: video PID 0x{:04X} (stream_type=0x{:02X})",
                            es_pid,
                            stream_type
                        );
                        self.video_pid = Some(es_pid);
                        self.video_stream_type = stream_type;
                        self.pes_assemblers.insert(
                            es_pid,
                            PesAssembler::new(256 * 1024, stream_type),
                        );
                        // The codec parameter sets we cached for the
                        // previous stream are obsolete. Drop them so the
                        // next IDR's SPS/PPS/VPS becomes the new anchor.
                        self.cached_sps = None;
                        self.cached_pps = None;
                        self.cached_h265_vps = None;
                        self.cached_h265_sps = None;
                        self.cached_h265_pps = None;
                    }
                }
                STREAM_TYPE_PRIVATE if dvb_audio_kind.is_some() => {
                    if dvb_audio_kind == Some(PrivateAudioKind::Opus) {
                        opus_codes.push((
                            es_pid,
                            crate::engine::ts_parse::opus_channel_config_code(descriptors),
                        ));
                    }
                    // Use the synthesised ATSC-style marker for AC-3 /
                    // E-AC-3 / AC-4; Opus stays on 0x06 (its parse_pes
                    // arm gates on `STREAM_TYPE_PRIVATE if Some(pid) ==
                    // audio_pid`). AC-4 carries `SYNTHETIC_STREAM_TYPE_AC4`
                    // (0xAC) so the assembler / parse_pes route AC-4 PES
                    // through the OtherAudio passthrough path rather than
                    // mis-handling it as Opus.
                    audio_tracks.push((es_pid, effective_type));
                }
                STREAM_TYPE_AAC_ADTS | STREAM_TYPE_AAC_LATM => {
                    audio_tracks.push((es_pid, stream_type));
                }
                // MP2 (0x03/0x04), AC-3 (0x80/0x81/0xC1), E-AC-3 (0x87/0xC2)
                // — surface so the local-display ALSA path can decode
                // via libavcodec.
                0x03 | 0x04 | 0x80 | 0x81 | 0x87 | 0xC1 | 0xC2 => {
                    audio_tracks.push((es_pid, stream_type));
                }
                // Some non-DVB ATSC 3.0 muxers stamp AC-4 directly at
                // `stream_type = 0xAC` (the AC-4 descriptor tag value)
                // instead of `0x06 + descriptor`. Surface that flavour
                // here too — handled identically downstream.
                SYNTHETIC_STREAM_TYPE_AC4 => {
                    audio_tracks.push((es_pid, SYNTHETIC_STREAM_TYPE_AC4));
                }
                _ => {}
            }

            pos += 5 + es_info_length;
        }

        // The program no longer carries video: let go of the PID, as the
        // audio does below, or `video_pid` goes on naming a PID the PMT has
        // dropped and whatever still comes on it is demuxed as the video.
        // A later PMT bringing video back is a new track (`pid_changed`
        // above), which clears the cached parameter sets then; they and
        // `video_stream_type` are kept meanwhile, as across a codec change,
        // for the export path, which reads the type once a window is
        // demuxed. Its assembler goes; one the audio takes the PID with is
        // inserted below.
        if !video_in_pmt && let Some(old) = self.video_pid.take() {
            tracing::info!("TS demux: video PID 0x{:04X} is gone from the PMT", old);
            self.pes_assemblers.remove(&old);
        }
        // SCTE-35 follows the PMT the same way. A section part-way through
        // on the old PID must not be completed by another PID's bytes.
        if scte35_in_pmt != self.scte35_pid {
            self.scte35_pid = scte35_in_pmt;
            self.scte35_section = crate::engine::ts_parse::SectionAssembler::new();
        }

        // Select the audio track: the pinned PID when it is audio the
        // consumer can use; by audio_track_index when one was asked for;
        // else the first track the consumer uses as configured, else the
        // first it can use, else the first.
        if !audio_tracks.is_empty() {
            let usable = self.audio_usable;
            let preferred = self.audio_preferred;
            let first_usable = || {
                audio_tracks
                    .iter()
                    .position(|&(_, st)| usable(st) && preferred(st))
                    .or_else(|| audio_tracks.iter().position(|&(_, st)| usable(st)))
                    .unwrap_or(0)
            };
            let idx = match (self.audio_pid_pin, self.audio_track_index) {
                (Some(pin), _) => audio_tracks
                    .iter()
                    .position(|&(pid, st)| pid == pin && usable(st))
                    .unwrap_or_else(first_usable),
                (None, Some(i)) => (i as usize).min(audio_tracks.len() - 1),
                (None, None) => first_usable(),
            };
            let (selected_pid, selected_type) = audio_tracks[idx];
            let opus_code = opus_codes
                .iter()
                .find(|(pid, _)| *pid == selected_pid && selected_type == STREAM_TYPE_PRIVATE)
                .and_then(|(_, code)| *code);
            if let Some(code) = opus_code
                && self.opus_channel_config != opus_code
            {
                tracing::info!(
                    "TS demux: Opus audio PID 0x{:04X} channel_config_code 0x{:02X}",
                    selected_pid,
                    code,
                );
            }
            self.opus_channel_config = opus_code;

            // Same PID-or-codec change story as video — switching from an
            // AC-3 source to an AAC source on the same audio PID would
            // otherwise keep the AC-3 PES assembler and route AAC bytes
            // through the wrong path.
            let audio_pid_changed = self.audio_pid != Some(selected_pid);
            let audio_codec_changed = self
                .audio_pid
                .and_then(|pid| self.pes_assemblers.get(&pid))
                .is_none_or(|a| a.stream_type != selected_type);
            if audio_pid_changed || audio_codec_changed {
                tracing::info!(
                    "TS demux: {}{} audio PID 0x{:04X} (track {}/{} selected{}{})",
                    audio_codec_name(selected_type),
                    if selected_type == SYNTHETIC_STREAM_TYPE_AC4 { " (passthrough — no decoder)" } else { "" },
                    selected_pid,
                    idx,
                    audio_tracks.len(),
                    self.audio_track_index
                        .map(|i| format!(", requested index {i}"))
                        .unwrap_or_default(),
                    self.audio_pid_pin
                        .map(|p| format!(", pinned PID 0x{p:04X}"))
                        .unwrap_or_default(),
                );
                self.audio_pid = Some(selected_pid);
                self.audio_au = crate::engine::audio_au::AuFormat::for_stream_type(selected_type)
                    .map(|fmt| AudioAuFramer::new(selected_type, fmt));
                self.pes_assemblers.insert(
                    selected_pid,
                    PesAssembler::new(16 * 1024, selected_type),
                );
                // `cached_aac_config` is intentionally kept across codec
                // changes — every ADTS header refreshes it, and the export
                // path needs the AAC config to remain available for the
                // frames it captured before the switch. The layout a PCE
                // gave the old track is not: a header alone does not clear
                // it (only a change of profile, rate or channel
                // configuration does), so a new track signalling its layout
                // the same way — channel configuration 0 at the old track's
                // profile and rate — ran on the old track's PCE until its
                // own first one, a stale sequence header on RTMP passthrough
                // and a decoder of the wrong layout on a re-encode, where the
                // wait for it (`aac_layout_pending`) should hold them back.
                self.cached_aac_pce = None;
            }
        } else if let Some(old) = self.audio_pid.take() {
            // The program no longer carries audio this demuxer surfaces: let
            // go of the track it was on, or `audio_track` goes on naming a
            // PID the PMT has dropped (a consumer reports and expects that
            // track) and its framer waits for bytes that never come. A later
            // PMT bringing audio back is a new track (`audio_pid_changed`
            // above). Its assembler goes too, unless the PID now carries the
            // video, whose assembler took its place in the map above.
            // `cached_aac_config` is kept for the export path, as on a codec
            // change: no `Aac` frame leaves before its own ADTS header has
            // refreshed it. Its PCE goes, as on a track change: a returning
            // track's header can equal the old one's (channel
            // configuration 0, same profile and rate) and leave it in place,
            // so the new track ran on the old track's layout until its own
            // first PCE.
            tracing::info!(
                "TS demux: audio PID 0x{:04X} is gone from the PMT; no audio track selected",
                old
            );
            self.audio_au = None;
            self.opus_channel_config = None;
            self.cached_aac_pce = None;
            if Some(old) != self.video_pid {
                self.pes_assemblers.remove(&old);
            }
        }
    }

    /// Inspect the ES-info descriptor loop for an audio codec carried on
    /// `stream_type = 0x06` (private_data).
    ///
    /// Delegates to the shared `ts_parse::descriptor_audio_kind` — the
    /// classifier the PSI catalogue / pid-override rewriter / PTS
    /// rewriter already use — so every TS pipeline in this binary
    /// surfaces the same audio PIDs. The hand-rolled parser this
    /// replaces missed the `registration_descriptor` forms ("AC-3" /
    /// "EAC3" / DVB AAC 0x7C…), which is what ffmpeg's `mpegts` muxer
    /// emits — the display path went silent on every such source while
    /// the catalogue happily classified it as audio (2026-06-11).
    ///
    /// Returns `None` for non-audio private streams and for audio
    /// families with no decode path here (DTS, SMPTE 302M) — those PIDs
    /// are not surfaced to the audio path.
    fn detect_private_audio_descriptor(&self, descriptors: &[u8]) -> Option<PrivateAudioKind> {
        use crate::engine::ts_parse::PrivateEsAudioKind;
        match crate::engine::ts_parse::descriptor_audio_kind(descriptors)? {
            PrivateEsAudioKind::Ac3 => Some(PrivateAudioKind::Ac3),
            PrivateEsAudioKind::Eac3 => Some(PrivateAudioKind::Eac3),
            PrivateEsAudioKind::Opus => Some(PrivateAudioKind::Opus),
            PrivateEsAudioKind::AacLatm => Some(PrivateAudioKind::AacLatm),
            PrivateEsAudioKind::Ac4 => Some(PrivateAudioKind::Ac4),
            // No decoder in this binary — don't surface to the audio
            // path (PES would route to a decoder that can't open).
            PrivateEsAudioKind::Dts | PrivateEsAudioKind::Smpte302m => None,
        }
    }

    /// Process a TS packet of the audio PID through its AU framer: an
    /// `Aac` frame per ADTS AU (header stripped) the moment it is complete,
    /// and for the other formats an `OtherAudio` per PES — the whole AUs
    /// that commenced in it, including one that straddled into the next —
    /// with that PES's PTS.
    fn process_audio_packet(&mut self, pkt: &[u8]) -> Vec<DemuxedFrame> {
        let mut out = Vec::new();
        let Some(a) = self.audio_au.as_mut() else {
            return out;
        };
        // A PES boundary with nothing pending: every AU of the previous PES
        // is out, so its group is complete (the latency a per-PES parse had).
        if ts_has_payload(pkt) && ts_pusi(pkt) && a.cutter.buffered() == 0 {
            out.extend(a.take_group());
        }
        if !a.cutter.push_packet(pkt) {
            return out;
        }
        self.drain_audio(false, &mut out);
        out
    }

    /// Every AU the audio framer's cutter has ready, onto `out`: an `Aac`
    /// frame each, or into the `OtherAudio` group of the PES it commenced
    /// in. `at_end` takes an AU whose successor has not arrived and
    /// discards an incomplete tail (`AuCutter::next`).
    fn drain_audio(&mut self, at_end: bool, out: &mut Vec<DemuxedFrame>) {
        let Some(a) = self.audio_au.as_mut() else {
            return;
        };
        while let Some(au) = a.cutter.next(at_end) {
            let pts = a.place(&au);
            if a.stream_type == STREAM_TYPE_AAC_ADTS {
                let d = &au.data;
                let header_len = if d[1] & 0x01 != 0 { 7 } else { 9 };
                let cfg = ((d[2] >> 6) & 0x03, (d[2] >> 2) & 0x0F, ((d[2] & 0x01) << 2) | ((d[3] >> 6) & 0x03));
                if self.cached_aac_config != Some(cfg) {
                    tracing::debug!(
                        "AAC config: profile={}, sample_rate_idx={}, channels={}",
                        cfg.0 + 1, cfg.1, cfg.2,
                    );
                    self.cached_aac_config = Some(cfg);
                    self.cached_aac_pce = None;
                }
                let raw = &d[header_len..];
                if cfg.2 == 0
                    && let Some(pce) = crate::engine::aac_config::ProgramConfig::from_raw_data_block(raw)
                {
                    self.cached_aac_pce = Some(pce);
                }
                let config = aac_config_of(cfg, self.cached_aac_pce.as_ref());
                out.push(DemuxedFrame::Aac { data: raw.to_vec(), pts, config });
            } else {
                if au.pes_start {
                    out.extend(a.take_group());
                }
                if a.group.is_empty() {
                    a.group_pts = pts;
                }
                a.group.extend_from_slice(&au.data);
            }
        }
    }

    /// The cut at a discontinuity: what the old source had in flight on
    /// every PID this demuxer reassembles. A PES provably whole
    /// ([`PesAssembler::ends_unit`]) is parsed and returned, to be emitted
    /// before the [`DemuxedFrame::Discontinuity`]; one cut short is dropped.
    /// Every assembler is then left waiting for a PES start, so the new
    /// source's continuation of a PES it began before the cut is dropped
    /// rather than appended to the old source's bytes. The audio framer
    /// hands out every whole AU it holds, its pending group, and starts
    /// again on a fresh cutter, which ignores the new source's bytes up to
    /// its first PES start too: they carry no PTS of their own, and would
    /// have been placed on the old source's.
    fn cut_at_discontinuity(&mut self) -> Vec<DemuxedFrame> {
        let mut out = Vec::new();
        // The video first, then the other PIDs in a stable order.
        let video = self.video_pid;
        let mut pids: Vec<u16> = self.pes_assemblers.keys().copied().collect();
        pids.sort_unstable_by_key(|pid| (Some(*pid) != video, *pid));
        for pid in pids {
            let Some(a) = self.pes_assemblers.get_mut(&pid) else {
                continue;
            };
            let whole = (a.started && a.ends_unit).then(|| (a.buffer.clone(), a.stream_type));
            a.buffer.clear();
            a.started = false;
            a.ends_unit = false;
            if let Some((pes, stream_type)) = whole {
                out.extend(self.parse_pes(&pes, pid, stream_type));
            }
        }
        self.drain_audio(true, &mut out);
        if let Some(a) = self.audio_au.as_mut() {
            out.extend(a.take_group());
            a.cutter = crate::engine::audio_au::AuCutter::new(a.cutter.format());
        }
        out
    }

    /// Process a TS packet belonging to a known ES PID (video or audio).
    fn process_es_packet(&mut self, pkt: &[u8], pid: u16) -> Vec<DemuxedFrame> {
        if !ts_has_payload(pkt) {
            return Vec::new();
        }

        let pusi = ts_pusi(pkt);
        let payload_start = ts_payload_offset(pkt);
        if payload_start >= TS_PACKET_SIZE {
            return Vec::new();
        }
        let payload = &pkt[payload_start..];

        // Extract the PES data to parse before mutably borrowing assembler
        let completed_pes = if pusi {
            if let Some(assembler) = self.pes_assemblers.get(&pid) {
                if assembler.started && !assembler.buffer.is_empty() {
                    let pes_data = assembler.buffer.clone();
                    let stream_type = assembler.stream_type;
                    Some((pes_data, stream_type))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // Parse any completed PES (before we modify the assembler)
        let result = completed_pes
            .map(|(pes_data, stream_type)| self.parse_pes(&pes_data, pid, stream_type))
            .unwrap_or_default();

        // Now update the assembler
        if let Some(assembler) = self.pes_assemblers.get_mut(&pid) {
            if pusi {
                assembler.buffer.clear();
                assembler.buffer.extend_from_slice(payload);
                assembler.started = true;
            } else if assembler.started {
                if assembler
                    .buffer
                    .len()
                    .saturating_add(payload.len())
                    > pes_assembler_cap(assembler.stream_type)
                {
                    // No PUSI arrived to flush this PES — malformed or
                    // adversarial. Drop the partial buffer and resync on the
                    // next PUSI rather than growing without bound (OOM guard).
                    assembler.buffer.clear();
                    assembler.started = false;
                } else {
                    assembler.buffer.extend_from_slice(payload);
                }
            }
            // Whether the PES is whole as of this packet, for a cut at a
            // discontinuity: it reached the length its header declares, or
            // this packet was padded, as the last packet of a PES is.
            let buf = &assembler.buffer;
            let declared = (buf.len() >= 6).then(|| u16::from_be_bytes([buf[4], buf[5]]) as usize);
            assembler.ends_unit = assembler.started
                && (declared.is_some_and(|len| len != 0 && buf.len() >= 6 + len)
                    || ts_af_has_stuffing(pkt));
        }

        result
    }

    /// Parse a complete PES packet and extract the elementary stream frame(s).
    fn parse_pes(&mut self, pes: &[u8], pid: u16, stream_type: u8) -> Vec<DemuxedFrame> {
        // PES header: 0x000001 + stream_id(1) + length(2) + flags(2) + header_data_len(1)
        if pes.len() < 9 || pes[0] != 0x00 || pes[1] != 0x00 || pes[2] != 0x01 {
            return Vec::new();
        }

        let header_data_len = pes[8] as usize;
        let es_start = 9 + header_data_len;
        if es_start >= pes.len() {
            return Vec::new();
        }

        // Parse PTS if present
        let pts_dts_flags = (pes[7] >> 6) & 0x03;
        let pts = if pts_dts_flags >= 2 && pes.len() >= 14 {
            Some(parse_pts(&pes[9..14]))
        } else {
            None
        };
        // The DTS follows the PTS, in the same 5-byte layout, only when it
        // differs from it (flags = 3) — and only inside the header the PES
        // declares.
        let dts = if pts_dts_flags == 3 && header_data_len >= 10 && pes.len() >= 19 {
            Some(parse_pts(&pes[14..19]))
        } else {
            None
        };

        let es_data = &pes[es_start..];

        match stream_type {
            STREAM_TYPE_MPEG1_VIDEO | STREAM_TYPE_MPEG2_VIDEO => {
                if es_data.is_empty() {
                    return Vec::new();
                }
                // MPEG-2 picture_coding_type is the 3 bits after the 10-bit
                // temporal_reference that follows `0x00000100`. Type 1 = I-frame.
                let is_keyframe = mpeg2_au_is_keyframe(es_data);
                vec![DemuxedFrame::Mpeg2 {
                    es: es_data.to_vec(),
                    pts: pts.unwrap_or(0),
                    is_keyframe,
                    pts_known: pts.is_some(),
                }]
            }
            STREAM_TYPE_H264 => {
                let nalus = self.extract_h264_nalus(es_data);
                if nalus.is_empty() {
                    return Vec::new();
                }
                let is_keyframe = nalus.iter().any(|n| !n.is_empty() && (n[0] & 0x1F) == 5);
                vec![DemuxedFrame::H264 {
                    nalus,
                    pts: pts.unwrap_or(0),
                    is_keyframe,
                    pts_known: pts.is_some(),
                    dts,
                }]
            }
            STREAM_TYPE_H265 => {
                let nalus = self.extract_h265_nalus(es_data);
                if nalus.is_empty() {
                    return Vec::new();
                }
                // HEVC NAL unit type is bits 1..6 of the first header byte.
                // All IRAP types are valid random-access points: BLA_W_LP = 16,
                // BLA_W_RADL = 17, BLA_N_LP = 18 (bitstream splicers emit
                // these), IDR_W_RADL = 19, IDR_N_LP = 20, CRA_NUT = 21.
                let is_keyframe = nalus.iter().any(|n| {
                    if n.is_empty() {
                        return false;
                    }
                    let nt = (n[0] >> 1) & 0x3F;
                    matches!(nt, 16..=21)
                });
                vec![DemuxedFrame::H265 {
                    nalus,
                    pts: pts.unwrap_or(0),
                    is_keyframe,
                    pts_known: pts.is_some(),
                    dts,
                }]
            }
            STREAM_TYPE_PRIVATE if Some(pid) == self.audio_pid => {
                vec![DemuxedFrame::Opus {
                    #[cfg(any(all(feature = "display", target_os = "linux"), feature = "webrtc"))]
                    data: es_data.to_vec(),
                    #[cfg(any(all(feature = "display", target_os = "linux"), feature = "webrtc"))]
                    pts: pts.unwrap_or(0),
                    #[cfg(any(all(feature = "display", target_os = "linux"), feature = "webrtc"))]
                    pts_known: pts.is_some(),
                }]
            }
            // ADTS, MP2, AC-3 / E-AC-3 and AAC-LATM never get here: the
            // audio PID's AU framer cuts them across PES boundaries
            // (`process_audio_packet`). AC-4 (synthetic 0xAC — passthrough
            // only, no decoder available) is surfaced per PES so consumers
            // can label it; they must ignore the bytes and leave the audio
            // track silent.
            SYNTHETIC_STREAM_TYPE_AC4 if Some(pid) == self.audio_pid => {
                vec![DemuxedFrame::OtherAudio {
                    stream_type,
                    data: es_data.to_vec(),
                    pts: pts.unwrap_or(0),
                }]
            }
            _ => Vec::new(),
        }
    }

    /// Extract individual H.264 NALUs from Annex B byte stream.
    /// Splits on 0x00000001 or 0x000001 start codes.
    fn extract_h264_nalus(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        let raw = split_annex_b_nalus(data);
        let mut nalus = Vec::with_capacity(raw.len());
        for nalu in raw {
            let nalu_type = nalu[0] & 0x1F;
            // Cache SPS/PPS for late joiners
            if nalu_type == 7 {
                self.cached_sps = Some(nalu.clone());
            } else if nalu_type == 8 {
                self.cached_pps = Some(nalu.clone());
            }
            nalus.push(nalu);
        }
        nalus
    }

    /// Extract individual HEVC NALUs from Annex B byte stream, caching
    /// VPS / SPS / PPS for late joiners.
    fn extract_h265_nalus(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        let raw = split_annex_b_nalus(data);
        let mut nalus = Vec::with_capacity(raw.len());
        for nalu in raw {
            let nalu_type = (nalu[0] >> 1) & 0x3F;
            match nalu_type {
                32 => self.cached_h265_vps = Some(nalu.clone()),
                33 => self.cached_h265_sps = Some(nalu.clone()),
                34 => self.cached_h265_pps = Some(nalu.clone()),
                _ => {}
            }
            nalus.push(nalu);
        }
        nalus
    }
}

/// Locate the first `picture_start_code` (`0x00000100`) in an MPEG-2
/// access unit and read its `picture_coding_type`. Type 1 = I-picture
/// (random-access point); 2 = P, 3 = B. Returns `false` when no picture
/// header is found in the AU (parameter-only AUs, partial reassembly).
pub(crate) fn mpeg2_au_is_keyframe(es: &[u8]) -> bool {
    let mut i = 0;
    while i + 6 <= es.len() {
        if es[i] == 0x00
            && es[i + 1] == 0x00
            && es[i + 2] == 0x01
            && es[i + 3] == 0x00
        {
            // Picture header after the 4-byte start code: temporal_reference
            // (10 bits) — all of byte[i+4] and the top two bits of
            // byte[i+5] — then picture_coding_type (3 bits), bits 5..3 of
            // byte[i+5]. Reading the low bit of byte[i+4] and the top two of
            // byte[i+5] took temporal_reference's low three bits instead, so
            // whichever picture was numbered 1 mod 8 was flagged, of any type.
            let coding_type = (es[i + 5] >> 3) & 0x07;
            return coding_type == 1;
        }
        i += 1;
    }
    false
}

/// Split an Annex-B byte stream into individual NAL units. Start codes
/// (0x000001 or 0x00000001) are stripped from each emitted slice.
///
/// Shared between H.264 and HEVC paths — Annex-B framing is identical; only
/// the NAL-header parsing differs.
pub(crate) fn split_annex_b_nalus(data: &[u8]) -> Vec<Vec<u8>> {
    let mut nalus = Vec::new();
    let mut i = 0;

    while i < data.len() {
        let (start_code_len, found) = if i + 3 < data.len()
            && data[i] == 0x00
            && data[i + 1] == 0x00
            && data[i + 2] == 0x00
            && data[i + 3] == 0x01
        {
            (4, true)
        } else if i + 2 < data.len()
            && data[i] == 0x00
            && data[i + 1] == 0x00
            && data[i + 2] == 0x01
        {
            (3, true)
        } else {
            (0, false)
        };

        if !found {
            i += 1;
            continue;
        }

        let nalu_start = i + start_code_len;
        let mut nalu_end = data.len();
        let mut j = nalu_start + 1;
        while j + 2 < data.len() {
            if data[j] == 0x00
                && data[j + 1] == 0x00
                && (data[j + 2] == 0x01
                    || (j + 3 < data.len() && data[j + 2] == 0x00 && data[j + 3] == 0x01))
            {
                nalu_end = j;
                break;
            }
            j += 1;
        }

        if nalu_start < nalu_end {
            let nalu = &data[nalu_start..nalu_end];
            if !nalu.is_empty() {
                nalus.push(nalu.to_vec());
            }
        }

        i = nalu_end;
    }

    nalus
}

/// Parse a 5-byte PTS field from PES header.
fn parse_pts(data: &[u8]) -> u64 {
    ((data[0] as u64 & 0x0E) << 29)
        | ((data[1] as u64) << 22)
        | ((data[2] as u64 & 0xFE) << 14)
        | ((data[3] as u64) << 7)
        | ((data[4] as u64) >> 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// VH1.ts: a 0xC0 section sits at the pointer target of every PMT-PID
    /// packet, the PMT behind it. The demuxer (RTMP / WebRTC / display /
    /// SDI / 2110 egress / thumbnails) used to take the first section only
    /// and never found an ES.
    #[test]
    fn pmt_behind_a_private_section_is_demuxed() {
        use crate::engine::ts_test_fixtures::{vh1_pat_packet, vh1_pmt_packet};
        let mut demux = TsDemuxer::new(None);
        let mut ts = vh1_pat_packet().to_vec();
        ts.extend_from_slice(&vh1_pmt_packet());
        demux.demux(&ts);
        assert_eq!(demux.video_pid(), Some(0x0E0F));
        assert_eq!(demux.audio_pid(), Some(0x0E10));
    }

    /// A single-program mux whose PMT carries a program_number other than
    /// the one its PAT names (remuxed / misconfigured encoders) must still
    /// demux: the PMT PID is not shared, so the first PMT on it is the
    /// program's — the rule `ts_pmt_edit::pmt_index` applies everywhere
    /// else. On a PID the PAT shares between programs, only an exact match
    /// counts.
    #[test]
    fn pmt_program_number_mismatch_falls_back_on_an_unshared_pid() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let pmt = pmt_section(2, 0, 0x101, &[], &[(0x1B, 0x101, &[]), (0x0F, 0x102, &[])]);
        let pmt_pkt = packetize_sections(0x100, &[&pmt], 0)[0];

        let mut demux = TsDemuxer::new(None);
        let mut ts = pat_packet(&[(1, 0x100)], 0, 0).to_vec();
        ts.extend_from_slice(&pmt_pkt);
        demux.demux(&ts);
        assert_eq!(demux.video_pid(), Some(0x101), "unshared PID: first PMT accepted");
        assert_eq!(demux.audio_pid(), Some(0x102));

        // Shared PID (programs 1 and 3 both on 0x100): program 2's PMT is
        // no one's.
        let mut demux = TsDemuxer::new(None);
        let mut ts = pat_packet(&[(1, 0x100), (3, 0x100)], 0, 0).to_vec();
        ts.extend_from_slice(&pmt_pkt);
        demux.demux(&ts);
        assert_eq!(demux.video_pid(), None, "shared PID: exact match only");
    }

    /// edge#156: a video PES carrying a DTS apart from its PTS
    /// (`PTS_DTS_flags` = 3) surfaces it; one carrying only a PTS — every
    /// B-picture, and every picture of a stream without B-frames — leaves it
    /// `None`. Decode order is what CMAF passthrough writes, and at DTS = PTS
    /// a reordered picture decoded as an error.
    #[test]
    fn a_video_pes_dts_is_surfaced_when_it_differs_from_the_pts() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        fn stamp(prefix: u8, v: u64) -> [u8; 5] {
            [
                prefix | ((v >> 29) as u8 & 0x0E) | 1,
                (v >> 22) as u8,
                ((v >> 14) as u8 & 0xFE) | 1,
                (v >> 7) as u8,
                ((v << 1) as u8) | 1,
            ]
        }
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[])]);
        let mut ts = pat_packet(&[(1, 0x1000)], 0, 0).to_vec();
        ts.extend_from_slice(&packetize_sections(0x1000, &[&pmt], 0)[0]);
        let au: &[u8] = &[0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x41, 0x9A, 0x00];
        // I/P with a DTS 2 frames earlier, then a B with its PTS alone, then
        // a closing PES so the second is complete.
        let pes_list: [(u64, Option<u64>); 3] =
            [(907_200, Some(900_000)), (903_600, None), (918_000, Some(910_800))];
        for (cc, (pts, dts)) in pes_list.into_iter().enumerate() {
            let mut pes = vec![0, 0, 1, 0xE0, 0, 0, 0x80];
            match dts {
                Some(d) => {
                    pes.extend_from_slice(&[0xC0, 10]);
                    pes.extend_from_slice(&stamp(0x30, pts));
                    pes.extend_from_slice(&stamp(0x10, d));
                }
                None => {
                    pes.extend_from_slice(&[0x80, 5]);
                    pes.extend_from_slice(&stamp(0x20, pts));
                }
            }
            pes.extend_from_slice(au);
            let stuffing = 184 - pes.len();
            let mut pkt = vec![0x47, 0x41, 0x00, 0x30 | cc as u8, (stuffing - 1) as u8, 0x00];
            pkt.extend(std::iter::repeat_n(0xFF, stuffing - 2));
            pkt.extend_from_slice(&pes);
            ts.extend_from_slice(&pkt);
        }
        let mut demux = TsDemuxer::new(None);
        let got: Vec<(u64, Option<u64>)> = demux
            .demux(&ts)
            .into_iter()
            .filter_map(|f| match f {
                DemuxedFrame::H264 { pts, dts, .. } => Some((pts, dts)),
                _ => None,
            })
            .collect();
        assert_eq!(got, vec![(907_200, Some(900_000)), (903_600, None)]);
    }

    /// A video PES without a PTS (MPEG-TS needs one only every 700 ms; some
    /// encoders stamp only their I pictures) is surfaced as such: `pts` 0
    /// with `pts_known` false, where it used to be indistinguishable from a
    /// picture stamped 0.
    #[test]
    fn a_video_pes_without_a_pts_says_so() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[])]);
        let mut ts = pat_packet(&[(1, 0x1000)], 0, 0).to_vec();
        ts.extend_from_slice(&packetize_sections(0x1000, &[&pmt], 0)[0]);
        let au: &[u8] = &[0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x41, 0x9A, 0x00];
        for (cc, pts) in [Some(900_000u64), None, Some(907_200)].into_iter().enumerate() {
            let mut pes = vec![0, 0, 1, 0xE0, 0, 0, 0x80];
            match pts {
                Some(p) => {
                    pes.extend_from_slice(&[0x80, 5]);
                    pes.extend_from_slice(&[
                        0x21 | ((p >> 29) as u8 & 0x0E),
                        (p >> 22) as u8,
                        ((p >> 14) as u8 & 0xFE) | 1,
                        (p >> 7) as u8,
                        ((p << 1) as u8) | 1,
                    ]);
                }
                None => pes.extend_from_slice(&[0x00, 0]),
            }
            pes.extend_from_slice(au);
            // One packet: adaptation-field stuffing, then the PES.
            let stuffing = 184 - pes.len();
            let mut pkt = vec![0x47, 0x41, 0x00, 0x30 | cc as u8, (stuffing - 1) as u8, 0x00];
            pkt.extend(std::iter::repeat_n(0xFF, stuffing - 2));
            pkt.extend_from_slice(&pes);
            ts.extend_from_slice(&pkt);
        }
        let mut demux = TsDemuxer::new(None);
        let got: Vec<(u64, bool)> = demux
            .demux(&ts)
            .into_iter()
            .filter_map(|f| match f {
                DemuxedFrame::H264 { pts, pts_known, .. } => Some((pts, pts_known)),
                _ => None,
            })
            .collect();
        assert_eq!(got, vec![(900_000, true), (0, false)]);
    }

    /// An MPEG-2 picture header: the start code, `temporal_reference` (10
    /// bits), `picture_coding_type` (3) and `vbv_delay` 0xFFFF (VBR), then
    /// the start of a slice.
    fn mpeg2_picture(temporal_reference: u16, coding_type: u8) -> Vec<u8> {
        let bits = (u32::from(temporal_reference) << 22) | (u32::from(coding_type) << 19) | (0xFFFF << 3);
        let mut au = vec![0, 0, 1, 0];
        au.extend_from_slice(&bits.to_be_bytes());
        au.extend_from_slice(&[0, 0, 1, 0x01, 0x12, 0x34]);
        au
    }

    /// edge#234: `picture_coding_type` follows the 10-bit
    /// `temporal_reference`. Read three bits early it was temporal_reference
    /// mod 8: whichever picture was numbered 1 mod 8 was a keyframe, of any
    /// type, and an I-picture only when it was the one so numbered.
    #[test]
    fn an_mpeg2_keyframe_is_an_i_picture_whatever_its_temporal_reference() {
        for tr in 0..12 {
            assert!(mpeg2_au_is_keyframe(&mpeg2_picture(tr, 1)), "I, temporal_reference {tr}");
            assert!(!mpeg2_au_is_keyframe(&mpeg2_picture(tr, 2)), "P, temporal_reference {tr}");
            assert!(!mpeg2_au_is_keyframe(&mpeg2_picture(tr, 3)), "B, temporal_reference {tr}");
        }
        // Behind a sequence and a GOP header, as an I-picture's AU opens.
        let mut au = vec![0, 0, 1, 0xB3, 0x0B, 0x00, 0x90, 0x13, 0xFF, 0xFF, 0xE0, 0x18];
        au.extend_from_slice(&[0, 0, 1, 0xB8, 0x00, 0x08, 0x00, 0x00]);
        au.extend_from_slice(&mpeg2_picture(2, 1));
        assert!(mpeg2_au_is_keyframe(&au));
        assert!(!mpeg2_au_is_keyframe(&au[..12]), "no picture header: not a keyframe");
    }

    /// The vendored GOP-12 stream (no B-frames): its I-pictures are 0, 12, 24
    /// and 36, and nothing else.
    #[test]
    fn the_vendored_mpeg2_stream_has_its_i_pictures_flagged() {
        let es: &[u8] = include_bytes!("testdata/mpeg2_176x144_25p_40f.m2v");
        let pictures: Vec<usize> =
            (0..es.len() - 4).filter(|&i| es[i..i + 4] == [0, 0, 1, 0]).collect();
        assert_eq!(pictures.len(), 40);
        let keyframes: Vec<usize> = pictures
            .iter()
            .enumerate()
            .filter(|&(_, &at)| mpeg2_au_is_keyframe(&es[at..]))
            .map(|(n, _)| n)
            .collect();
        assert_eq!(keyframes, vec![0, 12, 24, 36]);
    }

    /// An I-frame-only MPEG-2 stream (D-10 / IMX: temporal_reference always
    /// 0) demuxes with every access unit a keyframe — the flag the SDI
    /// output opens its decoder on and the display output's keyframe gate
    /// admits on. It used to be none of them.
    #[test]
    fn an_i_only_mpeg2_stream_demuxes_as_keyframes() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x02, 0x100, &[])]);
        let mut ts = pat_packet(&[(1, 0x1000)], 0, 0).to_vec();
        ts.extend_from_slice(&packetize_sections(0x1000, &[&pmt], 0)[0]);
        for cc in 0..4u8 {
            let mut pes = vec![0, 0, 1, 0xE0, 0, 0, 0x80, 0x00, 0];
            pes.extend_from_slice(&mpeg2_picture(0, 1));
            let stuffing = 184 - pes.len();
            let mut pkt = vec![0x47, 0x41, 0x00, 0x30 | cc, (stuffing - 1) as u8, 0x00];
            pkt.extend(std::iter::repeat_n(0xFF, stuffing - 2));
            pkt.extend_from_slice(&pes);
            ts.extend_from_slice(&pkt);
        }
        let mut demux = TsDemuxer::new(None);
        let flags: Vec<bool> = demux
            .demux(&ts)
            .into_iter()
            .filter_map(|f| match f {
                DemuxedFrame::Mpeg2 { is_keyframe, .. } => Some(is_keyframe),
                _ => None,
            })
            .collect();
        assert_eq!(flags, vec![true; 3], "every complete access unit is a keyframe");
    }

    /// H.264 parameter sets + IDR (SPS 0x67 / PPS 0x68 / IDR 0x65)
    /// sniff decisively as H.264; HEVC VPS/SPS/PPS (0x40/0x42/0x44 with
    /// valid tid) sniff as HEVC; non-decisive slices return None.
    #[test]
    fn sniff_annexb_codec_discriminates() {
        let h264_idr_au: Vec<Vec<u8>> = vec![
            vec![0x67, 0x64, 0x00, 0x28], // SPS
            vec![0x68, 0xEB, 0xEC, 0xB2], // PPS
            vec![0x65, 0x88, 0x84, 0x00], // IDR slice
        ];
        assert_eq!(sniff_annexb_codec(&h264_idr_au), Some(SniffedVideoCodec::H264));

        let hevc_idr_au: Vec<Vec<u8>> = vec![
            vec![0x40, 0x01, 0x0C, 0x01], // VPS
            vec![0x42, 0x01, 0x01, 0x01], // SPS
            vec![0x44, 0x01, 0xC1, 0x72], // PPS
            vec![0x26, 0x01, 0xAF, 0x06], // IDR_W_RADL
        ];
        assert_eq!(sniff_annexb_codec(&hevc_idr_au), Some(SniffedVideoCodec::Hevc));

        // Pure inter AUs carry no decisive markers.
        let h264_p_au: Vec<Vec<u8>> = vec![vec![0x41, 0x9A, 0x00, 0x01]];
        assert_eq!(sniff_annexb_codec(&h264_p_au), None);
        let hevc_trail_au: Vec<Vec<u8>> = vec![vec![0x02, 0x01, 0xD0, 0x09]];
        assert_eq!(sniff_annexb_codec(&hevc_trail_au), None);

        // AUD-less closed-GOP HEVC: IDR_N_LP (0x28) aliases an
        // H.264-PPS-shaped byte, so unanimity is impossible — the
        // strong-majority arm must still call it HEVC (x265
        // no-open-gop output through our own TsMuxer looks like this).
        let hevc_idr_n_lp_au: Vec<Vec<u8>> = vec![
            vec![0x40, 0x01, 0x0C, 0x01], // VPS
            vec![0x42, 0x01, 0x01, 0x01], // SPS
            vec![0x44, 0x01, 0xC1, 0x72], // PPS
            vec![0x28, 0x01, 0xAF, 0x06], // IDR_N_LP
        ];
        assert_eq!(
            sniff_annexb_codec(&hevc_idr_n_lp_au),
            Some(SniffedVideoCodec::Hevc)
        );
        // An IDR_N_LP slice alone stays ambiguous (it IS ambiguous).
        let lone_idr_n_lp: Vec<Vec<u8>> = vec![vec![0x28, 0x01, 0xAF, 0x06]];
        assert_eq!(sniff_annexb_codec(&lone_idr_n_lp), None);

        // Corrupt (forbidden bit) NALUs never vote.
        let corrupt: Vec<Vec<u8>> = vec![vec![0xE7, 0x64, 0x00, 0x28]];
        assert_eq!(sniff_annexb_codec(&corrupt), None);
    }

    #[test]
    fn test_annex_b_nalu_extraction() {
        let mut demux = TsDemuxer::new(None);

        // Annex B stream with two NALUs: SPS and PPS
        let data = [
            0x00, 0x00, 0x00, 0x01, // start code
            0x67, 0x42, 0x00, 0x1E, // SPS (type 7)
            0x00, 0x00, 0x00, 0x01, // start code
            0x68, 0xCE, 0x38, 0x80, // PPS (type 8)
        ];

        let nalus = demux.extract_h264_nalus(&data);
        assert_eq!(nalus.len(), 2);
        assert_eq!(nalus[0][0] & 0x1F, 7); // SPS
        assert_eq!(nalus[1][0] & 0x1F, 8); // PPS

        // SPS/PPS should be cached
        assert!(demux.cached_sps.is_some());
        assert!(demux.cached_pps.is_some());
    }

    #[test]
    fn test_three_byte_start_code() {
        let mut demux = TsDemuxer::new(None);

        let data = [
            0x00, 0x00, 0x01, // 3-byte start code
            0x65, 0x01, 0x02, // IDR (type 5)
        ];

        let nalus = demux.extract_h264_nalus(&data);
        assert_eq!(nalus.len(), 1);
        assert_eq!(nalus[0][0] & 0x1F, 5); // IDR
    }

    /// Build a 188-byte PAT TS packet for one program (program_number=1).
    fn build_pat(pmt_pid: u16) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40; // PUSI=1, PID=0
        pkt[2] = 0x00;
        pkt[3] = 0x10; // AFC=01 payload-only, CC=0
        pkt[4] = 0x00; // pointer_field
        // PAT section: table_id(1) + 2 + ts_id(2) + version/cni(1) + sect#(1)
        // + last_sect(1) + 1 entry × 4 bytes + CRC(4) = 5 (post-len header) + 4 + 4
        let section_length = 5 + 4 + 4;
        pkt[5] = 0x00; // table_id PAT
        pkt[6] = 0xB0 | (((section_length >> 8) as u8) & 0x0F);
        pkt[7] = (section_length & 0xFF) as u8;
        pkt[8] = 0x00;
        pkt[9] = 0x01;
        pkt[10] = 0xC1; // reserved + version=0 + current_next=1
        pkt[11] = 0x00;
        pkt[12] = 0x00;
        pkt[13] = 0x00; // program_number=1 high
        pkt[14] = 0x01; // program_number=1 low
        pkt[15] = 0xE0 | (((pmt_pid >> 8) as u8) & 0x1F);
        pkt[16] = (pmt_pid & 0xFF) as u8;
        // CRC over section body
        let crc = mpeg2_crc32(&pkt[5..17]);
        pkt[17] = (crc >> 24) as u8;
        pkt[18] = (crc >> 16) as u8;
        pkt[19] = (crc >> 8) as u8;
        pkt[20] = crc as u8;
        pkt
    }

    /// Build a 188-byte PMT TS packet declaring one H.264 video PID and one
    /// AAC audio PID, with the supplied 5-bit `version_number`.
    fn build_pmt(pmt_pid: u16, video_pid: u16, audio_pid: u16, version: u8) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40 | (((pmt_pid >> 8) as u8) & 0x1F); // PUSI=1
        pkt[2] = (pmt_pid & 0xFF) as u8;
        pkt[3] = 0x10; // AFC=01 payload-only, CC=0
        pkt[4] = 0x00; // pointer_field
        // PMT section: header(9) + program_info_len(2) + 2 ES descriptors @ 5 bytes + CRC(4)
        let section_length = 9 + 5 * 2 + 4;
        pkt[5] = 0x02; // table_id PMT
        pkt[6] = 0xB0 | (((section_length >> 8) as u8) & 0x0F);
        pkt[7] = (section_length & 0xFF) as u8;
        pkt[8] = 0x00; // program_number=1
        pkt[9] = 0x01;
        pkt[10] = 0xC1 | ((version & 0x1F) << 1); // reserved + version + current_next=1
        pkt[11] = 0x00;
        pkt[12] = 0x00;
        pkt[13] = 0xE0 | (((video_pid >> 8) as u8) & 0x1F); // PCR_PID = video
        pkt[14] = (video_pid & 0xFF) as u8;
        pkt[15] = 0xF0; // program_info_length=0
        pkt[16] = 0x00;
        // ES loop
        // Video: stream_type 0x1B (H.264)
        pkt[17] = 0x1B;
        pkt[18] = 0xE0 | (((video_pid >> 8) as u8) & 0x1F);
        pkt[19] = (video_pid & 0xFF) as u8;
        pkt[20] = 0xF0;
        pkt[21] = 0x00;
        // Audio: stream_type 0x0F (AAC ADTS)
        pkt[22] = 0x0F;
        pkt[23] = 0xE0 | (((audio_pid >> 8) as u8) & 0x1F);
        pkt[24] = (audio_pid & 0xFF) as u8;
        pkt[25] = 0xF0;
        pkt[26] = 0x00;
        let crc = mpeg2_crc32(&pkt[5..27]);
        pkt[27] = (crc >> 24) as u8;
        pkt[28] = (crc >> 16) as u8;
        pkt[29] = (crc >> 8) as u8;
        pkt[30] = crc as u8;
        pkt
    }

    fn discontinuity_count(frames: &[DemuxedFrame]) -> usize {
        frames
            .iter()
            .filter(|f| matches!(f, DemuxedFrame::Discontinuity))
            .count()
    }

    #[test]
    fn first_pmt_does_not_trigger_discontinuity() {
        let mut demux = TsDemuxer::new(None);
        let mut buf = Vec::new();
        buf.extend_from_slice(&build_pat(0x100));
        buf.extend_from_slice(&build_pmt(0x100, 0x200, 0x201, 0));

        let frames = demux.demux(&buf);
        assert_eq!(
            discontinuity_count(&frames),
            0,
            "first PMT seen must not emit Discontinuity (decoder hasn't started)",
        );
        assert_eq!(demux.pmt_version, Some(0));
    }

    #[test]
    fn pmt_version_change_emits_discontinuity_frame() {
        let mut demux = TsDemuxer::new(None);
        let mut buf1 = Vec::new();
        buf1.extend_from_slice(&build_pat(0x100));
        buf1.extend_from_slice(&build_pmt(0x100, 0x200, 0x201, 0));
        let _ = demux.demux(&buf1);

        // Second PMT with bumped version (what TsContinuityFixer::on_switch emits).
        let frames = demux.demux(&build_pmt(0x100, 0x200, 0x201, 1));
        assert_eq!(
            discontinuity_count(&frames),
            1,
            "PMT version bump must emit exactly one Discontinuity frame",
        );
        assert_eq!(demux.pmt_version, Some(1));
    }

    #[test]
    fn discontinuity_emitted_once_per_event_not_per_packet() {
        let mut demux = TsDemuxer::new(None);
        let _ = demux.demux(&build_pat(0x100));
        let _ = demux.demux(&build_pmt(0x100, 0x200, 0x201, 0));

        // Three PMTs in a row at the same new version — only the first
        // should trigger a Discontinuity.
        let mut buf = Vec::new();
        buf.extend_from_slice(&build_pmt(0x100, 0x200, 0x201, 1));
        buf.extend_from_slice(&build_pmt(0x100, 0x200, 0x201, 1));
        buf.extend_from_slice(&build_pmt(0x100, 0x200, 0x201, 1));

        let frames = demux.demux(&buf);
        assert_eq!(
            discontinuity_count(&frames),
            1,
            "repeated PMTs at the same version must emit one Discontinuity, not many",
        );

        // Subsequent demux calls at the same version produce nothing.
        let frames = demux.demux(&build_pmt(0x100, 0x200, 0x201, 1));
        assert_eq!(discontinuity_count(&frames), 0);
    }

    #[test]
    fn pmt_pid_change_emits_discontinuity_frame() {
        let mut demux = TsDemuxer::new(None);
        // Lock onto the first program (PMT PID 0x100).
        let _ = demux.demux(&build_pat(0x100));
        let _ = demux.demux(&build_pmt(0x100, 0x200, 0x201, 0));

        // Operator changed program in the upstream — new PAT points at a
        // different PMT PID. process_ts_packet's PAT branch resets ES state
        // and trips the discontinuity flag.
        let mut buf = Vec::new();
        buf.extend_from_slice(&build_pat(0x101));
        buf.extend_from_slice(&build_pmt(0x101, 0x202, 0x203, 0));

        let frames = demux.demux(&buf);
        assert_eq!(
            discontinuity_count(&frames),
            1,
            "PMT PID change must emit Discontinuity",
        );
    }

    #[test]
    fn discontinuity_emitted_when_pmt_carries_no_es() {
        let mut demux = TsDemuxer::new(None);
        let _ = demux.demux(&build_pat(0x100));
        let _ = demux.demux(&build_pmt(0x100, 0x200, 0x201, 0));

        // A datagram that carries only a bumped PMT — no ES packets.
        // The Discontinuity must still surface so the consumer flushes
        // before the next ES frame arrives in a later datagram.
        let frames = demux.demux(&build_pmt(0x100, 0x200, 0x201, 1));
        assert_eq!(discontinuity_count(&frames), 1);
        assert_eq!(
            frames.len(),
            1,
            "only the Discontinuity should appear; no ES frames yet",
        );
    }

    /// Labels for the frames a switch test follows: each picture and audio
    /// group by its PTS, and the discontinuity.
    fn switch_label(f: &DemuxedFrame) -> Option<String> {
        match f {
            DemuxedFrame::Discontinuity => Some("discontinuity".to_string()),
            DemuxedFrame::H264 { pts, .. } => Some(format!("h264@{pts}")),
            DemuxedFrame::OtherAudio { pts, .. } => Some(format!("audio@{pts}")),
            _ => None,
        }
    }

    /// `ts` demuxed whole and one packet per datagram: the two must agree.
    fn demux_both_ways(ts: &[u8]) -> Vec<DemuxedFrame> {
        let mut demux = TsDemuxer::new(None);
        let one_batch = demux.demux(ts);
        let mut demux = TsDemuxer::new(None);
        let per_packet: Vec<_> = ts.chunks(TS_PACKET_SIZE).flat_map(|pkt| demux.demux(pkt)).collect();
        let labels = |frames: &[DemuxedFrame]| frames.iter().filter_map(switch_label).collect::<Vec<_>>();
        assert_eq!(labels(&one_batch), labels(&per_packet), "one datagram and one packet per datagram");
        one_batch
    }

    /// Packets on `pid` carrying `bytes` with no PES start: the new source's
    /// continuation of a PES it began before the switch. The last one is
    /// padded.
    fn continuation_packets(pid: u16, bytes: &[u8], cc: &mut u8) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in bytes.chunks(184) {
            let mut pkt = vec![TS_SYNC_BYTE, (pid >> 8) as u8 & 0x1F, pid as u8];
            let stuffing = 184 - chunk.len();
            if stuffing == 0 {
                pkt.push(0x10 | (*cc & 0x0F));
            } else {
                pkt.push(0x30 | (*cc & 0x0F));
                pkt.push((stuffing - 1) as u8);
                if stuffing > 1 {
                    pkt.push(0x00);
                    pkt.extend(std::iter::repeat_n(0xFF, stuffing - 2));
                }
            }
            pkt.extend_from_slice(chunk);
            *cc = (*cc + 1) & 0x0F;
            out.extend(pkt);
        }
        out
    }

    /// An H.264 access unit of `len` bytes: an IDR slice filled with `fill`.
    fn idr_au(len: usize, fill: u8) -> Vec<u8> {
        let mut au = vec![0, 0, 0, 1, 0x65];
        au.resize(len, fill);
        au
    }

    /// A switch that keeps the video PID and codec (a PMT version bump, what
    /// `TsContinuityFixer::on_switch` makes) is a clean cut: the old
    /// source's last picture, whole at the switch, comes out *before* the
    /// Discontinuity, and only the new source's pictures after it. It used
    /// to come out after it, completed at the new source's first PES start
    /// (edge#212). Pinned for one datagram and for one packet per datagram.
    #[test]
    fn a_complete_old_picture_precedes_the_discontinuity() {
        use crate::engine::rtmp::ts_mux::TsMuxer;
        let idr: &[u8] = &[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21];
        let p: &[u8] = &[0, 0, 0, 1, 0x41, 0x9A, 0x02, 0x11];
        let mut mux = TsMuxer::new();
        let mut ts = Vec::new();
        let mut push = |mux: &mut TsMuxer, au: &[u8], pts: u64, key: bool| {
            for pkt in mux.mux_video(au, pts, pts, key) {
                ts.extend_from_slice(&pkt);
            }
        };
        push(&mut mux, idr, 900_000, true); // old source: IDR
        push(&mut mux, p, 903_600, false); // old source: its last picture
        mux.set_pmt_version(1); // the switch: same PIDs, same codec
        push(&mut mux, idr, 5_000_000, true); // new source: PAT + PMT v1 ahead
        push(&mut mux, p, 5_003_600, false); // completes the new IDR

        let labels: Vec<_> = demux_both_ways(&ts).iter().filter_map(switch_label).collect();
        assert_eq!(labels, ["h264@900000", "h264@903600", "discontinuity", "h264@5000000"]);
    }

    /// An old picture cut short by the switch — its PES neither reached its
    /// length nor ended in a padded packet — is dropped, and the new
    /// source's packets continuing a PES it began before the switch are
    /// dropped until its first PES start. The two used to be joined into
    /// one picture, stamped with the old one's PTS and handed out after the
    /// Discontinuity: half of each source.
    #[test]
    fn a_truncated_old_picture_is_dropped_not_spliced() {
        use crate::engine::ts_test_fixtures::pes_packets;
        let mut cc = 0;
        let mut ts = build_pat(0x100).to_vec();
        ts.extend(build_pmt(0x100, 0x200, 0x300, 0));
        ts.extend(pes_packets(0x200, 0xE0, &idr_au(400, 0x11), 900_000, &mut cc));
        let cut = pes_packets(0x200, 0xE0, &idr_au(400, 0x22), 903_600, &mut cc);
        assert_eq!(cut.len(), 3 * TS_PACKET_SIZE);
        ts.extend(&cut[..2 * TS_PACKET_SIZE]); // the switch comes before its last packet
        ts.extend(build_pmt(0x100, 0x200, 0x300, 1));
        ts.extend(continuation_packets(0x200, &[0xEE; 300], &mut cc));
        let new = idr_au(400, 0x55);
        ts.extend(pes_packets(0x200, 0xE0, &new, 5_000_000, &mut cc));
        ts.extend(pes_packets(0x200, 0xE0, &idr_au(400, 0x66), 5_003_600, &mut cc));

        let frames = demux_both_ways(&ts);
        let labels: Vec<_> = frames.iter().filter_map(switch_label).collect();
        assert_eq!(labels, ["h264@900000", "discontinuity", "h264@5000000"]);
        let Some(DemuxedFrame::H264 { nalus, .. }) = frames.last() else {
            panic!("the new source's first picture");
        };
        assert_eq!(nalus.concat(), new[4..], "the new source's bytes alone");
    }

    /// A source announcing its next PMT (`current_next_indicator` 0) beside
    /// the one in force is not changing it: the announced section is
    /// ignored and nothing is cut. Read as the table's version, the two
    /// alternated at every repetition and each was cut like a switch, so no
    /// picture in flight across one came out — none of 40 here — and CMAF
    /// passthrough waited for a random-access point at every one. The
    /// source applying it, at `current_next_indicator` 1, is the one
    /// discontinuity.
    #[test]
    fn an_announced_next_pmt_is_no_discontinuity() {
        use crate::engine::ts_test_fixtures::pes_packets;
        let announced = {
            let mut p = build_pmt(0x100, 0x200, 0x300, 1);
            p[10] &= !0x01; // current_next_indicator 0
            let crc = mpeg2_crc32(&p[5..27]);
            p[27..31].copy_from_slice(&crc.to_be_bytes());
            p
        };
        let mut cc = 0;
        let mut ts = build_pat(0x100).to_vec();
        ts.extend(build_pmt(0x100, 0x200, 0x300, 0));
        let mut expected = Vec::new();
        for i in 0..40u64 {
            let pts = 900_000 + i * 3_600;
            let pes = pes_packets(0x200, 0xE0, &idr_au(400, 0x11), pts, &mut cc);
            // The source repeats the table in force and announces the next,
            // inside a picture's PES, as a muxer interleaves its PSI.
            ts.extend(&pes[..TS_PACKET_SIZE]);
            ts.extend(if i % 2 == 0 { announced } else { build_pmt(0x100, 0x200, 0x300, 0) });
            ts.extend(&pes[TS_PACKET_SIZE..]);
            expected.push(format!("h264@{pts}"));
        }
        // The source applies it.
        ts.extend(build_pmt(0x100, 0x200, 0x300, 1));
        ts.extend(pes_packets(0x200, 0xE0, &idr_au(400, 0x22), 1_100_000, &mut cc));
        ts.extend(pes_packets(0x200, 0xE0, &idr_au(400, 0x33), 1_103_600, &mut cc));
        expected.push("discontinuity".to_string());
        expected.push("h264@1100000".to_string());

        let labels: Vec<_> = demux_both_ways(&ts).iter().filter_map(switch_label).collect();
        assert_eq!(labels, expected);
    }

    /// A PAT announcing the next one (`current_next_indicator` 0), naming
    /// another PMT PID for the program, is not the PAT: the demuxer stays on
    /// the program's PMT and nothing is cut. Read as the PAT, it re-pointed
    /// the demuxer at every repetition — a Discontinuity there and back, and
    /// every picture in flight across either lost. The source applying it,
    /// with the PAT in force, is the one discontinuity.
    #[test]
    fn an_announced_pat_is_no_discontinuity() {
        use crate::engine::ts_test_fixtures::{announced, pes_packets};
        let next_pat = announced(build_pat(0x101));
        let mut cc = 0;
        let mut ts = build_pat(0x100).to_vec();
        ts.extend(build_pmt(0x100, 0x200, 0x300, 0));
        let mut expected = Vec::new();
        for i in 0..40u64 {
            let pts = 900_000 + i * 3_600;
            let pes = pes_packets(0x200, 0xE0, &idr_au(400, 0x11), pts, &mut cc);
            // The source repeats the PAT in force and announces the next,
            // inside a picture's PES, as a muxer interleaves its PSI.
            ts.extend(&pes[..TS_PACKET_SIZE]);
            ts.extend(if i % 2 == 0 { next_pat } else { build_pat(0x100) });
            ts.extend(&pes[TS_PACKET_SIZE..]);
            expected.push(format!("h264@{pts}"));
        }
        // The source applies it.
        ts.extend(build_pat(0x101));
        ts.extend(build_pmt(0x101, 0x200, 0x300, 0));
        ts.extend(pes_packets(0x200, 0xE0, &idr_au(400, 0x22), 1_100_000, &mut cc));
        ts.extend(pes_packets(0x200, 0xE0, &idr_au(400, 0x33), 1_103_600, &mut cc));
        expected.push("discontinuity".to_string());
        expected.push("h264@1100000".to_string());

        let labels: Vec<_> = demux_both_ways(&ts).iter().filter_map(switch_label).collect();
        assert_eq!(labels, expected);
    }

    /// The Discontinuity comes out where the PMT that signalled it was:
    /// after the old source's pictures, in a datagram holding nothing after
    /// the PMT too. It used to go at the head of such a datagram, ahead of
    /// the old pictures the same datagram completed.
    #[test]
    fn the_discontinuity_sits_where_the_pmt_was() {
        use crate::engine::ts_test_fixtures::pes_packets;
        let mut cc = 0;
        let mut demux = TsDemuxer::new(None);
        let mut ts = build_pat(0x100).to_vec();
        ts.extend(build_pmt(0x100, 0x200, 0x300, 0));
        ts.extend(pes_packets(0x200, 0xE0, &idr_au(400, 0x11), 900_000, &mut cc));
        let _ = demux.demux(&ts);
        // One datagram: the old source's next picture, which completes the
        // first, then the switch's PMT and nothing after it.
        let mut ts = pes_packets(0x200, 0xE0, &idr_au(400, 0x22), 903_600, &mut cc);
        ts.extend(build_pmt(0x100, 0x200, 0x300, 1));
        let labels: Vec<_> = demux.demux(&ts).iter().filter_map(switch_label).collect();
        assert_eq!(labels, ["h264@900000", "h264@903600", "discontinuity"]);
    }

    /// What a cut keeps: a PES that reached its `PES_packet_length`, or
    /// whose last packet was padded, as a muxer pads the last packet of a
    /// PES — two bytes of padding included, an adaptation field of a flags
    /// byte with no flag set, which was taken for no padding and cost the
    /// picture. One with no length that exactly fills its last packet
    /// cannot be told from one cut short, and is dropped.
    #[test]
    fn a_length_bounded_pes_is_complete_at_the_cut() {
        use crate::engine::ts_test_fixtures::pes_packets;
        // A 14-byte PES header, so 354 bytes of ES fill two packets exactly,
        // and 352 leave two bytes of padding.
        for (es_len, bounded, kept) in
            [(354, true, true), (300, false, true), (352, false, true), (354, false, false)]
        {
            let mut cc = 0;
            let mut ts = build_pat(0x100).to_vec();
            ts.extend(build_pmt(0x100, 0x200, 0x300, 0));
            ts.extend(pes_packets(0x200, 0xE0, &idr_au(400, 0x11), 900_000, &mut cc));
            let mut last = pes_packets(0x200, 0xE0, &idr_au(es_len, 0x22), 903_600, &mut cc);
            assert_eq!(last.len(), 2 * TS_PACKET_SIZE);
            if es_len == 352 {
                assert_eq!(&last[188 + 4..188 + 6], &[1, 0], "af_len 1, flags 0: two bytes of padding");
            }
            if !bounded {
                last[8..10].copy_from_slice(&[0, 0]); // PES_packet_length 0
            }
            ts.extend(last);
            ts.extend(build_pmt(0x100, 0x200, 0x300, 1));
            ts.extend(pes_packets(0x200, 0xE0, &idr_au(400, 0x55), 5_000_000, &mut cc));
            ts.extend(pes_packets(0x200, 0xE0, &idr_au(400, 0x66), 5_003_600, &mut cc));
            let labels: Vec<_> = demux_both_ways(&ts).iter().filter_map(switch_label).collect();
            let want: &[&str] = if kept {
                &["h264@900000", "h264@903600", "discontinuity", "h264@5000000"]
            } else {
                &["h264@900000", "discontinuity", "h264@5000000"]
            };
            assert_eq!(labels, want, "{es_len} bytes, bounded {bounded}");
        }
    }

    /// The old source's audio closes at the switch: every whole AU it sent
    /// comes out before the Discontinuity, its last PES's group included,
    /// which used to wait for the new source's first PES start and come out
    /// after it. The new source's bytes continuing a PES begun before the
    /// switch are not framed: they carry no PTS of their own, and were
    /// framed on the old source's.
    #[test]
    fn old_audio_closes_before_the_discontinuity() {
        const P0: u64 = 900_000;
        let pmt = |version: u8| {
            let mut pmt = build_pmt(0x100, 0x200, 0x300, version);
            pmt[22] = 0x03; // MP2
            let crc = mpeg2_crc32(&pmt[5..27]);
            pmt[27..31].copy_from_slice(&crc.to_be_bytes());
            pmt
        };
        let mut cc = 0;
        let mut ts = build_pat(0x100).to_vec();
        ts.extend(pmt(0));
        ts.extend(audio_pes_packets(&[mp2(0x10), mp2(0x11)].concat(), P0, &mut cc));
        ts.extend(audio_pes_packets(&[mp2(0x12), mp2(0x13)].concat(), P0 + 2 * 2160, &mut cc));
        ts.extend(pmt(1));
        let mut tail = mp2(0x77)[400..].to_vec();
        tail.extend(mp2(0x78));
        ts.extend(continuation_packets(0x300, &tail, &mut cc));
        let new = [mp2(0x20), mp2(0x21)].concat();
        ts.extend(audio_pes_packets(&new, 5_000_000, &mut cc));
        ts.extend(audio_pes_packets(&mp2(0x22), 5_004_320, &mut cc));

        let frames = demux_both_ways(&ts);
        let labels: Vec<_> = frames.iter().filter_map(switch_label).collect();
        let want = [format!("audio@{P0}"), format!("audio@{}", P0 + 4320), "discontinuity".into(), "audio@5000000".into()];
        assert_eq!(labels, want);
        let Some(DemuxedFrame::OtherAudio { data, .. }) = frames.last() else {
            panic!("the new source's first group");
        };
        assert!(*data == new, "the new source's frames alone");
    }

    /// Build a 188-byte PMT TS packet declaring one H.264 video PID and
    /// one private-data audio PID with a single ES descriptor of `tag` /
    /// `payload`. Used to exercise the DVB AC-3 / E-AC-3 / Opus routing
    /// in `parse_pmt`.
    fn build_pmt_private_audio(
        pmt_pid: u16,
        video_pid: u16,
        audio_pid: u16,
        desc_tag: u8,
        desc_payload: &[u8],
    ) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40 | (((pmt_pid >> 8) as u8) & 0x1F);
        pkt[2] = (pmt_pid & 0xFF) as u8;
        pkt[3] = 0x10;
        pkt[4] = 0x00;
        let desc_total = 2 + desc_payload.len();
        // header(9) + program_info_len(2) + video ES(5) + audio ES(5 + desc) + CRC(4)
        let section_length = 9 + 5 + (5 + desc_total) + 4;
        pkt[5] = 0x02;
        pkt[6] = 0xB0 | (((section_length >> 8) as u8) & 0x0F);
        pkt[7] = (section_length & 0xFF) as u8;
        pkt[8] = 0x00;
        pkt[9] = 0x01;
        pkt[10] = 0xC1;
        pkt[11] = 0x00;
        pkt[12] = 0x00;
        pkt[13] = 0xE0 | (((video_pid >> 8) as u8) & 0x1F);
        pkt[14] = (video_pid & 0xFF) as u8;
        pkt[15] = 0xF0;
        pkt[16] = 0x00;
        // Video ES — H.264.
        pkt[17] = 0x1B;
        pkt[18] = 0xE0 | (((video_pid >> 8) as u8) & 0x1F);
        pkt[19] = (video_pid & 0xFF) as u8;
        pkt[20] = 0xF0;
        pkt[21] = 0x00;
        // Audio ES — stream_type 0x06 (private_data) + descriptor.
        pkt[22] = STREAM_TYPE_PRIVATE;
        pkt[23] = 0xE0 | (((audio_pid >> 8) as u8) & 0x1F);
        pkt[24] = (audio_pid & 0xFF) as u8;
        pkt[25] = 0xF0 | (((desc_total >> 8) as u8) & 0x0F);
        pkt[26] = (desc_total & 0xFF) as u8;
        pkt[27] = desc_tag;
        pkt[28] = desc_payload.len() as u8;
        for (i, b) in desc_payload.iter().enumerate() {
            pkt[29 + i] = *b;
        }
        let crc_end = 27 + desc_total;
        let crc = mpeg2_crc32(&pkt[5..crc_end]);
        pkt[crc_end] = (crc >> 24) as u8;
        pkt[crc_end + 1] = (crc >> 16) as u8;
        pkt[crc_end + 2] = (crc >> 8) as u8;
        pkt[crc_end + 3] = crc as u8;
        pkt
    }

    #[test]
    fn surfaces_pmt_announced_scte35_section() {
        let mut mux = crate::engine::rtmp::ts_mux::TsMuxer::new();
        mux.set_scte35_stream(0x01fc);
        let section = crate::engine::scte35_encode::build_splice_insert_section(
            &crate::engine::st2110::scte104::Scte104Message {
                opcode: crate::engine::st2110::scte104::SpliceOpcode::SpliceStartNormal,
                splice_event_id: Some(7), pre_roll_ms: Some(500),
                break_duration_ms: None, auto_return: None, protocol_version: 0,
            },
            90_000,
        );
        let wire: Vec<u8> = mux.mux_scte35(&section).into_iter().flatten().collect();
        let frames = TsDemuxer::new(None).demux(&wire);
        assert!(frames.iter().any(|f| matches!(f, DemuxedFrame::Scte35(s) if s == &section)));
    }

    /// DVB AC-3 sources signal `stream_type = 0x06` plus an AC-3 descriptor
    /// (tag `0x6A`). The demuxer must recognise the descriptor, route the
    /// PID into `audio_pid`, and synthesise the ATSC `0x81` marker on the
    /// PES assembler so `parse_pes` lands the PES on the OtherAudio path
    /// (where libavcodec decodes AC-3). Reproduces Bug A from
    /// `testbed/quality/display-tests/DISPLAY_QUALITY_REPORT.md`.
    #[test]
    fn dvb_ac3_descriptor_routes_audio_pid() {
        let mut demux = TsDemuxer::new(None);
        let _ = demux.demux(&build_pat(0x100));
        // AC-3 descriptor body is opaque to routing — any 1-byte payload
        // satisfies the `length >= 0` requirement.
        let pmt = build_pmt_private_audio(0x100, 0x200, 0x300, 0x6A, &[0x40]);
        let _ = demux.demux(&pmt);
        assert_eq!(demux.audio_pid, Some(0x300), "DVB AC-3 PID must be locked");
        let assembler = demux
            .pes_assemblers
            .get(&0x300)
            .expect("PES assembler must exist for DVB AC-3 PID");
        assert_eq!(
            assembler.stream_type, 0x81,
            "DVB AC-3 must surface to parse_pes as ATSC-style 0x81 stream_type",
        );
    }

    /// E-AC-3 carriage uses descriptor tag `0x7A`. Symmetric to the AC-3
    /// case: the demuxer must synthesise `0x87` so `parse_pes` lands the
    /// PES on the existing E-AC-3 OtherAudio arm.
    #[test]
    fn dvb_eac3_descriptor_routes_audio_pid() {
        let mut demux = TsDemuxer::new(None);
        let _ = demux.demux(&build_pat(0x100));
        let pmt = build_pmt_private_audio(0x100, 0x200, 0x300, 0x7A, &[0x00]);
        let _ = demux.demux(&pmt);
        assert_eq!(demux.audio_pid, Some(0x300));
        let assembler = demux.pes_assemblers.get(&0x300).expect("E-AC-3 PID");
        assert_eq!(assembler.stream_type, 0x87);
    }

    /// E-AC-3 signalled ONLY via a registration descriptor (`0x05` with
    /// `"EAC3"` — what ffmpeg's mpegts muxer and the flow assembler's
    /// descriptor copy-through emit) must route exactly like the DVB
    /// `0x7A` flavour. The pre-fix parser recognised only `Opus` /
    /// `AC-4` registration identifiers, so the display path was silent
    /// (no audio PID, no meter levels) on every such source
    /// (2026-06-11, S4 / France-mux Take).
    #[test]
    fn registration_eac3_descriptor_routes_audio_pid() {
        let mut demux = TsDemuxer::new(None);
        let _ = demux.demux(&build_pat(0x100));
        let pmt = build_pmt_private_audio(0x100, 0x200, 0x300, 0x05, b"EAC3");
        let _ = demux.demux(&pmt);
        assert_eq!(demux.audio_pid, Some(0x300), "reg-EAC3 PID must be locked");
        let assembler = demux.pes_assemblers.get(&0x300).expect("reg-EAC3 PID");
        assert_eq!(assembler.stream_type, 0x87);
    }

    /// A PMT section spanning two TS packets must reassemble and parse
    /// in full. The pre-fix packet-level parser truncated at 188 bytes,
    /// so ES entries in the continuation packet — the audio on every
    /// real broadcast MPTS with fat descriptor loops — were never
    /// discovered.
    #[test]
    fn multi_packet_pmt_reassembles_and_discovers_audio() {
        // Build a PMT section: video ES with a fat (170-byte) descriptor
        // loop pushing the audio ES entry into the second TS packet.
        let video_pid: u16 = 0x200;
        let audio_pid: u16 = 0x300;
        let fat = vec![0xEEu8; 168]; // descriptor body
        let mut es_loop: Vec<u8> = Vec::new();
        es_loop.extend_from_slice(&[
            0x1B,
            0xE0 | ((video_pid >> 8) as u8 & 0x1F),
            (video_pid & 0xFF) as u8,
            0xF0 | (((fat.len() + 2) >> 8) as u8 & 0x0F),
            ((fat.len() + 2) & 0xFF) as u8,
            0x0E, // maximum_bitrate descriptor tag (opaque to routing)
            fat.len() as u8,
        ]);
        es_loop.extend_from_slice(&fat);
        es_loop.extend_from_slice(&[
            STREAM_TYPE_PRIVATE,
            0xE0 | ((audio_pid >> 8) as u8 & 0x1F),
            (audio_pid & 0xFF) as u8,
            0xF0,
            0x03, // es_info_length = 3
            0x7A, // DVB E-AC-3 descriptor
            0x01,
            0x00,
        ]);
        let section_length = 9 + es_loop.len() + 4;
        let mut section: Vec<u8> = vec![
            0x02,
            0xB0 | ((section_length >> 8) as u8 & 0x0F),
            (section_length & 0xFF) as u8,
            0x00,
            0x01, // program 1
            0xC1,
            0x00,
            0x00,
            0xE0 | ((video_pid >> 8) as u8 & 0x1F),
            (video_pid & 0xFF) as u8, // PCR PID
            0xF0,
            0x00,
        ];
        section.extend_from_slice(&es_loop);
        let crc = mpeg2_crc32(&section);
        section.extend_from_slice(&crc.to_be_bytes());
        assert!(
            section.len() > 184,
            "test PMT must exceed one TS packet to exercise reassembly"
        );

        // Split into PUSI + continuation TS packets on PID 0x100.
        let mut pkt1 = [0xFFu8; TS_PACKET_SIZE];
        pkt1[0] = TS_SYNC_BYTE;
        pkt1[1] = 0x40 | 0x01; // PUSI, PID 0x100
        pkt1[2] = 0x00;
        pkt1[3] = 0x10;
        pkt1[4] = 0x00; // pointer_field
        let first_len = TS_PACKET_SIZE - 5;
        pkt1[5..].copy_from_slice(&section[..first_len]);
        let mut pkt2 = [0xFFu8; TS_PACKET_SIZE];
        pkt2[0] = TS_SYNC_BYTE;
        pkt2[1] = 0x01; // continuation, PID 0x100
        pkt2[2] = 0x00;
        pkt2[3] = 0x11;
        let rest = &section[first_len..];
        pkt2[4..4 + rest.len()].copy_from_slice(rest);

        let mut demux = TsDemuxer::new(None);
        let _ = demux.demux(&build_pat(0x100));
        let _ = demux.demux(&pkt1);
        assert_eq!(
            demux.audio_pid, None,
            "audio must not resolve from a truncated first packet"
        );
        let _ = demux.demux(&pkt2);
        assert_eq!(demux.video_pid, Some(video_pid));
        assert_eq!(
            demux.audio_pid,
            Some(audio_pid),
            "audio ES in the continuation packet must be discovered"
        );
        assert_eq!(
            demux.pes_assemblers.get(&audio_pid).unwrap().stream_type,
            0x87,
            "descriptor-resolved E-AC-3 must survive reassembly"
        );
    }

    /// Opus reg descriptor (tag `0x05` with `Opus` identifier) keeps the
    /// `stream_type = 0x06` marker — its parse_pes arm gates on
    /// `STREAM_TYPE_PRIVATE if Some(pid) == self.audio_pid`.
    #[test]
    fn opus_registration_descriptor_routes_audio_pid() {
        let mut demux = TsDemuxer::new(None);
        let _ = demux.demux(&build_pat(0x100));
        let pmt = build_pmt_private_audio(0x100, 0x200, 0x300, 0x05, b"Opus");
        let _ = demux.demux(&pmt);
        assert_eq!(demux.audio_pid, Some(0x300));
        let assembler = demux.pes_assemblers.get(&0x300).expect("Opus PID");
        assert_eq!(assembler.stream_type, STREAM_TYPE_PRIVATE);
    }

    /// DVB AC-4 carriage uses descriptor tag `0xAC` (ETSI TS 101 154
    /// § 5.7 / ATSC A/342-2 § 6.2). The demuxer must synthesise the
    /// internal `SYNTHETIC_STREAM_TYPE_AC4` (0xAC) marker so `parse_pes`
    /// routes the PES through the OtherAudio passthrough path.
    #[test]
    fn dvb_ac4_descriptor_routes_audio_pid() {
        let mut demux = TsDemuxer::new(None);
        let _ = demux.demux(&build_pat(0x100));
        let pmt = build_pmt_private_audio(0x100, 0x200, 0x300, 0xAC, &[0x00, 0x00, 0x00]);
        let _ = demux.demux(&pmt);
        assert_eq!(demux.audio_pid, Some(0x300), "DVB AC-4 PID must be locked");
        let assembler = demux
            .pes_assemblers
            .get(&0x300)
            .expect("PES assembler must exist for DVB AC-4 PID");
        assert_eq!(
            assembler.stream_type, SYNTHETIC_STREAM_TYPE_AC4,
            "DVB AC-4 must surface to parse_pes as synthetic 0xAC stream_type",
        );
    }

    /// AC-4 may also be signalled via the registration descriptor
    /// (tag `0x05`) with `AC-4` as the format_identifier. Same routing
    /// outcome as the dedicated 0xAC tag.
    #[test]
    fn ac4_registration_descriptor_routes_audio_pid() {
        let mut demux = TsDemuxer::new(None);
        let _ = demux.demux(&build_pat(0x100));
        let pmt = build_pmt_private_audio(0x100, 0x200, 0x300, 0x05, b"AC-4");
        let _ = demux.demux(&pmt);
        assert_eq!(demux.audio_pid, Some(0x300));
        let assembler = demux.pes_assemblers.get(&0x300).expect("AC-4 PID");
        assert_eq!(assembler.stream_type, SYNTHETIC_STREAM_TYPE_AC4);
    }

    /// Private streams without a recognised audio descriptor must NOT be
    /// surfaced to the audio path — that's where the legacy demuxer's
    /// "AC-3 silent on display" symptom came from when an unknown
    /// private-data stream sat next to an AAC PID.
    #[test]
    fn private_stream_without_audio_descriptor_is_ignored() {
        let mut demux = TsDemuxer::new(None);
        let _ = demux.demux(&build_pat(0x100));
        // Unknown descriptor tag — nothing on the audio path should fire.
        let pmt = build_pmt_private_audio(0x100, 0x200, 0x300, 0x52, &[0x00]);
        let _ = demux.demux(&pmt);
        assert_eq!(
            demux.audio_pid, None,
            "private stream without AC-3/E-AC-3/Opus descriptor must not be routed",
        );
    }

    #[test]
    fn test_pts_parsing() {
        // PTS = 0 encoded as: 0010_xxx1 xxxx_xxxx xxxx_xxx1 xxxx_xxxx xxxx_xxx1
        let data = [0x21, 0x00, 0x01, 0x00, 0x01];
        let pts = parse_pts(&data);
        assert_eq!(pts, 0);

        // PTS = 90000 (1 second at 90kHz)
        // 90000 = 0x15F90
        // Spread into 5 bytes with marker bits
        let pts_val: u64 = 90000;
        let b0 = (0x20 | ((pts_val >> 29) & 0x0E) as u8) | 0x01;
        let b1 = ((pts_val >> 22) & 0xFF) as u8;
        let b2 = (((pts_val >> 14) & 0xFE) as u8) | 0x01;
        let b3 = ((pts_val >> 7) & 0xFF) as u8;
        let b4 = (((pts_val & 0x7F) << 1) as u8) | 0x01;
        let encoded = [b0, b1, b2, b3, b4];
        let decoded = parse_pts(&encoded);
        assert_eq!(decoded, 90000);
    }

    // ── Audio removed from the PMT ──

    /// The program's PMT at `version` on PID 0x100, PCR on the video PID
    /// 0x200, carrying `es` (`(stream_type, pid)`).
    fn pmt_packets(version: u8, es: &[(u8, u16)]) -> Vec<u8> {
        use crate::engine::ts_test_fixtures::{packetize_sections, pmt_section};
        let es: Vec<(u8, u16, &[u8])> = es.iter().map(|&(st, pid)| (st, pid, &[][..])).collect();
        let sec = pmt_section(1, version, 0x200, &[], &es);
        packetize_sections(0x100, &[&sec], version).concat()
    }

    /// Every `Aac` frame `ts` demuxes to, as `(pts, ES bytes)`.
    fn aac_frames(demux: &mut TsDemuxer, ts: &[u8]) -> Vec<(u64, Vec<u8>)> {
        ts.chunks(TS_PACKET_SIZE)
            .flat_map(|p| demux.demux(p))
            .filter_map(|f| match f {
                DemuxedFrame::Aac { data, pts, .. } => Some((pts, data)),
                _ => None,
            })
            .collect()
    }

    /// A PMT update that drops the program's audio lets go of the track:
    /// the demuxer names no audio track, demuxes nothing more off the old
    /// PID and holds none of its bytes, and a later PMT bringing audio back
    /// is picked up afresh. It kept the old PID, its framer and its
    /// assembler, so a consumer went on reporting and expecting a track the
    /// PMT no longer carried, and the stale PID's packets were still
    /// demuxed as that track.
    #[test]
    fn a_pmt_that_drops_the_audio_lets_go_of_the_track() {
        const P0: u64 = 900_000;
        let mut demux = TsDemuxer::new(None);
        let mut cc = 0;
        let mut ts = build_pat(0x100).to_vec();
        ts.extend(pmt_packets(0, &[(0x1B, 0x200), (0x0F, 0x300)]));
        ts.extend(audio_pes_packets(&adts(300, 0x11), P0, &mut cc));
        assert_eq!(aac_frames(&mut demux, &ts).len(), 1);
        assert_eq!(demux.audio_track(), Some((0x300, 0x0F)));

        // The head of a frame is in the framer when the audio goes.
        let head = audio_pes_packets(&adts(300, 0x22), P0 + 1920, &mut cc);
        assert!(aac_frames(&mut demux, &head[..TS_PACKET_SIZE]).is_empty());
        let frames = aac_frames(&mut demux, &pmt_packets(1, &[(0x1B, 0x200)]));
        assert!(frames.is_empty());
        assert_eq!(demux.audio_track(), None, "no audio track once the PMT drops it");
        assert_eq!(demux.audio_pid(), None);
        assert!(demux.audio_au.is_none(), "no framer held for the old PID");
        assert!(!demux.pes_assemblers.contains_key(&0x300), "nor its assembler");

        // Whatever still comes on the old PID is no audio track's.
        let mut stale = head[TS_PACKET_SIZE..].to_vec();
        stale.extend(audio_pes_packets(&adts(300, 0x33), P0 + 2 * 1920, &mut cc));
        assert!(aac_frames(&mut demux, &stale).is_empty(), "nothing demuxed off the dropped PID");

        // Audio back on the same PID: a new track, its first frame whole,
        // nothing of the old one glued on.
        let mut back = pmt_packets(2, &[(0x1B, 0x200), (0x0F, 0x300)]);
        let tail = audio_pes_packets(&adts(300, 0x44), P0 + 3 * 1920, &mut cc);
        back.extend_from_slice(&tail[TS_PACKET_SIZE..]);
        back.extend(audio_pes_packets(&adts(320, 0x55), P0 + 4 * 1920, &mut cc));
        let frames = aac_frames(&mut demux, &back);
        assert_eq!(demux.audio_track(), Some((0x300, 0x0F)), "the returning audio is picked up");
        assert_eq!(frames.len(), 1, "a PES's tail without its head is no frame: {frames:?}");
        assert_eq!(frames[0], (P0 + 4 * 1920, adts(320, 0x55)[7..].to_vec()));
    }

    /// Audio dropped from a PMT that moves the video onto the old audio PID:
    /// the video keeps the assembler it took the PID with.
    #[test]
    fn dropping_the_audio_keeps_a_video_moved_onto_its_pid() {
        let mut demux = TsDemuxer::new(None);
        let mut ts = build_pat(0x100).to_vec();
        ts.extend(pmt_packets(0, &[(0x1B, 0x200), (0x0F, 0x300)]));
        ts.extend(pmt_packets(1, &[(0x24, 0x300)]));
        let _ = demux.demux(&ts);
        assert_eq!(demux.audio_track(), None);
        assert_eq!(demux.video_pid(), Some(0x300));
        assert_eq!(demux.pes_assemblers.get(&0x300).map(|a| a.stream_type), Some(0x24));
    }

    /// A PMT update that drops the video or the SCTE-35 lets go of that PID
    /// too: nothing more is demuxed off it, and a later PMT listing it again
    /// picks it up afresh. Both PIDs stayed selected, so the display overlay
    /// went on naming the old video PID and anything still arriving on the
    /// two PIDs was demuxed as the programme's video and cues.
    #[test]
    fn a_pmt_that_drops_the_video_or_the_cues_lets_go_of_their_pids() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pes_packets};
        let idr = |fill: u8| -> Vec<u8> {
            let mut au = vec![0, 0, 0, 1, 0x65];
            au.extend(std::iter::repeat_n(fill, 300));
            au
        };
        let cue = crate::engine::scte35_encode::build_splice_insert_section(
            &crate::engine::st2110::scte104::Scte104Message {
                opcode: crate::engine::st2110::scte104::SpliceOpcode::SpliceStartNormal,
                splice_event_id: Some(7),
                pre_roll_ms: Some(500),
                break_duration_ms: None,
                auto_return: None,
                protocol_version: 0,
            },
            90_000,
        );
        let cue_packets = |cc: u8| packetize_sections(0x1FC, &[&cue], cc).concat();
        let video_pes = |fill: u8, pts: u64, cc: &mut u8| pes_packets(0x200, 0xE0, &idr(fill), pts, cc);
        let counts = |frames: &[DemuxedFrame]| {
            let video = frames.iter().filter(|f| matches!(f, DemuxedFrame::H264 { .. })).count();
            let cues = frames.iter().filter(|f| matches!(f, DemuxedFrame::Scte35(_))).count();
            (video, cues)
        };
        let all = [(0x1B, 0x200), (0x0F, 0x300), (0x86, 0x1FC)];
        let mut demux = TsDemuxer::new(None);
        let mut vcc = 0;
        let mut ts = build_pat(0x100).to_vec();
        ts.extend(pmt_packets(0, &all));
        ts.extend(video_pes(0x11, 900_000, &mut vcc));
        ts.extend(video_pes(0x22, 903_600, &mut vcc));
        ts.extend(cue_packets(0));
        let (video, cues) = counts(&demux.demux(&ts));
        assert!(video >= 1 && cues == 1, "{video} pictures, {cues} cues");
        assert_eq!(demux.video_pid(), Some(0x200));

        // The PMT drops both. The picture whole before it is the old PMT's
        // last, and comes out ahead of the discontinuity its version change
        // makes (edge#212); nothing comes after.
        let mut ts = pmt_packets(1, &[(0x0F, 0x300)]);
        ts.extend(video_pes(0x33, 907_200, &mut vcc));
        ts.extend(video_pes(0x44, 910_800, &mut vcc));
        ts.extend(cue_packets(1));
        let frames = demux.demux(&ts);
        let cut = frames.iter().position(|f| matches!(f, DemuxedFrame::Discontinuity)).expect("cut");
        let before = &frames[..cut];
        assert!(matches!(before, [DemuxedFrame::H264 { pts: 903_600, .. }]), "the last picture first");
        assert_eq!(counts(&frames[cut + 1..]), (0, 0), "nothing off the dropped PIDs");
        assert_eq!(demux.video_pid(), None);
        assert!(!demux.pes_assemblers.contains_key(&0x200));
        assert_eq!(demux.audio_track(), Some((0x300, 0x0F)), "the audio is untouched");

        // Listed again: picked up afresh.
        let mut ts = pmt_packets(2, &all);
        ts.extend(video_pes(0x55, 914_400, &mut vcc));
        ts.extend(video_pes(0x66, 918_000, &mut vcc));
        ts.extend(cue_packets(2));
        let (video, cues) = counts(&demux.demux(&ts));
        assert!(video >= 1 && cues == 1, "{video} pictures, {cues} cues");
        assert_eq!(demux.video_pid(), Some(0x200));
    }

    /// A PMT section damaged in transit — its CRC_32 does not check — is not
    /// acted on, as the transcode stages act on none: here the damage leaves
    /// its ES loop without the video. Parsed, it let go of the video (and the
    /// access unit in flight), and the next good PMT brought it back as a new
    /// track with its parameter sets forgotten. Lost packets do it too: the
    /// assembler checks no continuity, so a PMT spanning packets that loses
    /// one completes from whatever comes next.
    #[test]
    fn a_damaged_pmt_is_not_acted_on() {
        let both = [(0x1B, 0x200), (0x0F, 0x300)];
        let mut demux = TsDemuxer::new(None);
        let mut ts = build_pat(0x100).to_vec();
        ts.extend(pmt_packets(0, &both));
        let _ = demux.demux(&ts);
        assert_eq!(demux.video_pid(), Some(0x200));

        // Version 1, the video's stream_type damaged: the ES loop starts 12
        // bytes into the section, which starts after the pointer_field.
        let mut damaged = pmt_packets(1, &both);
        assert_eq!(damaged[5 + 12], 0x1B);
        damaged[5 + 12] = 0x99;
        let _ = demux.demux(&damaged);
        assert_eq!(demux.video_pid(), Some(0x200), "the video stays selected");
        assert!(demux.pes_assemblers.contains_key(&0x200), "with its assembler");
        assert_eq!(demux.audio_track(), Some((0x300, 0x0F)));

        // An intact PMT that drops the video still lets go of it.
        let _ = demux.demux(&pmt_packets(2, &[(0x0F, 0x300)]));
        assert_eq!(demux.video_pid(), None);
    }

    // ── Audio AUs across PES boundaries ──

    /// PAT + PMT with one H.264 video PID and an audio PID of `audio_st`.
    fn pat_pmt_with_audio(audio_st: u8) -> Vec<u8> {
        let mut pmt = build_pmt(0x100, 0x200, 0x300, 0);
        pmt[22] = audio_st;
        let crc = mpeg2_crc32(&pmt[5..27]);
        pmt[27..31].copy_from_slice(&crc.to_be_bytes());
        let mut ts = build_pat(0x100).to_vec();
        ts.extend_from_slice(&pmt);
        ts
    }

    /// TS packets of one audio PES on PID 0x300 carrying `es` with `pts`.
    fn audio_pes_packets(es: &[u8], pts: u64, cc: &mut u8) -> Vec<u8> {
        crate::engine::ts_test_fixtures::pes_packets(0x300, 0xC0, es, pts, cc)
    }

    /// An AAC-LC 48 kHz stereo ADTS frame of `len` bytes, body `fill`.
    fn adts(len: usize, fill: u8) -> Vec<u8> {
        let mut f = vec![fill; len];
        f[0] = 0xFF;
        f[1] = 0xF1;
        f[2] = (1 << 6) | (3 << 2);
        f[3] = (2 << 6) | ((len >> 11) as u8 & 0x03);
        f[4] = (len >> 3) as u8;
        f[5] = ((len as u8) << 5) | 0x1F;
        f[6] = 0xFC;
        f
    }

    /// An MPEG-1 layer II 48 kHz 192 kbps stereo frame (576 bytes), body
    /// `fill`.
    fn mp2(fill: u8) -> Vec<u8> {
        let mut f = vec![fill; 576];
        f[..4].copy_from_slice(&[0xFF, 0xFD, 0xA4, 0x04]);
        f
    }

    /// An ADTS frame that straddles two PES — its head in one, its tail
    /// opening the next — is demuxed whole, and so is every frame after
    /// it, each at its own presentation time. The per-PES walk stopped at
    /// the first byte of each PES that was not a sync word: the straddling
    /// frame and the whole next PES were lost, on every path that decodes
    /// through this demuxer (display, SDI, CMAF, RTMP, WebRTC, ST 2110-30).
    /// A PCE-signalled AAC stream (channel_configuration 0, ISDB-T 1seg):
    /// the configuration a raw-AAC writer needs exists only once a frame has
    /// opened with its program_config_element — until then the layout is
    /// pending — and is kept from frame to frame after it, the frames
    /// without a PCE included; the frames themselves are handed out as they
    /// came, PCE and all.
    #[test]
    fn a_pce_signalled_stream_has_its_configuration_from_its_first_pce() {
        use crate::engine::ts_test_fixtures::{aac_program_ts, pce_signalled_adts, sine_aac_lc_frames};
        let adts = pce_signalled_adts(&sine_aac_lc_frames(), 5, 12);
        let mut demux = TsDemuxer::new(None);
        let mut seen = Vec::new();
        for pkt in aac_program_ts(&adts).chunks(TS_PACKET_SIZE) {
            for f in demux.demux(pkt) {
                if let DemuxedFrame::Aac { data, .. } = f {
                    seen.push((data[0] >> 5 == 5, demux.aac_layout_pending(), demux.cached_aac_specific_config()));
                }
            }
        }
        assert_eq!(seen.len(), 25);
        assert_eq!(demux.cached_aac_config(), Some((1, 3, 0)));
        let opens_with_pce: Vec<usize> = (0..seen.len()).filter(|&i| seen[i].0).collect();
        assert_eq!(opens_with_pce, [5, 17], "the frames keep their PCE");
        for (i, (_, pending, cfg)) in seen.iter().enumerate().take(5) {
            assert_eq!((*pending, cfg), (Some(3), &None), "frame {i}: the layout is not known yet");
        }
        for (i, (_, pending, cfg)) in seen.iter().enumerate().skip(5) {
            let cfg = cfg.as_ref().unwrap_or_else(|| panic!("frame {i}: no configuration"));
            assert_eq!(*pending, None);
            assert_eq!((cfg.ch_cfg, cfg.channels()), (0, 2), "frame {i}: the PCE's one channel pair");
            assert_eq!(&cfg.audio_specific_config()[..2], [0x11, 0x80]);
        }
    }

    /// A PCE-signalled track that leaves the PMT, or is replaced by one on
    /// another PID, takes its layout with it: the next track, signalled the
    /// same way at the same profile and rate, waits for a PCE of its own —
    /// `aac_layout_pending`, and no configuration to build a header or a
    /// decoder from — however alike its headers are. The old track's PCE
    /// survived both (it was cleared only when the header's profile, rate
    /// or channel configuration changed), so RTMP passthrough sent a
    /// sequence header with the old layout and a re-encode decoded the new
    /// track with it until the new track's first PCE.
    #[test]
    fn a_new_pce_signalled_track_waits_for_its_own_layout() {
        use crate::engine::ts_test_fixtures::{pce_signalled_adts, pes_packets, sine_aac_lc_frames};
        const P0: u64 = 900_000;
        let sine = sine_aac_lc_frames();
        let with_pce = pce_signalled_adts(&sine[..3], 0, 1);
        let without = pce_signalled_adts(&sine[..3], 3, 1);
        let state = |demux: &TsDemuxer| (demux.aac_layout_pending(), demux.cached_aac_specific_config().is_some());
        for moved in [false, true] {
            let mut demux = TsDemuxer::new(None);
            let mut cc = 0;
            let mut ts = build_pat(0x100).to_vec();
            ts.extend(pmt_packets(0, &[(0x1B, 0x200), (0x0F, 0x300)]));
            ts.extend(audio_pes_packets(&with_pce, P0, &mut cc));
            assert_eq!(aac_frames(&mut demux, &ts).len(), 3);
            assert_eq!(state(&demux), (None, true), "moved {moved}: the first track's layout");
            let (pid, back) = if moved {
                // Straight onto another PID.
                (0x301, pmt_packets(1, &[(0x1B, 0x200), (0x0F, 0x301)]))
            } else {
                // Gone from the PMT, then back.
                assert!(aac_frames(&mut demux, &pmt_packets(1, &[(0x1B, 0x200)])).is_empty());
                (0x300, pmt_packets(2, &[(0x1B, 0x200), (0x0F, 0x300)]))
            };
            let mut back = back;
            let mut cc2 = 0;
            back.extend(pes_packets(pid, 0xC0, &without, P0 + 6 * 1920, &mut cc2));
            assert_eq!(aac_frames(&mut demux, &back).len(), 3, "moved {moved}");
            assert_eq!(demux.cached_aac_config(), Some((1, 3, 0)), "moved {moved}: the same header");
            assert_eq!(state(&demux), (Some(3), false), "moved {moved}: the new track's layout is not known yet");
        }
    }

    /// Each `Aac` frame carries the configuration its own header names,
    /// however many frames one `demux` call hands out: across a switch from
    /// 48 kHz to 44.1 kHz in one chunk, the frames before it say 48 kHz,
    /// though the demuxer's cache already says 44.1 when the call returns —
    /// which is what a consumer reading the cache after the chunk took for
    /// all of them.
    #[cfg(feature = "fdk-aac")]
    #[test]
    fn each_aac_frame_carries_its_own_configuration() {
        use crate::engine::ts_test_fixtures::{aac_program_ts_timed, rate_switch_frames};
        let (frames, first) = rate_switch_frames(10);
        let refs: Vec<(u64, &[u8])> = frames.iter().map(|(pts, f)| (*pts, f.as_slice())).collect();
        let mut demux = TsDemuxer::new(None);
        let out = demux.demux(&aac_program_ts_timed(&refs));
        let rates: Vec<u8> = out
            .iter()
            .filter_map(|f| match f {
                DemuxedFrame::Aac { config, .. } => Some(config.as_ref().expect("a configuration").sr_idx),
                _ => None,
            })
            .collect();
        assert_eq!(rates.len(), frames.len());
        assert!(rates[..first].iter().all(|&r| r == 3), "48 kHz before the switch: {rates:?}");
        assert!(rates[first..].iter().all(|&r| r == 4), "44.1 kHz after it: {rates:?}");
        assert_eq!(demux.cached_aac_config().map(|c| c.1), Some(4), "the cache is the newest frame's");
    }

    #[test]
    fn an_adts_frame_straddling_two_pes_is_demuxed_with_the_rest() {
        const P0: u64 = 900_000;
        let frames: Vec<Vec<u8>> = (0..7).map(|k| adts(300 + 10 * k, 0x11 * (k as u8 + 1))).collect();
        let es: Vec<u8> = frames.concat();
        // PES 1: frames 0-2 and the head of 3; PES 2: the tail of 3, 4, 5;
        // PES 3: frame 6.
        let cut1 = frames[..3].iter().map(|f| f.len()).sum::<usize>() + 100;
        let cut2 = frames[..6].iter().map(|f| f.len()).sum::<usize>();
        let mut ts = pat_pmt_with_audio(0x0F);
        let mut cc = 0;
        ts.extend(audio_pes_packets(&es[..cut1], P0, &mut cc));
        ts.extend(audio_pes_packets(&es[cut1..cut2], P0 + 4 * 1920, &mut cc));
        ts.extend(audio_pes_packets(&es[cut2..], P0 + 6 * 1920, &mut cc));
        let mut demux = TsDemuxer::new(None);
        let out: Vec<(Vec<u8>, u64)> = ts
            .chunks(TS_PACKET_SIZE)
            .flat_map(|p| demux.demux(p))
            .filter_map(|f| match f {
                DemuxedFrame::Aac { data, pts, .. } => Some((data, pts)),
                _ => None,
            })
            .collect();
        assert_eq!(out.len(), 7, "every frame, the straddling one included");
        for (k, (data, pts)) in out.iter().enumerate() {
            assert_eq!(data.as_slice(), &frames[k][7..], "frame {k}, ADTS header stripped");
            assert_eq!(*pts, P0 + k as u64 * 1920, "frame {k} at its own time");
        }
        assert_eq!(demux.cached_aac_config(), Some((1, 3, 2)));
    }

    /// MP2 (and AC-3 / E-AC-3 / LATM) surface as one `OtherAudio` per PES:
    /// the whole AUs that commenced in it — one that straddles into the next
    /// PES included — under that PES's PTS. The per-PES parse handed on the
    /// straddling AU in two pieces, and the consumers' frame splitters
    /// dropped both.
    #[test]
    fn mp2_frames_are_grouped_whole_by_the_pes_they_commence_in() {
        const P0: u64 = 900_000;
        let frames: Vec<Vec<u8>> = (0..7).map(|k| mp2(0x10 + k as u8)).collect();
        let es: Vec<u8> = frames.concat();
        let cut1 = 2 * 576 + 200;
        let cut2 = 4 * 576;
        let mut ts = pat_pmt_with_audio(0x03);
        let mut cc = 0;
        ts.extend(audio_pes_packets(&es[..cut1], P0, &mut cc));
        ts.extend(audio_pes_packets(&es[cut1..cut2], P0 + 3 * 2160, &mut cc));
        ts.extend(audio_pes_packets(&es[cut2..6 * 576], P0 + 4 * 2160, &mut cc));
        ts.extend(audio_pes_packets(&es[6 * 576..], P0 + 6 * 2160, &mut cc));
        let mut demux = TsDemuxer::new(None);
        let groups: Vec<(u8, Vec<u8>, u64)> = ts
            .chunks(TS_PACKET_SIZE)
            .flat_map(|p| demux.demux(p))
            .filter_map(|f| match f {
                DemuxedFrame::OtherAudio { stream_type, data, pts } => Some((stream_type, data, pts)),
                _ => None,
            })
            .collect();
        let expect = [
            (frames[..3].concat(), P0),
            (frames[3].clone(), P0 + 3 * 2160),
            (frames[4..6].concat(), P0 + 4 * 2160),
        ];
        assert_eq!(groups.len(), expect.len(), "the last PES's group waits for the next");
        for (k, ((st, data, pts), (want, want_pts))) in groups.iter().zip(expect.iter()).enumerate() {
            assert_eq!(*st, 0x03);
            assert!(data == want, "group {k}: whole AUs only ({} bytes vs {})", data.len(), want.len());
            assert_eq!(pts, want_pts, "group {k}");
        }
    }

    /// A lost TS packet on the audio PID does not glue the two halves of a
    /// damaged AU together: the cutter drops it and resyncs on the next
    /// header, and the frames around it come through.
    #[test]
    fn a_lost_audio_packet_costs_only_the_damaged_frame() {
        const P0: u64 = 900_000;
        let frames: Vec<Vec<u8>> = (0..6).map(|_| adts(400, 0x22)).collect();
        let mut ts = pat_pmt_with_audio(0x0F);
        let mut cc = 0;
        let pes = audio_pes_packets(&frames[..3].concat(), P0, &mut cc);
        // Lose the second packet of the first PES (inside frame 0 / 1).
        for (i, p) in pes.chunks(TS_PACKET_SIZE).enumerate() {
            if i != 2 {
                ts.extend_from_slice(p);
            }
        }
        ts.extend(audio_pes_packets(&frames[3..].concat(), P0 + 3 * 1920, &mut cc));
        let mut demux = TsDemuxer::new(None);
        let pts: Vec<u64> = ts
            .chunks(TS_PACKET_SIZE)
            .flat_map(|p| demux.demux(p))
            .filter_map(|f| match f {
                DemuxedFrame::Aac { pts, .. } => Some(pts),
                _ => None,
            })
            .collect();
        assert!(pts.ends_with(&[P0 + 3 * 1920, P0 + 4 * 1920, P0 + 5 * 1920]), "{pts:?}");
        assert!(pts.len() < 6, "the damaged frame is not passed on: {pts:?}");
    }

    /// PAT + one PMT (version `version`) for program 1: H.264 on 0x100,
    /// then the audio ES `audio` in PMT order.
    fn pinned_audio_psi(version: u8, audio: &[(u8, u16, &[u8])]) -> Vec<u8> {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let mut es: Vec<(u8, u16, &[u8])> = vec![(0x1B, 0x100, &[])];
        es.extend_from_slice(audio);
        let pmt = pmt_section(1, version, 0x100, &[], &es);
        let mut ts = pat_packet(&[(1, 0x1000)], 0, 0).to_vec();
        ts.extend_from_slice(&packetize_sections(0x1000, &[&pmt], version)[0]);
        ts
    }

    const AC4: &[u8] = &[0xAC, 0x03, 0x00, 0x00, 0x00];

    /// A consumer that publishes everything but AC-4 and Opus — an RTMP or
    /// CMAF output with `audio_encode`.
    fn not_ac4_or_opus(stream_type: u8) -> bool {
        !matches!(stream_type, SYNTHETIC_STREAM_TYPE_AC4 | STREAM_TYPE_PRIVATE)
    }

    /// A pinned audio PID (`audio_encode.source_audio_pid`) is taken
    /// wherever it sits in the PMT, over the track the demuxer would take
    /// unpinned.
    #[test]
    fn a_pinned_audio_pid_is_taken_over_the_first_track() {
        let ts = pinned_audio_psi(0, &[(0x06, 0x300, AC4), (0x87, 0x301, &[]), (0x0F, 0x302, &[])]);

        let mut demux = TsDemuxer::with_audio_pid(None, Some(0x301), not_ac4_or_opus);
        demux.demux(&ts);
        assert_eq!(demux.audio_track(), Some((0x301, 0x87)));

        let mut demux = TsDemuxer::with_audio_pid(None, Some(0x302), not_ac4_or_opus);
        demux.demux(&ts);
        assert_eq!(demux.audio_track(), Some((0x302, 0x0F)));
    }

    /// Unpinned, a consumer that says what it can publish gets the first
    /// such track — an MPTS whose first audio track is AC-4 (the TNT
    /// program 2305 bench capture: AC-4, then E-AC-3) is published from its
    /// E-AC-3, where the demuxer used to take the AC-4 and publish silence —
    /// and the first audio track only when it can publish none. A PMT update
    /// that brings a track it can publish moves it there.
    #[test]
    fn unpinned_the_first_track_the_consumer_can_publish_is_taken() {
        let mut demux = TsDemuxer::with_audio_pid(None, None, not_ac4_or_opus);
        demux.demux(&pinned_audio_psi(0, &[(0x06, 0x300, AC4), (0x87, 0x301, &[]), (0x0F, 0x302, &[])]));
        assert_eq!(demux.audio_track(), Some((0x301, 0x87)), "the E-AC-3 behind the AC-4");

        let mut demux = TsDemuxer::with_audio_pid(None, None, not_ac4_or_opus);
        demux.demux(&pinned_audio_psi(0, &[(0x06, 0x300, AC4), (0x06, 0x302, AC4)]));
        assert_eq!(
            demux.audio_track(),
            Some((0x300, SYNTHETIC_STREAM_TYPE_AC4)),
            "nothing usable: the first audio track"
        );

        demux.demux(&pinned_audio_psi(1, &[(0x06, 0x300, AC4), (0x0F, 0x303, &[])]));
        assert_eq!(demux.audio_track(), Some((0x303, 0x0F)), "a PMT update brings AAC");
    }

    /// A consumer that publishes some tracks only through a block it lacks
    /// (an RTMP output without `audio_encode`: AAC passes through, AC-3
    /// would need a re-encode) takes the first track it publishes as
    /// configured — the AAC behind an ATSC AC-3 first track, which it used
    /// to skip for the AC-3 and publish nothing — then the first it could
    /// publish with that block, then the first of all.
    #[test]
    fn a_track_published_as_configured_is_preferred_to_one_needing_another_block() {
        let aac_only = |st: u8| st == 0x0F;
        let mut demux = TsDemuxer::with_audio_pid(None, None, not_ac4_or_opus).preferring(aac_only);
        demux.demux(&pinned_audio_psi(0, &[(0x81, 0x301, &[]), (0x0F, 0x302, &[])]));
        assert_eq!(demux.audio_track(), Some((0x302, 0x0F)), "the AAC behind the AC-3");

        let mut demux = TsDemuxer::with_audio_pid(None, None, not_ac4_or_opus).preferring(aac_only);
        demux.demux(&pinned_audio_psi(0, &[(0x06, 0x300, AC4), (0x81, 0x301, &[]), (0x87, 0x302, &[])]));
        assert_eq!(demux.audio_track(), Some((0x301, 0x81)), "no AAC: the first it could re-encode");

        let mut demux = TsDemuxer::with_audio_pid(None, None, not_ac4_or_opus).preferring(aac_only);
        demux.demux(&pinned_audio_psi(0, &[(0x06, 0x300, AC4), (0x06, 0x302, AC4)]));
        assert_eq!(demux.audio_track(), Some((0x300, SYNTHETIC_STREAM_TYPE_AC4)), "nothing usable");

        let mut demux = TsDemuxer::with_audio_pid(None, None, not_ac4_or_opus);
        demux.demux(&pinned_audio_psi(0, &[(0x81, 0x301, &[]), (0x0F, 0x302, &[])]));
        assert_eq!(demux.audio_track(), Some((0x301, 0x81)), "no preference: the first usable, as before");
    }

    /// The constructors that are told nothing about what the consumer can
    /// publish select as they always did: the first audio track whatever
    /// its codec, or the requested index.
    #[test]
    fn the_other_constructors_take_the_first_or_requested_track_whatever_its_codec() {
        let ts = pinned_audio_psi(0, &[(0x06, 0x300, AC4), (0x87, 0x301, &[]), (0x0F, 0x302, &[])]);

        let mut demux = TsDemuxer::new(None);
        demux.demux(&ts);
        assert_eq!(demux.audio_track(), Some((0x300, SYNTHETIC_STREAM_TYPE_AC4)), "new");

        let mut demux = TsDemuxer::with_audio_track(None, None);
        demux.demux(&ts);
        assert_eq!(demux.audio_track(), Some((0x300, SYNTHETIC_STREAM_TYPE_AC4)), "no index");

        let mut demux = TsDemuxer::with_audio_track(None, Some(2));
        demux.demux(&ts);
        assert_eq!(demux.audio_track(), Some((0x302, 0x0F)), "index 2");
    }

    /// A pin the PMT does not carry as audio — absent, or the video PID —
    /// falls back to the first audio track the consumer can use, as
    /// `TsAudioReplacer` falls back to the first decodable one; a later PMT
    /// that carries it moves the demuxer onto it.
    #[test]
    fn an_absent_audio_pin_falls_back_to_the_first_track_until_the_pmt_carries_it() {
        let mut demux = TsDemuxer::with_audio_pid(None, Some(0x305), not_ac4_or_opus);
        demux.demux(&pinned_audio_psi(0, &[(0x81, 0x301, &[]), (0x0F, 0x302, &[])]));
        assert_eq!(demux.audio_track(), Some((0x301, 0x81)), "absent pin: first audio track");

        demux.demux(&pinned_audio_psi(1, &[(0x81, 0x301, &[]), (0x0F, 0x302, &[]), (0x03, 0x305, &[])]));
        assert_eq!(demux.audio_track(), Some((0x305, 0x03)), "the pin, once the PMT carries it");

        let mut demux = TsDemuxer::with_audio_pid(None, Some(0x100), not_ac4_or_opus);
        demux.demux(&pinned_audio_psi(0, &[(0x0F, 0x302, &[])]));
        assert_eq!(demux.audio_track(), Some((0x302, 0x0F)), "a video PID is no audio pin");
    }

    /// A pin is never taken onto a track the consumer cannot publish, and
    /// its fallback skips such tracks, as `select_audio_es` skips audio it
    /// cannot decode: a pinned AC-4 or a mistyped pin behind an AC-4 first
    /// track lands on the E-AC-3. Only a program with nothing the consumer
    /// can use leaves it on the first audio track.
    #[test]
    fn an_audio_pin_skips_tracks_the_consumer_cannot_publish() {
        let ts = pinned_audio_psi(0, &[(0x06, 0x300, AC4), (0x87, 0x301, &[]), (0x06, 0x302, AC4)]);

        let mut demux = TsDemuxer::with_audio_pid(None, Some(0x302), not_ac4_or_opus);
        demux.demux(&ts);
        assert_eq!(demux.audio_track(), Some((0x301, 0x87)), "a pinned AC-4 is not taken");

        let mut demux = TsDemuxer::with_audio_pid(None, Some(0x305), not_ac4_or_opus);
        demux.demux(&ts);
        assert_eq!(demux.audio_track(), Some((0x301, 0x87)), "the fallback skips the AC-4 first track");

        let mut demux = TsDemuxer::with_audio_pid(None, Some(0x302), |_| true);
        demux.demux(&ts);
        assert_eq!(demux.audio_track(), Some((0x302, SYNTHETIC_STREAM_TYPE_AC4)), "a consumer that takes AC-4");

        let mut demux = TsDemuxer::with_audio_pid(None, Some(0x305), not_ac4_or_opus);
        demux.demux(&pinned_audio_psi(0, &[(0x06, 0x300, AC4), (0x06, 0x302, AC4)]));
        assert_eq!(
            demux.audio_track(),
            Some((0x300, SYNTHETIC_STREAM_TYPE_AC4)),
            "nothing usable: the first audio track"
        );
    }
}
