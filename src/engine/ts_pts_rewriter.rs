// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Muxer-mode TS clock rewriter — regenerates **PCR + PES PTS/DTS**
//! per the industry-standard remux model (Sencore RMX, Cobalt 9970-MX,
//! Cisco D9036, Imagine Selenio MX, Appear X10 mux mode).
//!
//! ## What it does
//!
//! Treats one TS stream as a muxer would: tracks the source's PCR
//! sequence, regenerates output PCR + PES PTS values from the
//! per-flow master clock, preserves the source's PCR→PTS pre-roll
//! delta naturally, and **absorbs source-side discontinuities**
//! (file-loop wraps, encoder restarts, SCTE-35 splice clocks) so the
//! receiver sees one continuous monotonic clock.
//!
//! ## Why
//!
//! ETR 290 §5.7 PCR_AC compliance (≤ 500 ns tier 1) is impossible to
//! deliver via passthrough on a packet network — source-side network
//! jitter alone blows the budget. The only way to deliver tier-1
//! PCR_AC at the output is to regenerate PCR locally from a paced
//! clock. Every professional broadcast multiplexer does this; treating
//! passthrough as the default leaves bilbycast-edge a relay rather
//! than a contribution gateway.
//!
//! Loop-wraps on file-replay sources (`ffmpeg -stream_loop`, the
//! `media_player` input) used to propagate as PCR discontinuities to
//! the receiver. Marked with DI=1 but still glitched VLC and certain
//! hardware decoders. Muxer mode eliminates the discontinuity entirely
//! — no glitch, no DI=1 needed for that case.
//!
//! ## Algorithm
//!
//! One shared `ClockAnchor` per rewriter instance. PCR establishes
//! the anchor; subsequent PCRs and all PES PTS/DTS values are
//! computed off the same anchor so the PCR→PTS pre-roll delta and
//! relative timing are preserved exactly.
//!
//! ```text
//! On first PCR observed:
//!     anchor.src_27mhz = src_pcr
//!     anchor.out_27mhz = master.now_27mhz() − PCR_PREROLL_27MHZ
//!     anchor.established = true
//!     last_src_pcr = src_pcr
//!     last_master  = master.now_27mhz()
//!
//! On every subsequent PCR:
//!     delta_src    = src_pcr − last_src_pcr      (33-bit wrap-safe)
//!                  + the delay an input transcode's PCR stage added at
//!                    this PCR, if it stepped it (`note_upstream_pcr_steps`)
//!     delta_master = master.now_27mhz() − last_master
//!     # A discontinuity is *bridged* when the wall clock did not
//!     # witness it — the source timeline moved but real time did not,
//!     # so the gap is an artefact (loop wrap, encoder restart) and
//!     # propagating it would push output off real time permanently.
//!     # It is *passed through* when master elapsed by about as much,
//!     # i.e. the content genuinely was absent (live gap, splice).
//!     if delta_src < −500 ms  or  (delta_src > 500 ms and
//!                                  delta_src − delta_master > 500 ms):
//!         # The bridge advance is clamped to one packet interval: the
//!         # content either side of a bridged discontinuity is
//!         # contiguous, so charging the real (file-reopen) latency
//!         # would insert a hole that output PTS carries forever.
//!         out_pcr_at_last = anchor.out_27mhz + (last_src_pcr − anchor.src_27mhz)
//!         anchor.src_27mhz = src_pcr
//!         anchor.out_27mhz = out_pcr_at_last + min(delta_master, 40 ms)
//!     out_pcr = anchor.out_27mhz + (src_pcr − anchor.src_27mhz)
//!     last_src_pcr = src_pcr
//!     last_master  = master.now_27mhz()
//!
//! On every PES PTS / DTS:
//!     out_pts_27mhz = anchor.out_27mhz + (src_pts × 300 − anchor.src_27mhz)
//!     out_pts_90k   = (out_pts_27mhz / 300) & 0x1_FFFF_FFFF
//!     (lipsync_offset_90k added on audio PIDs)
//!     out_dts preserves source PTS−DTS delta naturally because both
//!     are anchored against the same src_27mhz.
//! ```
//!
//! ## Properties
//!
//! - **Monotonic by construction** — output PCR + PTS only advance, except
//!   across a backward source PCR step under 500 ms, which is the source's
//!   own and passes through as the step it is (DI and all when the source
//!   set one — an ingress transcode raising its PCR delay steps only its PCR
//!   back, and bridging that would move every PES timestamp forward).
//! - **Rate-preserving** — output PCR rate = source PCR rate during
//!   continuous segments.
//! - **PCR→PTS delta preserved** — output stream's apparent T-STD
//!   buffer pre-roll matches source's. Receivers compute buffer fill
//!   the same way they did against source.
//! - **DTS reorder preserved** — H.264 / HEVC B-frames decode correctly.
//! - **Loop-wrap absorbed** — discontinuity bridged with real elapsed
//!   wallclock; receiver sees no jump. This holds for forward wraps as
//!   well as backward ones: a looping file advances source PCR without
//!   real time advancing, and passing that through made the output
//!   timeline gain the wrap delta over the wall clock on every loop.
//!   Hardware-measured on bilby-bite as a video-only 20 s clip decaying
//!   from 30 fps presented to 10-17 fps over a few minutes.
//! - **Genuine gaps still pass through** — a live feed that really was
//!   off-air advances master alongside source, so PCR_FO rate accuracy
//!   is preserved exactly as before (no master-bridge rate drift).
//! - **No safety-check fallback** — the algorithm uses master clock
//!   only for *deltas* (not absolute values), so it works regardless
//!   of how master and source absolute values compare.
//!
//! ## Caveats
//!
//! - **Per-input anchor** — each input's rewriter has its own
//!   `ClockAnchor`. For passthrough flows (one active input at a
//!   time) this is fine. For assembled (PID-bus) flows where
//!   multiple inputs contribute ES, per-input anchors may produce
//!   PES PTS values on different timelines, which complicates
//!   cross-input PES-aligned splice. Recommendation: leave
//!   `passthrough_clock: true` on inputs feeding assembled flows
//!   until the assembler grows its own muxer-mode rewriter (Phase 9).
//! - **Late-joining inputs** — an input added to a flow long after
//!   start anchors at a different master_now value. Cross-input
//!   PES-aligned splice expects roughly-coherent PTS values across
//!   inputs; late-joiners may need a flow restart to align.
//! - **Roles come from the PMT.** PCR is regenerated from the first PCR,
//!   but a PES timestamp only once the PMT described its PID. The PMT is
//!   found by walking every section on the PMT PID (a user-private table
//!   may precede it — VH1's 0xC0 section) and reassembled when it spans
//!   packets. If no PMT is learned within 2 s of source-PCR time the
//!   rewriter passes the source clock through instead (DI=1, Warning
//!   `clock_rewrite_pmt_not_learned`) so PCR and PTS never sit on two
//!   different timelines, and resumes regeneration once a PMT arrives.
//! - **No PES before the anchor, for at most 2 s.** A PES that starts
//!   before the first PCR (or before the PMT) is dropped whole rather than
//!   sent with its source timestamps. When 2 s of PES (or wall) time pass
//!   with no PCR on a PCR PID — an audio-only RTMP publish whose PMT names
//!   an absent video PID as PCR_PID — PES pass on the source clock
//!   (Warning `clock_rewrite_no_pcr`) until a PCR establishes the anchor.
//! - **PCR repetition rate** (TR 101 290 §PCR_RR ≤ 40 ms): not
//!   enforced. If the source emits PCR sparsely, the output is
//!   sparse too. A future enhancement could inject PCR padding when
//!   the inter-PCR gap exceeds 40 ms.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::av_sync_mux::AvSyncPacer;
use super::ts_parse::{
    announces_next, clear_pcr, descriptor_audio_kind, extract_pcr, extract_pes_dts, extract_pes_pts,
    mpeg2_crc32, parse_pat_programs_at, pat_section_offset, pcr_add_27mhz, pcr_diff_27mhz,
    pcr_fwd_27mhz, set_discontinuity_indicator, strip_to_af_only, ts_discontinuity_indicator,
    ts_has_adaptation, ts_has_payload, ts_pid, ts_pusi, CcRenumber, PsiUnitCollector, NULL_PID,
    PAT_PID, TS_PACKET_SIZE, TS_SYNC_BYTE,
};

/// PCR pre-roll in 27 MHz ticks. Matches `av_sync_mux::PCR_PREROLL_27MHZ`.
pub const PCR_PREROLL_27MHZ: u64 = 2_160_000;

/// Source-PCR jump above this triggers a discontinuity bridge.
/// 500 ms in 27 MHz ticks. Matches the threshold used by the audio
/// replacer and the wire pacer.
const DISCONTINUITY_THRESHOLD_27MHZ: u64 = 500 * 27_000;

/// 42-bit PCR space modulus (33-bit base × 300).
const PCR_MODULUS_27MHZ: u64 = (1u64 << 33) * 300;

/// TR 101 290 §PCR_RR maximum inter-PCR interval: 40 ms.
/// When the inter-PCR gap exceeds this, the rewriter injects synthetic
/// PCR-only adaptation-field padding packets to maintain compliance.
const PCR_RR_MAX_27MHZ: u64 = 40 * 27_000;

/// Hard cap on synthetic PCR packets injected per source PCR gap.
/// Protects against pathological cases (very large source gaps).
/// 50 × 40 ms = 2 s of padding maximum.
const PCR_RR_MAX_INJECTIONS: usize = 50;

/// Ceiling on how far a discontinuity bridge may advance the output
/// timeline, in 27 MHz ticks.
///
/// The value is [`PCR_RR_MAX_27MHZ`] — the TR 101 290 **PCR repetition-rate**
/// ceiling of 40 ms, i.e. the longest gap a conforming stream may leave
/// between PCRs. It is *not* "one packet interval"; an earlier revision of
/// this comment called it that, which reads as a property of the wire rate
/// and is wrong at every bitrate. 40 ms is simply the largest advance that
/// cannot itself create a PCR_RR violation.
///
/// A bridge exists to keep output monotonic across a source
/// discontinuity whose content is *contiguous* — a file loop wrap
/// serves frame N of one pass immediately followed by frame 1 of the
/// next. The correct output advance is therefore one packet interval:
/// "the output PCR pauses for one packet then resumes".
///
/// Bridging by raw `delta_master` silently assumed that real elapsed
/// time between the two PCR observations *is* that packet interval,
/// which holds only when the wrap is instantaneous. It is not: the
/// media player has to reopen and re-index the file, measured on
/// bilby-bite at ~38 ms for the H.264 clip but ~163 ms for the MPEG-2
/// one. Every loop then injected that reopen latency into the
/// presentation timeline as a hole, so output PTS crept ahead of the
/// content it described, the display waited longer and longer, and the
/// frame queue shed the surplus — 30 fps decoded but only 18 fps
/// presented after two minutes, drop rate accelerating. Clamping keeps
/// the bridge's monotonicity guarantee while charging the timeline only
/// what the content actually consumed.
///
/// **The trade-off, stated plainly.** The clamp assumes a bridged
/// discontinuity is an instantaneous *seam* — content either side is
/// contiguous, and the wall-clock gap between the two PCR observations is
/// reopen latency rather than elapsed programme time. That is true for the
/// loop wrap this was measured on. It is *not* true for a long genuine gap:
/// an input that reconnects after 30 s of silence, or an encoder that
/// restarts, is charged 40 ms, and the resulting offset between output
/// timeline and wall clock persists for the life of that input's anchor.
/// Output stays internally monotonic and PCR-conformant throughout — this
/// costs absolute wall-clock alignment, not stream validity — and the
/// alternative (trusting raw `delta_master`) was measured causing continuous
/// frame shedding, which is worse. Both bridge arms share this behaviour, so
/// a reconnect on a live contribution feed is subject to it as much as a
/// media-player loop wrap.
const MAX_BRIDGE_ADVANCE_27MHZ: u64 = PCR_RR_MAX_27MHZ;

/// TR 101 290 §PAT_error / §PMT_error: PSI tables must repeat at
/// least every 500 ms (else the receiver alarms). We inject cached
/// PAT + all PMTs when no PSI has flowed in this window.
const PSI_RR_MAX_27MHZ: u64 = 500 * 27_000;

/// How much source-PCR time may pass, re-anchoring PCR, before the
/// rewriter must have learned the PES roles from a PMT. PCR is regenerated
/// from the first PCR on, but PES timestamps only on PIDs the PMT
/// described — so a stream whose PMT the rewriter cannot parse would carry
/// master-clock PCR over source-clock PTS forever (VH1: a constant −12.6 h
/// PTS−PCR). 2 s is four times the 500 ms PSI repetition TR 101 290 asks
/// for; when it expires unlearned the rewriter hands the SOURCE clock
/// through (PCR and PTS then agree) and raises
/// `clock_rewrite_pmt_not_learned`.
const ROLES_UNLEARNED_WINDOW_27MHZ: u64 = 2 * 27_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PidRole {
    Audio,
    Video,
    /// PES-bearing ES that is neither audio nor video: teletext, DVB
    /// subtitles, KLV metadata, ST 2038 ANC, DSM-CC PES, unresolved
    /// private streams. PES PTS/DTS are re-anchored exactly like
    /// audio/video — a PES timestamp left in the source timebase is
    /// dead on arrival once PCR has been regenerated — but no lipsync
    /// trim applies.
    OtherPes,
    /// Section-carrying ES (AIT / private sections, DSM-CC carousels,
    /// SCTE-35 splice_info). Sections have no PES header, so a PES
    /// rewrite is never attempted. SCTE-35 PTS references are handled
    /// by the dedicated `pts_adjustment` path keyed off
    /// `scte35_pids`.
    Sections,
}

/// Classify a PMT ES entry into a [`PidRole`] from its `stream_type`
/// plus its ES-info descriptor loop.
///
/// Per ISO/IEC 13818-1 Table 2-34, ATSC A/53, DVB EN 300 468, and
/// SCTE 35. `stream_type = 0x06` (PES private data) is the DVB
/// carriage convention for BOTH descriptor-tagged audio (AC-3 0x6A /
/// E-AC-3 0x7A / AAC-LATM 0x7C / DTS 0x7B / registration ids) AND
/// teletext / VBI / subtitling — the shared
/// [`descriptor_audio_kind`] helper is the discriminator. A 0x06 ES
/// with no recognised audio descriptor stays `OtherPes`: its PES
/// timestamps are still re-anchored (teletext/subtitle PTS must follow
/// the regenerated PCR) but it never receives the audio lipsync trim.
///
/// Every receiver-visible consequence of a wrong guess is bounded: an
/// `OtherPes` PID that turns out to carry sections is protected by the
/// PES start-code + PTS-flag guard in `extract_pes_pts` (a section
/// payload never matches `00 00 01`), so the rewrite is a no-op.
fn classify_es(stream_type: u8, es_info: &[u8]) -> PidRole {
    match stream_type {
        // Video
        0x01 | 0x02 | 0x10 | 0x1B | 0x20 | 0x21 | 0x24 | 0x42 | 0x52 | 0xD1 => PidRole::Video,
        // Unambiguous audio. NOTE: 0x86 is deliberately NOT here — it
        // is SCTE-35 splice_info (sections), not audio, despite living
        // in the ATSC/SCTE private range.
        0x03 | 0x04 | 0x0F | 0x11 | 0x1C | 0x80 | 0x81 | 0x82 | 0x83 | 0x84 | 0x85 | 0x87
        | 0x88 | 0xC1 | 0xC2 => PidRole::Audio,
        // PES private data — descriptor loop decides audio vs other.
        0x06 => {
            if descriptor_audio_kind(es_info).is_some() {
                PidRole::Audio
            } else {
                PidRole::OtherPes
            }
        }
        // Section-carrying types: 0x05 private sections (AIT, …),
        // 0x0A–0x0D DSM-CC, 0x86 SCTE-35 splice_info.
        0x05 | 0x0A..=0x0D | 0x86 => PidRole::Sections,
        // Everything else: assume PES-bearing and re-anchor. The PES
        // start-code guard makes this safe for exotic section streams.
        _ => PidRole::OtherPes,
    }
}

/// Per-rewriter shared clock anchor. Established on the first
/// observed PCR; subsequent PCRs and all PES PTS/DTS values are
/// computed off this anchor.
#[derive(Default)]
struct ClockAnchor {
    /// Source 27 MHz value at the anchor point (first PCR after
    /// (re-)establishment).
    src_27mhz: u64,
    /// Master-clock 27 MHz value at the anchor point.
    out_27mhz: u64,
    /// Last observed source PCR (27 MHz) — for discontinuity detection.
    last_src_pcr_27mhz: u64,
    /// Last observed master clock (27 MHz) at the moment of last PCR —
    /// for discontinuity bridge sizing.
    last_master_27mhz: u64,
    established: bool,
}

/// Whose stream a [`TsPtsRewriter`] rewrites, for the scope of its events.
enum EventScope {
    /// An input's.
    Input(String),
    /// A flow's assembled output.
    Flow(String),
}

/// PCR + PES PTS/DTS rewriter — single instance per input, holds an
/// `Arc<AvSyncPacer>` and a shared clock anchor.
pub struct TsPtsRewriter {
    pacer: Arc<AvSyncPacer>,
    /// PMT PIDs from the most recently observed PAT.
    pmt_pids: HashSet<u16>,
    /// PCR PIDs discovered from the most recently observed PMT(s).
    pcr_pids: HashSet<u16>,
    /// ES PID → role classification from the most recently observed PMT.
    pid_role: HashMap<u16, PidRole>,
    /// Shared clock anchor across PCR + all PES PTS/DTS on this input.
    anchor: ClockAnchor,
    /// Version-gate the PAT parse.
    last_pat_version: Option<u8>,
    /// Per-PMT-PID version-gate.
    last_pmt_versions: HashMap<u16, u8>,
    /// Last emitted output PCR (27 MHz). Used to detect PCR_RR gaps
    /// (TR 101 290 §PCR_RR ≤ 40 ms) and inject synthetic PCR-only
    /// padding when the source PCR cadence is sparse.
    last_emitted_out_pcr_27mhz: Option<u64>,
    /// Last observed continuity counter per PCR_PID. Synthetic
    /// AF-only packets inherit this value (CC doesn't advance on
    /// AF-only packets per H.222.0 §2.4.3.3 — keeping CC consistent
    /// with the last PES-bearing packet on the PID avoids CC errors
    /// at the receiver).
    last_cc_on_pcr_pid: HashMap<u16, u8>,
    /// Cached most-recent PAT packet in force for PSI_RR injection.
    cached_pat: Option<[u8; TS_PACKET_SIZE]>,
    /// Cached most-recent complete PMT unit — every packet of it — keyed
    /// by PMT PID, carrying a PMT in force ([`PsiUnitCollector`]). A PMT
    /// may span packets; the cache used to hold only the PUSI packet, so
    /// PSI_RR re-emitted a multi-packet PMT truncated.
    cached_pmts: HashMap<u16, Vec<[u8; TS_PACKET_SIZE]>>,
    /// Section reassembly and unit collection per PMT PID. Every section a
    /// packet completes is considered — a PMT PID may carry other tables
    /// ahead of the PMT (ATSC / DigiCipher 0xC0 sections), and a PMT may
    /// span packets.
    pmt_units: HashMap<u16, PsiUnitCollector>,
    /// True once a PMT section has been parsed (roles learned). Cleared
    /// again when the PAT drops every PMT PID a PMT was learned from (a
    /// playlist item or a re-muxed upstream moving to a new program), so
    /// the roles-unlearned window re-arms for the new program.
    pmt_learned: bool,
    /// What each PMT PID's latest PMT taught: `(PCR_PID, ES PIDs)`. Lets a
    /// PAT that drops a PMT PID forget exactly that program's PCR PID and
    /// PES roles.
    learned_by_pmt: HashMap<u16, (Option<u16>, Vec<u16>)>,
    /// Source-PCR time (27 MHz) observed since the first PCR while no PMT
    /// was learned, and the last PCR it was measured from.
    unlearned_src_27mhz: u64,
    unlearned_last_pcr: Option<u64>,
    /// The PCR PID that window is measured on: the first to carry a PCR
    /// while no PMT names one. Every program of an MPTS has its own clock,
    /// seconds from the others; summed across them, the forward steps
    /// between programs expired the 2 s window within a few PCRs (Spain,
    /// 4 ms after flow start).
    unlearned_pcr_pid: Option<u16>,
    /// A PAT has been parsed. Until then no PCR goes out, regenerated or
    /// not: whether the stream is one program (regenerate) or several
    /// (verbatim, `mpts_passthrough_latch`) is not known yet, and a PCR
    /// regenerated on one anchor for several programs' clocks — then left
    /// at its source value once the PAT latched verbatim passthrough — put
    /// undeclared DIs and backward steps on every program of a media-player
    /// MPTS in its first ~100 ms.
    pat_seen: bool,
    /// Set when [`ROLES_UNLEARNED_WINDOW_27MHZ`] expired with no PMT: PCR
    /// passes through with the source clock (so it agrees with the
    /// untouched PES timestamps) until a PMT is learned, when the anchor
    /// is re-established on the next PCR with DI=1.
    clock_passthrough_unlearned: bool,
    /// One-shot DI=1 owed to the next emitted PCR (clock domain change).
    pending_di: bool,
    /// Event sink for `clock_rewrite_pmt_not_learned` and
    /// `clock_rewrite_no_pcr`, and whose stream the events are about.
    event_sink: Option<(crate::manager::events::EventSender, EventScope)>,
    /// Per-PID continuity counter the rewriter has emitted on PSI PIDs
    /// (PAT + every learned PMT PID). The rewriter takes ownership of
    /// CC on these PIDs so PSI_RR injection of cached PAT/PMT bytes
    /// can advance the sequence cleanly — without this, every cached
    /// emission re-uses the CC stamped at observe time, producing
    /// duplicate-CC errors at the receiver whenever injection fires
    /// between natural source PSI packets. First emit on a PID is
    /// seeded from `ts_cc(pkt)` so the rewriter's sequence aligns
    /// with upstream's `rewrite_cc` value on cold start. Once a PID is
    /// in this map the rewriter stamps EVERY packet on it (continuation
    /// packets of a multi-packet section included, adaptation-field-only
    /// packets repeating the last payload CC), so a PSI PID never mixes
    /// rewriter-owned and source CCs.
    psi_emit_cc: HashMap<u16, u8>,
    /// Last master-clock time any PSI (PAT or PMT) was emitted on
    /// this rewriter's output. Used to enforce TR 101 290 §PAT_error
    /// / §PMT_error 500 ms repetition cap.
    last_psi_emit_master_27mhz: Option<u64>,
    /// SCTE-35 splice info PIDs discovered from the most recent PMTs
    /// (stream_type 0x86). PUSI packets on these PIDs carry
    /// `splice_info_section` tables whose `pts_adjustment` field must
    /// be rewritten under muxer mode so splice events fire at the
    /// correct moment downstream relative to the regenerated PCR.
    scte35_pids: HashSet<u16>,
    /// **MPTS guard latch.** Set on the first PAT observation that
    /// shows > 1 program. When set, every subsequent `process()` call
    /// becomes a verbatim passthrough: no PCR rewriting, no PES PTS
    /// rewriting, no PSI_RR injection, no SCTE-35 pts_adjustment.
    ///
    /// **Why.** The shared `ClockAnchor` model in this rewriter
    /// assumes a single 27 MHz source clock — true of every SPTS but
    /// false of every MPTS (each program has its own independent
    /// PCR_PID and clock domain, often originating from different
    /// upstream encoders with multi-second offsets between their clocks).
    /// Running `rewrite_pcr_value` on PCRs from multiple PIDs against
    /// one anchor produces a stream of fake `> 500 ms` jumps (every
    /// PCR appears as a discontinuity vs the previous-PID's PCR),
    /// triggers the "backward bridge"/"forward DI=1" paths
    /// continuously, and corrupts every output PCR by the inter-PID
    /// clock skew (commonly multi-second). PES PTS rewriting is
    /// similarly broken: `out_pts = anchor.out + (src_pts -
    /// anchor.src)` returns values offset by the inter-program clock
    /// skew on every non-anchor program.
    ///
    /// The safe fallback is verbatim passthrough — the source clocks
    /// are already broadcast-grade for any contribution-class MPTS,
    /// and the per-PID PCR_AC at the receiver is preserved if the
    /// wallclock pacing at egress (`engine::wire_emit`) holds the
    /// source byte cadence. Operators who need muxer-mode
    /// regeneration on MPTS today should down-select to a single
    /// program via the upstream input's `program_number` filter
    /// (drops every non-target program before this rewriter sees
    /// anything; the SPTS path then runs end-to-end).
    ///
    /// One-way latch: clears only on `TsPtsRewriter` reconstruction
    /// (one per input lifetime). PMT-version churn on the source
    /// (typical broadcast captures bump versions every loop) can't
    /// flip the rewriter back into SPTS muxer mode mid-stream, which
    /// would produce a one-time anchor reset glitch.
    mpts_passthrough_latch: bool,

    /// The PCR PIDs whose PCRs were regenerated until the latch, each until
    /// its first source PCR after it, which carries DI=1: the two are on
    /// different clocks. Empty when the first PAT latched.
    latch_di: HashSet<u16>,

    /// Edge-added A/V skew reporter (`stats::av_skew`). The rewriter's
    /// shared `ClockAnchor` preserves the source A/V relationship by
    /// construction, so its only skew contribution is the deliberate
    /// audio lipsync trim — reported here (with `active` reflecting
    /// anchor establishment and the MPTS passthrough latch) so the
    /// dashboard's lip-sync number includes the operator trim.
    av_skew: Option<Arc<crate::stats::av_skew::AvSkewReporter>>,
    /// Last (trim, active) pushed to `av_skew` — avoids two atomic
    /// stores per process() call when nothing changed.
    av_skew_last: Option<(i64, bool)>,
    /// PES gate per ES PID: a PES that starts before the clock anchor is
    /// established (no PCR yet) or before the PMT described the stream is
    /// dropped whole — it would otherwise leave with its SOURCE timestamps
    /// on a stream whose PCR is regenerated (7a: a flow-start PES ~20 550 s
    /// off the live timeline, and a spurious DI from the source-
    /// discontinuity watch). Bounded: see [`PES_HOLD_WINDOW_27MHZ`].
    pes_gate: HashMap<u16, PesGate>,
    /// Wall time of the first PES the gate held since it last let one
    /// through — the gate's wall-clock bound.
    pes_hold_since: Option<std::time::Instant>,
    /// Set when the PES gate held [`PES_HOLD_WINDOW_27MHZ`] of PES and no
    /// PCR on a PCR PID established the anchor: there is no PCR to
    /// regenerate from, so PES leave with their source timestamps (as they
    /// would with no rewriter at all) until one arrives, when the anchor is
    /// established with DI=1 and regeneration starts.
    clock_passthrough_no_pcr: bool,
    /// An ingress transcode's own PCR steps in the chunk being processed,
    /// `(PCR value, delay it added)` (see
    /// [`Self::note_upstream_pcr_steps`]).
    upstream_pcr_steps: Vec<(u64, i64)>,
    /// One bit per PID: the rewriter has emitted a packet on it, the first
    /// of which carried `discontinuity_indicator`
    /// ([`Self::mark_first_packets`]).
    di_marked: Box<[u64; 128]>,
}

/// How much PES time (per PID, forward steps only, each capped at 1 s) or
/// wall time the PES gate may hold before it gives up waiting. The first
/// PCR normally follows a mid-GOP join within 40-100 ms; a stream whose
/// PCR_PID carries none — an audio-only RTMP publish, whose muxer names the
/// absent video PID as PCR_PID, or a PMT with PCR_PID 0x1FFF and no PCR
/// anywhere — would otherwise have every PES dropped for good. Same 2 s as
/// the roles-unlearned window.
const PES_HOLD_WINDOW_27MHZ: u64 = ROLES_UNLEARNED_WINDOW_27MHZ;

/// Per-PID state of the PES gate.
#[derive(Debug, Default)]
struct PesGate {
    /// The current PES is being dropped.
    dropping: bool,
    /// Renumbering for the payload packets dropped on this PID.
    cc: CcRenumber,
    /// Timestamp (DTS, else PTS; 90 kHz) of the last PES held here, and the
    /// PES time held so far.
    last_held_90k: Option<u64>,
    held_27mhz: u64,
}

impl TsPtsRewriter {
    pub fn new(pacer: Arc<AvSyncPacer>) -> Self {
        Self {
            pacer,
            pmt_pids: HashSet::new(),
            pcr_pids: HashSet::new(),
            pid_role: HashMap::new(),
            anchor: ClockAnchor::default(),
            last_pat_version: None,
            last_pmt_versions: HashMap::new(),
            last_emitted_out_pcr_27mhz: None,
            last_cc_on_pcr_pid: HashMap::new(),
            cached_pat: None,
            cached_pmts: HashMap::new(),
            pmt_units: HashMap::new(),
            pmt_learned: false,
            learned_by_pmt: HashMap::new(),
            unlearned_src_27mhz: 0,
            unlearned_last_pcr: None,
            unlearned_pcr_pid: None,
            pat_seen: false,
            clock_passthrough_unlearned: false,
            pending_di: false,
            event_sink: None,
            psi_emit_cc: HashMap::new(),
            last_psi_emit_master_27mhz: None,
            scte35_pids: HashSet::new(),
            mpts_passthrough_latch: false,
            latch_di: HashSet::new(),
            av_skew: None,
            av_skew_last: None,
            pes_gate: HashMap::new(),
            pes_hold_since: None,
            clock_passthrough_no_pcr: false,
            upstream_pcr_steps: Vec::new(),
            di_marked: Box::new([0; 128]),
        }
    }

    /// The PCRs in the chunk about to be processed that an input transcode
    /// stepped itself (`TsPcrRemux::take_pcr_steps`): `(PCR value, delay it
    /// added)`. Such a step is its PCR stage raising (or once lowering) its
    /// delay — the PES timestamps did not move — so it passes through as
    /// the PCR step it is, whatever its size. Judged as a source
    /// discontinuity, a raise past 500 ms (a first latch behind a 1.4 s
    /// encoder pipeline) was bridged: the output PCR stayed monotonic by
    /// moving every PES timestamp on the flow on by the raise, passthrough
    /// audio included — a jump on every PTS-driven output.
    pub fn note_upstream_pcr_steps(&mut self, steps: Vec<(u64, i64)>) {
        self.upstream_pcr_steps = steps;
    }

    /// The delay an upstream transcode added at the PCR `src_pcr_27mhz`
    /// (see [`Self::note_upstream_pcr_steps`]), 0 when it is no step of
    /// its own.
    fn take_upstream_step(&mut self, src_pcr_27mhz: u64) -> i64 {
        match self.upstream_pcr_steps.iter().position(|(v, _)| *v == src_pcr_27mhz) {
            Some(i) => self.upstream_pcr_steps.swap_remove(i).1,
            None => 0,
        }
    }

    /// Wire the manager event sender so the rewriter can report that it
    /// fell back to the source clock (`clock_rewrite_pmt_not_learned`,
    /// `clock_rewrite_no_pcr`), input-scoped: the rewriter of an input.
    pub fn set_event_sink(
        &mut self,
        sender: crate::manager::events::EventSender,
        input_id: impl Into<String>,
    ) {
        self.event_sink = Some((sender, EventScope::Input(input_id.into())));
    }

    /// [`Self::set_event_sink`] for the rewriter of a flow's assembled
    /// output (the PID-bus assembler's), whose events are the flow's: its
    /// stream is no one input's.
    pub fn set_flow_event_sink(
        &mut self,
        sender: crate::manager::events::EventSender,
        flow_id: impl Into<String>,
    ) {
        self.event_sink = Some((sender, EventScope::Flow(flow_id.into())));
    }

    /// Raise a Warning in the event sink's scope, if it has one.
    fn warn(&self, message: &str, details: serde_json::Value) {
        use crate::manager::events::{EventSeverity, category};
        match self.event_sink.as_ref() {
            Some((sender, EventScope::Input(input_id))) => sender.emit_input_with_details(
                EventSeverity::Warning,
                category::FLOW,
                format!("Input '{input_id}': {message}"),
                input_id,
                details,
            ),
            Some((sender, EventScope::Flow(flow_id))) => sender.emit_flow_with_details(
                EventSeverity::Warning,
                category::FLOW,
                format!("Flow '{flow_id}': assembled output: {message}"),
                flow_id,
                details,
            ),
            None => {}
        }
    }

    /// Attach the per-input edge-added A/V skew reporter. The rewriter
    /// reports its lipsync-trim contribution + active state; see the
    /// `av_skew` field doc-comment.
    pub fn set_av_skew_reporter(
        &mut self,
        reporter: Arc<crate::stats::av_skew::AvSkewReporter>,
    ) {
        self.av_skew = Some(reporter);
        self.av_skew_last = None; // force re-publish
    }

    /// Publish (trim, active) to the skew reporter when changed.
    fn publish_av_skew(&mut self) {
        let Some(reporter) = self.av_skew.as_ref() else {
            return;
        };
        let active = self.anchor.established
            && !self.mpts_passthrough_latch
            && !self.clock_passthrough_unlearned;
        let trim = self.pacer.lipsync_offset_90k();
        if self.av_skew_last != Some((trim, active)) {
            reporter.set_rewriter(trim, active);
            self.av_skew_last = Some((trim, active));
        }
    }

    /// Process a chunk of 188-byte-aligned TS bytes. Appends rewritten
    /// output to `out` (caller is responsible for any prior clear).
    /// Output length may exceed input length when synthetic packets are
    /// injected for PCR_RR (40 ms) or PSI_RR (500 ms) compliance.
    pub fn process(&mut self, ts_in: &[u8], out: &mut Vec<u8>) {
        let start = out.len();
        self.publish_av_skew();
        // MPTS guard: latched on the first PAT showing > 1 program.
        // Verbatim passthrough — the shared `ClockAnchor` model is
        // SPTS-only, see `mpts_passthrough_latch` doc-comment. Still
        // peek-observe PAT/PMT below so the latch keeps tracking
        // post-PMT-version-bump program-count changes (any time we
        // see > 1 program, we stay latched — never unlatch).
        //
        // We still call observe_pat() inline below so the latch
        // evaluation runs on every PAT packet. Without it, the
        // latch would never fire on streams whose first packet
        // isn't a PAT (e.g. mid-stream join after the first PAT
        // version flowed past the rewriter's startup).
        let mut offset = 0;
        while offset + TS_PACKET_SIZE <= ts_in.len() {
            let pkt = &ts_in[offset..offset + TS_PACKET_SIZE];
            offset += TS_PACKET_SIZE;

            if pkt[0] != TS_SYNC_BYTE {
                // Out-of-sync byte — pass through; upstream framing is
                // probably wrong and we don't want to drop the packet.
                out.extend_from_slice(pkt);
                continue;
            }

            let pid = ts_pid(pkt);

            // In MPTS-passthrough mode every packet is forwarded
            // verbatim, but we still must inspect each PAT to keep
            // the latch evaluation current (PAT version churn can
            // show > 1 program after a single-program startup).
            if self.mpts_passthrough_latch {
                if pid == PAT_PID && ts_pusi(pkt) {
                    self.observe_pat(pkt);
                }
                // Regenerated until the latch, the source's from here on.
                let mut marked = [0u8; TS_PACKET_SIZE];
                let pkt = if self.latch_di.contains(&pid) && extract_pcr(pkt).is_some() {
                    self.latch_di.remove(&pid);
                    marked.copy_from_slice(pkt);
                    set_discontinuity_indicator(&mut marked);
                    &marked[..]
                } else {
                    pkt
                };
                // A PES the gate was dropping when the PAT latched keeps
                // going until the PID's next PES starts, and the PIDs it
                // dropped packets on keep their CC renumbered: verbatim
                // from the latch, each such PID showed one continuity
                // error at flow start. A dropped packet whose adaptation
                // field carries a PCR or DI survives adaptation-field-only,
                // as it does ahead of the latch: dropped whole, the
                // program's PCR went missing until the PID's next PES.
                if let Some(g) = self.pes_gate.get_mut(&pid) {
                    if ts_pusi(pkt) {
                        g.dropping = false;
                    }
                    if g.dropping && ts_has_payload(pkt) {
                        let mut buf = [0u8; TS_PACKET_SIZE];
                        buf.copy_from_slice(pkt);
                        let keeps_af = extract_pcr(pkt).is_some() || ts_discontinuity_indicator(pkt);
                        if keeps_af && strip_to_af_only(&mut buf) {
                            g.cc.emit(&mut buf, true);
                            out.extend_from_slice(&buf);
                        } else {
                            g.cc.drop_payload();
                        }
                        continue;
                    }
                    if g.cc.rewrites(false) {
                        let mut buf = [0u8; TS_PACKET_SIZE];
                        buf.copy_from_slice(pkt);
                        g.cc.emit(&mut buf, false);
                        out.extend_from_slice(&buf);
                        continue;
                    }
                    g.cc.emitted_unchanged();
                }
                out.extend_from_slice(pkt);
                continue;
            }

            // PSI_RR guard (TR 101 290 §PAT_error / §PMT_error ≤ 500 ms):
            // if no PSI has flowed in 500 ms, inject cached PAT + PMTs
            // ahead of this packet. The current packet being PSI itself
            // resets the timer in observe_pat / observe_pmt; non-PSI
            // packets fall through here so the guard can fire.
            //
            // Every packet on a PSI PID the rewriter has started stamping
            // counts as PSI — continuation packets of a multi-packet
            // section included, whether or not the assembler still has the
            // section in flight (a CC gap or a same-CC continuation makes
            // it give up mid-unit) — so an injection never lands between a
            // section's packets and the rewriter's CC ownership covers the
            // whole PID rather than only the packets it recognised.
            let on_pmt_pid = self.pmt_pids.contains(&pid);
            let is_psi = (pid == PAT_PID || on_pmt_pid)
                && (ts_pusi(pkt) || self.psi_emit_cc.contains_key(&pid));
            if !is_psi {
                self.maybe_inject_psi_padding(out);
            }

            if pid == PAT_PID && ts_pusi(pkt) {
                self.observe_pat(pkt);
                self.note_psi_emitted();
            } else if on_pmt_pid {
                if ts_pusi(pkt) {
                    self.note_psi_emitted();
                }
                self.observe_pmt(pkt);
            }

            // Rewrite PCR if this packet carries one on a learned PCR_PID
            // (or any PID before PMT is learned — first-PCR establishes
            // anchor regardless).
            let mut buf = [0u8; TS_PACKET_SIZE];
            let mut rewritten = false;

            if let Some(src_pcr) = extract_pcr(pkt) {
                // Only rewrite PCRs on learned PCR_PIDs once PMT is
                // observed. Before PMT, treat every PCR as anchor candidate
                // (covers initial sync window) — but never for longer than
                // the roles-unlearned window: see `note_unlearned_pcr`.
                let is_pcr_pid =
                    self.pcr_pids.is_empty() || self.pcr_pids.contains(&pid);
                if is_pcr_pid && !self.pmt_learned {
                    self.note_unlearned_pcr(pid, src_pcr);
                }
                if !self.pat_seen
                    && !self.clock_passthrough_unlearned
                    && !self.clock_passthrough_no_pcr
                {
                    // No PAT yet: the PCR does not go out (see `pat_seen`).
                    // An adaptation-field-only carrier goes with it — it
                    // advances no CC; a payload packet loses the field and
                    // keeps the rest.
                    if !ts_has_payload(pkt) {
                        continue;
                    }
                    buf.copy_from_slice(pkt);
                    clear_pcr(&mut buf);
                    rewritten = true;
                } else if is_pcr_pid && self.clock_passthrough_unlearned {
                    // Source clock through, unchanged apart from the one
                    // DI=1 that marks the switch away from the master
                    // timeline.
                    if std::mem::take(&mut self.pending_di) {
                        buf.copy_from_slice(pkt);
                        set_discontinuity_indicator(&mut buf);
                        rewritten = true;
                    }
                } else if is_pcr_pid {
                    buf.copy_from_slice(pkt);
                    let (new_pcr, set_di) = self.rewrite_pcr_value(src_pcr);
                    let set_di = set_di || std::mem::take(&mut self.pending_di);
                    if write_pcr_field_in_packet(&mut buf, new_pcr).is_some() {
                        rewritten = true;
                        if set_di {
                            // TR 101 290 §PCR_DR: flag receivers that the
                            // next PCR is a fresh STC anchor so they don't
                            // alarm on the clock jump.
                            set_discontinuity_indicator(&mut buf);
                        }

                        // TR 101 290 §PCR_RR injection ONLY on steady-
                        // state sparse-PCR sources. Skip on
                        // discontinuities (set_di=true): filling a
                        // forward jump with synthetics would emit dozens
                        // of phantom PCRs at the boundary, confusing
                        // receivers — the DI=1 + native source PCR is
                        // the correct discontinuity signal.
                        //
                        // Synthetic AF-only packets use the PREVIOUS
                        // source CC (CC MUST NOT advance on AF-only per
                        // H.222.0 §2.4.3.3). Using the current source
                        // CC would cause CC errors at the receiver (the
                        // current source CC is already +1 from previous,
                        // so synthetics with current-CC would duplicate
                        // the upcoming source CC value).
                        let cc = pkt[3] & 0x0F;
                        if !set_di {
                            let prev_cc = self
                                .last_cc_on_pcr_pid
                                .get(&pid)
                                .copied()
                                .unwrap_or(cc.wrapping_sub(1) & 0x0F);
                            self.maybe_inject_pcr_rr_padding(pid, prev_cc, new_pcr, out);
                        }
                        self.last_emitted_out_pcr_27mhz = Some(new_pcr);
                        // CC tracker update is consolidated at the
                        // bottom of the loop so non-PCR payload
                        // packets on this PID (PES continuation when
                        // PCR_PID == video_PID — the typical broadcast
                        // configuration) also advance the tracker.
                        // Updating only here would leave
                        // `last_cc_on_pcr_pid` pointing at the previous
                        // *PCR-bearing* packet's CC, many ticks behind
                        // the actual last-payload CC the receiver saw
                        // — causing AF-only synthetics to emit at the
                        // wrong CC and trip H.222.0 §2.4.3.3 at the
                        // decoder.
                    }
                }
            }

            // Rewrite SCTE-35 splice_info pts_adjustment on PUSI packets
            // on classified SCTE-35 PIDs. Single field shift covers every
            // splice command's pts_time (splice_insert / time_signal /
            // splice_schedule), because the splice_time decoder applies
            // pts_adjustment as a flat add per SCTE 35 §10.2.
            if ts_pusi(pkt)
                && self.scte35_pids.contains(&pid)
                && self.anchor.established
                && !self.clock_passthrough_unlearned
            {
                if !rewritten {
                    buf.copy_from_slice(pkt);
                }
                let offset_90k = self.anchor_offset_90k();
                if rewrite_scte35_pts_adjustment(&mut buf, offset_90k).is_some() {
                    rewritten = true;
                }
            }

            // PES gate (7a): a PES that starts before the anchor exists —
            // no PCR yet — or before the PMT described the stream is
            // dropped whole instead of leaving with its source timestamps
            // on a regenerated-PCR stream. A dropped packet that carries a
            // PCR or DI survives adaptation-field-only; later packets on
            // the PID are renumbered so the CC stays continuous. Not in
            // the source-clock fallbacks, where PCR and PES agree anyway,
            // and never for longer than `PES_HOLD_WINDOW_27MHZ`.
            let mut stripped = false;
            let gated = self.gates_pes(pid, on_pmt_pid);
            if gated {
                if ts_pusi(pkt) && super::ts_parse::pes_payload_offset(pkt).is_some() {
                    // Only a PES with a timestamp has anything to leak.
                    let ts = extract_pes_dts(pkt).or_else(|| extract_pes_pts(pkt));
                    let hold = ts.is_some()
                        && !self.clock_passthrough_unlearned
                        && !self.clock_passthrough_no_pcr
                        && !(self.anchor.established && self.pmt_learned)
                        && !self.pes_hold_expired(pid, ts);
                    if hold {
                        self.pes_gate.entry(pid).or_default().dropping = true;
                    } else if let Some(g) = self.pes_gate.get_mut(&pid) {
                        g.dropping = false;
                        g.last_held_90k = None;
                        g.held_27mhz = 0;
                    }
                    if !hold {
                        self.pes_hold_since = None;
                    }
                }
                if let Some(g) = self.pes_gate.get_mut(&pid)
                    && g.dropping
                    && ts_has_payload(pkt)
                {
                    let cur: &[u8] = if rewritten { &buf } else { pkt };
                    let keeps_af = extract_pcr(cur).is_some() || ts_discontinuity_indicator(cur);
                    if !keeps_af {
                        g.cc.drop_payload();
                        continue;
                    }
                    if !rewritten {
                        buf.copy_from_slice(pkt);
                    }
                    if !strip_to_af_only(&mut buf) {
                        g.cc.drop_payload();
                        continue;
                    }
                    rewritten = true;
                    stripped = true;
                }
            }

            // Rewrite PES PTS/DTS on PUSI packets of every PES-bearing
            // ES learned from the PMT — audio, video, AND other PES
            // (teletext, DVB subtitles, KLV, …). Once PCR has been
            // re-anchored to the master clock, ANY PES timestamp left
            // in the source timebase is dead on arrival downstream;
            // DVB-style AC-3-in-0x06 audio used to be skipped here
            // (classified by bare stream_type), leaving output audio
            // PTS hours away from the regenerated PCR == silent audio
            // on every compliant receiver. Section-carrying PIDs
            // (`Sections`) are excluded; unlearned PIDs pass through, and
            // so does everything while the source clock is passed through
            // (PCR and PES must stay on one timeline) or no PCR has
            // established the anchor (nothing to map onto).
            if ts_pusi(pkt)
                && !stripped
                && !self.clock_passthrough_unlearned
                && self.anchor.established
            {
                let role = self.pid_role.get(&pid).copied();
                if matches!(
                    role,
                    Some(PidRole::Audio | PidRole::Video | PidRole::OtherPes)
                )
                    && let Some(src_pts) = extract_pes_pts(pkt) {
                        if !rewritten {
                            buf.copy_from_slice(pkt);
                        }
                        let src_dts = extract_pes_dts(pkt);
                        let (new_pts, new_dts) = self.rewrite_pes_values(
                            src_pts,
                            src_dts,
                            matches!(role, Some(PidRole::Audio)),
                        );
                        if write_pes_timestamps(&mut buf, new_pts, new_dts).is_some() {
                            rewritten = true;
                        } else if rewritten {
                            // PCR-only rewrite already happened; keep
                            // buf as-is.
                        } else {
                            // Neither PCR nor PES write succeeded — emit
                            // source bytes unchanged.
                        }
                    }
            }

            // Stamp the rewriter's monotonic CC onto every natural PSI
            // emit. Required so PSI_RR cached injections (which also
            // stamp via this counter in `maybe_inject_psi_padding`) can
            // advance the sequence past the natural packets without
            // duplicate-CC errors at the receiver. Suppress the
            // last-emit timer reset's effect: this stamp is part of the
            // same natural emit so `note_psi_emitted()` above remains
            // the authoritative timer write.
            if is_psi {
                if !rewritten {
                    buf.copy_from_slice(pkt);
                }
                self.stamp_psi_cc(pid, &mut buf);
                rewritten = true;
            }

            // Renumber the CC of a PID the PES gate has dropped packets on.
            // Every packet a gated PID sends is accounted, not only those
            // after its first held PES: a PID whose first packets are the
            // tail of a PES begun before the flow (a mid-stream join, a
            // media-player MPTS's other programs ahead of its PAT) sent
            // them, then had its next PES held — a drop the renumbering
            // skipped as "nothing sent yet", leaving one continuity error
            // on each such PID at flow start (18 PIDs on Spain's MPTS).
            let gate = if gated {
                Some(self.pes_gate.entry(pid).or_default())
            } else {
                self.pes_gate.get_mut(&pid)
            };
            if let Some(g) = gate {
                if g.cc.rewrites(stripped) {
                    if !rewritten {
                        buf.copy_from_slice(pkt);
                        rewritten = true;
                    }
                    g.cc.emit(&mut buf, stripped);
                } else {
                    g.cc.emitted_unchanged();
                }
            }

            // Track the most-recent **payload** CC on each PCR_PID so
            // PCR_RR's AF-only synthetic injections can stamp the
            // correct previous-payload CC (H.222.0 §2.4.3.3: AF-only
            // packets shall carry the same CC as the previous
            // payload-bearing packet on the PID, NOT the previous
            // *PCR*-bearing packet — those are typically separated by
            // many PES-continuation packets when PCR_PID == video_PID).
            // Uses the *emitted* CC (post any rewrite) so the tracker
            // matches what the receiver sees.
            let afc = (if rewritten { buf[3] } else { pkt[3] } >> 4) & 0b11;
            let has_payload = afc == 0b01 || afc == 0b11;
            let on_pcr_pid = self.pcr_pids.is_empty() || self.pcr_pids.contains(&pid);
            if has_payload && on_pcr_pid {
                let emitted_cc = if rewritten { buf[3] & 0x0F } else { pkt[3] & 0x0F };
                self.last_cc_on_pcr_pid.insert(pid, emitted_cc);
            }

            if rewritten {
                out.extend_from_slice(&buf);
            } else {
                out.extend_from_slice(pkt);
            }
        }
        // The upstream steps named this chunk's PCRs only.
        self.upstream_pcr_steps.clear();
        self.mark_first_packets(out, start);
    }

    /// As if a packet had gone out on every PID already, so none takes the
    /// mark [`Self::mark_first_packets`] puts on the first: for the tests
    /// whose subject is what comes after, byte for byte.
    #[cfg(test)]
    fn without_start_marks(mut self) -> Self {
        self.di_marked.fill(u64::MAX);
        self
    }

    /// Set `discontinuity_indicator` on the first packet this rewriter
    /// emits on each PID (from `start` in `out`), or — on a packet with no
    /// adaptation field to carry it — send an adaptation-field-only packet
    /// with it just ahead, its CC one before the packet's (an
    /// adaptation-field-only packet repeats the CC before it, so the packet
    /// still follows on). A rewriter is built when its input starts: on a
    /// flow restart, the receiver's last packet on each PID came from the
    /// previous instance, and the first from this one carries whatever CC
    /// the source has reached (or the rewriter's own, on PSI) — the same
    /// as that last one 1 time in 16, with other bytes, which a strict
    /// receiver drops as a duplicate (ISO/IEC 13818-1 §2.4.3.3): the first
    /// audio PES after 7 of 20 restarts, 170-320 ms in. With the DI the
    /// standard says the CC may start anew there, so it never reads as one.
    fn mark_first_packets(&mut self, out: &mut Vec<u8>, start: usize) {
        let mut carriers: Vec<(usize, [u8; TS_PACKET_SIZE])> = Vec::new();
        let mut at = start;
        while at + TS_PACKET_SIZE <= out.len() {
            let pkt = &mut out[at..at + TS_PACKET_SIZE];
            let pid = ts_pid(pkt);
            let (word, bit) = (pid as usize >> 6, 1u64 << (pid & 63));
            if pkt[0] == TS_SYNC_BYTE && pid != NULL_PID && self.di_marked[word] & bit == 0 {
                self.di_marked[word] |= bit;
                if !set_discontinuity_indicator(pkt) {
                    let cc = pkt[3] & 0x0F;
                    let before = if ts_has_payload(pkt) { cc.wrapping_sub(1) & 0x0F } else { cc };
                    carriers.push((at - start, di_carrier_packet(pid, before)));
                }
            }
            at += TS_PACKET_SIZE;
        }
        if carriers.is_empty() {
            return;
        }
        let emitted = out.split_off(start);
        let mut from = 0;
        for (rel, carrier) in carriers {
            out.extend_from_slice(&emitted[from..rel]);
            out.extend_from_slice(&carrier);
            from = rel;
        }
        out.extend_from_slice(&emitted[from..]);
    }

    /// Whether `pid` can carry PES the gate must hold: not PSI / SI, not a
    /// PMT PID, not null, and not learned as a section stream.
    fn gates_pes(&self, pid: u16, on_pmt_pid: bool) -> bool {
        pid > 0x1F
            && pid != NULL_PID
            && !on_pmt_pid
            && !matches!(self.pid_role.get(&pid), Some(PidRole::Sections))
    }

    /// The PES gate is about to hold a PES on `pid` stamped `ts_90k`
    /// (DTS, else PTS). Account it, and when the gate has now held
    /// [`PES_HOLD_WINDOW_27MHZ`] of PES time on this PID — forward steps
    /// only, each capped at 1 s, so neither a wrap nor a jump expires it on
    /// its own — or of wall time, give up waiting: with no anchor, pass PES
    /// on the source clock until a PCR arrives; with an anchor but no PMT,
    /// take the same source-clock fallback a PCR-timed expiry takes.
    /// Returns `true` when this PES must pass.
    fn pes_hold_expired(&mut self, pid: u16, ts_90k: Option<u64>) -> bool {
        let now = std::time::Instant::now();
        let since = *self.pes_hold_since.get_or_insert(now);
        let g = self.pes_gate.entry(pid).or_default();
        if let Some(ts) = ts_90k {
            if let Some(prev) = g.last_held_90k {
                let step = (ts + (1 << 33) - prev) % (1 << 33);
                if step < (1 << 32) {
                    g.held_27mhz += (step * 300).min(27_000_000);
                }
            }
            g.last_held_90k = Some(ts);
        }
        let expired = g.held_27mhz >= PES_HOLD_WINDOW_27MHZ
            || now.duration_since(since).as_nanos() as u64 * 27 / 1_000 >= PES_HOLD_WINDOW_27MHZ;
        if !expired {
            return false;
        }
        for g in self.pes_gate.values_mut() {
            g.last_held_90k = None;
            g.held_27mhz = 0;
        }
        self.pes_hold_since = None;
        if self.anchor.established {
            self.fall_back_unlearned();
        } else {
            self.fall_back_no_pcr();
        }
        true
    }

    /// No PCR on a PCR PID arrived while the PES gate held
    /// [`PES_HOLD_WINDOW_27MHZ`]: PES pass with their source timestamps —
    /// there is no regenerated PCR for them to disagree with — until a PCR
    /// establishes the anchor, which then carries DI=1. Warning
    /// `clock_rewrite_no_pcr`.
    fn fall_back_no_pcr(&mut self) {
        self.clock_passthrough_no_pcr = true;
        self.pending_di = true;
        let mut pcr_pids: Vec<u16> = self.pcr_pids.iter().copied().collect();
        pcr_pids.sort_unstable();
        let message = format!(
            "no PCR arrived on the program's PCR PID within {} ms of held PES — passing PES \
             timestamps through on the source clock until one does",
            PES_HOLD_WINDOW_27MHZ / 27_000
        );
        tracing::warn!(?pcr_pids, error_code = "clock_rewrite_no_pcr", "ts_pts_rewriter: {message}");
        self.warn(
            &message,
            serde_json::json!({
                "error_code": "clock_rewrite_no_pcr",
                "pcr_pids": pcr_pids,
                "waited_ms": PES_HOLD_WINDOW_27MHZ / 27_000,
            }),
        );
    }

    /// Anchor offset in 90 kHz ticks (= (anchor.out_27mhz -
    /// anchor.src_27mhz) / 300), 33-bit wrap-safe. Adding this to any
    /// source PTS (in 90 kHz) gives the equivalent output PTS.
    /// Used by SCTE-35 pts_adjustment rewrite so the receiver sees
    /// splice events at the correct moment relative to the regenerated
    /// PCR.
    fn anchor_offset_90k(&self) -> u64 {
        (pcr_fwd_27mhz(self.anchor.out_27mhz, self.anchor.src_27mhz) / 300) & 0x1_FFFF_FFFF
    }

    /// The output value (27 MHz, reduced) of source value `src_27mhz` by
    /// the anchor: `out + (src − anchor.src)` in the modular PCR space.
    fn anchored_27mhz(&self, src_27mhz: u64) -> u64 {
        anchored_27mhz(&self.anchor, src_27mhz)
    }

    /// Record that PSI (PAT or PMT) just flowed — resets the PSI_RR
    /// timer so the injection guard doesn't fire on top of source PSI.
    fn note_psi_emitted(&mut self) {
        self.last_psi_emit_master_27mhz = Some(self.pacer.now_27mhz());
    }

    /// Stamp the rewriter's per-PID monotonic continuity counter onto
    /// `buf[3]` and update the tracker. Called for every emitted PSI
    /// packet (natural emit + PSI_RR cached injection) so the on-wire
    /// CC sequence stays monotonic across the rewriter's lifetime
    /// regardless of how many cached injections fire between source
    /// PSI packets.
    ///
    /// First emit on a PID seeds the tracker from `buf[3]`'s low
    /// nibble — preserves continuity with upstream's `rewrite_cc`
    /// value so cold start doesn't introduce a one-tick jump.
    fn stamp_psi_cc(&mut self, pid: u16, buf: &mut [u8; TS_PACKET_SIZE]) {
        // An adaptation-field-only packet repeats the previous payload CC
        // (ISO/IEC 13818-1 §2.4.3.3); only a payload packet advances it.
        let has_payload = buf[3] & 0x10 != 0;
        let next_cc = match self.psi_emit_cc.get(&pid).copied() {
            Some(prev) if has_payload => (prev + 1) & 0x0F,
            Some(prev) => prev,
            None => buf[3] & 0x0F,
        };
        buf[3] = (buf[3] & 0xF0) | next_cc;
        self.psi_emit_cc.insert(pid, next_cc);
    }

    /// PSI_RR guard: when no PSI has flowed in the configured window
    /// (TR 101 290 §PAT_error / §PMT_error: 500 ms max), inject cached
    /// PAT + all cached PMT packets ahead of the current source
    /// packet. No-op when:
    /// - the cache is empty (haven't seen source PSI yet), or
    /// - the timer hasn't expired, or
    /// - this is the very first call (no baseline).
    ///
    /// Injection updates the timer so we don't re-fire until the
    /// next 500 ms window.
    fn maybe_inject_psi_padding(&mut self, out: &mut Vec<u8>) {
        let last = match self.last_psi_emit_master_27mhz {
            Some(v) => v,
            None => return,
        };
        if self.cached_pat.is_none() && self.cached_pmts.is_empty() {
            return;
        }
        let master_now = self.pacer.now_27mhz();
        // The master clock wraps with the PCR space: the gap is modular. A
        // backward one (a master that stepped) waits.
        let gap = pcr_diff_27mhz(master_now, last);
        if gap < PSI_RR_MAX_27MHZ as i64 {
            return;
        }
        // Rewrite CC on every cached PSI packet before emitting so the
        // receiver sees a monotonic CC sequence on PID 0 (and each PMT
        // PID) across natural emits + injections. Cached bytes carry
        // the CC stamped at observe time, which would collide with
        // subsequent natural source PSI if emitted verbatim. See
        // [`Self::stamp_psi_cc`].
        if let Some(pat) = self.cached_pat {
            let mut buf = pat;
            self.stamp_psi_cc(PAT_PID, &mut buf);
            out.extend_from_slice(&buf);
        }
        // Iterate deterministically — sort by PID so reading the
        // output is predictable in tests.
        let mut pmt_pids: Vec<u16> = self.cached_pmts.keys().copied().collect();
        pmt_pids.sort_unstable();
        for pid in pmt_pids {
            // The whole unit, each packet on the next CC: a multi-packet PMT
            // re-emitted as its first packet alone is no PMT at all.
            let unit = self.cached_pmts.get(&pid).cloned().unwrap_or_default();
            for mut buf in unit {
                self.stamp_psi_cc(pid, &mut buf);
                out.extend_from_slice(&buf);
            }
        }
        self.last_psi_emit_master_27mhz = Some(master_now);
        tracing::debug!(
            "ts_pts_rewriter: PSI_RR injection (gap was {} ms)",
            gap / 27_000
        );
    }

    /// Inject synthetic PCR-only AF padding packets ahead of the
    /// upcoming source PCR packet when the inter-PCR gap would exceed
    /// `PCR_RR_MAX_27MHZ` (40 ms, TR 101 290 §PCR_RR). Synthetics
    /// carry interpolated PCR values at 40 ms intervals between the
    /// last emitted PCR and `next_out_pcr`. AF-only (`adaptation_field
    /// _control = 0b10`) keeps continuity_counter pinned to the last
    /// source CC observed on this PID — receivers tolerate this
    /// because the spec mandates AF-only packets do not advance CC.
    fn maybe_inject_pcr_rr_padding(
        &mut self,
        pid: u16,
        cc: u8,
        next_out_pcr_27mhz: u64,
        out: &mut Vec<u8>,
    ) {
        let last = match self.last_emitted_out_pcr_27mhz {
            Some(v) => v,
            None => return, // first PCR — nothing to pad against
        };
        let gap = pcr_fwd_27mhz(next_out_pcr_27mhz, last);
        // Only pad forward gaps within sane bounds. Backward / huge
        // forward jumps already had `set_di` raised on the source
        // packet; don't pad those (would emit absurd counts of padding).
        if gap == 0 || gap >= PCR_MODULUS_27MHZ / 2 {
            return;
        }
        if gap <= PCR_RR_MAX_27MHZ {
            return;
        }
        let n_intervals = (gap / PCR_RR_MAX_27MHZ) as usize;
        // We need (n_intervals - 1) synthetic packets to bring max
        // inter-PCR to exactly PCR_RR_MAX_27MHZ. Cap to protect against
        // pathological source gaps (e.g. dropped seconds).
        let n_inject = (n_intervals.saturating_sub(1)).min(PCR_RR_MAX_INJECTIONS);
        for i in 1..=n_inject {
            let synth_pcr = last.wrapping_add(PCR_RR_MAX_27MHZ * i as u64) % PCR_MODULUS_27MHZ;
            let synth = build_synthetic_pcr_packet(pid, cc, synth_pcr);
            out.extend_from_slice(&synth);
        }
    }

    /// Compute output PCR from input PCR using the shared anchor.
    /// Returns `(new_pcr_27mhz, set_di)` where `set_di` is true when
    /// the caller must flag DI=1 on the emitted packet (TR 101 290
    /// §PCR_DR requirement on every PCR discontinuity).
    ///
    /// First PCR establishes the anchor; subsequent PCRs use anchor +
    /// source-delta.
    ///
    /// A >500 ms **backward** source jump re-anchors with a master-delta
    /// bridge so output stays monotonic, DI=1. A smaller backward step is
    /// the source's own and passes through as the step it is — DI and all
    /// when the source set it. That is deliberate for an upstream transcode
    /// chain raising its PCR delay (`ts_pcr_remux`): it steps only its PCR
    /// back, with DI, and keeps every PES timestamp continuous. Bridging
    /// that step would keep the output PCR monotonic only by moving every
    /// PES timestamp on the flow forward by the raise instead — an audio
    /// hole and a held frame on every PTS-driven output (HLS, CMAF, WebRTC,
    /// RTMP, display).
    ///
    /// A >500 ms **forward** jump splits two ways on whether the wall clock
    /// witnessed it. If real elapsed time accounts for the jump (a live edit
    /// point, a splice), it passes through — that preserves PCR_FO rate
    /// accuracy; an upstream audio re-encode follows the jump on its own
    /// PES PTS (`ts_audio_replace` re-anchors on any step over 500 ms), so
    /// nothing needs telling. If the jump is *unwitnessed* by more than
    /// 500 ms (a file loop wrap: source PCR leaps a whole programme duration
    /// while only milliseconds of wall clock passed), it is bridged like the
    /// backward case, because passing it through injects that leap into the
    /// presentation timeline and the display sheds frames to absorb it. Both
    /// bridges are clamped — see [`MAX_BRIDGE_ADVANCE_27MHZ`] for the
    /// trade-off that clamp makes. DI=1 on every discontinuity either way.
    fn rewrite_pcr_value(&mut self, src_pcr_27mhz: u64) -> (u64, bool) {
        let master_now = self.pacer.now_27mhz();

        if !self.anchor.established {
            if std::mem::take(&mut self.clock_passthrough_no_pcr) {
                tracing::info!(
                    "ts_pts_rewriter: first PCR after the no-PCR fallback — regenerating PCR / \
                     PES timestamps from here (DI=1)"
                );
            }
            self.anchor.src_27mhz = src_pcr_27mhz;
            self.anchor.out_27mhz = pcr_add_27mhz(master_now, -(PCR_PREROLL_27MHZ as i64));
            self.anchor.last_src_pcr_27mhz = src_pcr_27mhz;
            self.anchor.last_master_27mhz = master_now;
            self.anchor.established = true;
            return (self.anchor.out_27mhz, false);
        }

        // A step an input transcode's PCR stage made itself is taken out
        // before the step is judged (see `note_upstream_pcr_steps`): what
        // is left is the source's own, and the stage's passes through.
        //
        // Both clocks wrap every 26.5 h (2^33 × 300 ticks), and neither
        // wrap is a discontinuity: every step and every anchored value is
        // taken in the modular PCR space. The step used to be a plain
        // difference, so a source's own wrap read as a backward jump of
        // the whole modulus — bridged, with DI — and the anchored values
        // were u64 sums, which across the wrap left `2^64 mod (2^33 × 300)`
        // in them: a PES past the wrap from an anchor just below it went
        // out 16 543.6 s back (the media-player loop's IDR, see
        // `pcr_fwd_27mhz`).
        let delta_src = pcr_diff_27mhz(src_pcr_27mhz, self.anchor.last_src_pcr_27mhz)
            + self.take_upstream_step(src_pcr_27mhz);
        let delta_master =
            pcr_diff_27mhz(master_now, self.anchor.last_master_27mhz).max(0) as u64;
        let mut set_di = false;

        // Industry-standard remux discontinuity handling:
        //
        // - **Backward jumps** (delta_src ≤ -500 ms): bridge with master
        //   elapsed so output PCR stays monotonic. PCR going backward
        //   is a clock fault to every receiver; we must never propagate
        //   it. Real source discontinuities (encoder restart, splice
        //   insertion, loop wrap on a source that resets PCR to file
        //   start) hit this path. DI=1 flagged.
        //
        // - **Forward jumps** (delta_src > +500 ms): pass through *if the
        //   wall clock witnessed them*, else bridge. Receivers tolerate a
        //   forward PCR jump (with DI=1 they re-anchor cleanly), and passing
        //   an edit point or SCTE-35 splice through preserves PCR_FO accuracy
        //   (TR 101 290 ±30 ppm). But a file-loop boundary
        //   (`ffmpeg -stream_loop`) leaps a whole programme duration in
        //   milliseconds of real time; passing that through puts the leap in
        //   the presentation timeline, and the display sheds frames forever
        //   trying to absorb it. The `unwitnessed` test below separates the
        //   two — see the block comment there for the hardware evidence.
        //   Truncating with a master-clock bridge would accumulate
        //   negative rate drift across each jump. DI=1 flagged so
        //   strict receivers don't alarm.
        //
        // - **Continuous segment** (|delta_src| ≤ 500 ms): anchor stays
        //   put, source-delta drives output, no DI.
        if delta_src < -(DISCONTINUITY_THRESHOLD_27MHZ as i64) {
            let out_at_last = self.anchored_27mhz(self.anchor.last_src_pcr_27mhz);
            let bridge = delta_master.min(MAX_BRIDGE_ADVANCE_27MHZ);
            self.anchor.src_27mhz = src_pcr_27mhz;
            self.anchor.out_27mhz = pcr_add_27mhz(out_at_last, bridge as i64);
            set_di = true;
            tracing::info!(
                src_pcr_27mhz,
                delta_src_27mhz = delta_src,
                delta_master_27mhz = delta_master,
                bridge_27mhz = bridge,
                "ts_pts_rewriter: backward PCR discontinuity bridged (DI=1)"
            );
        } else if delta_src > DISCONTINUITY_THRESHOLD_27MHZ as i64 {
            set_di = true;
            // Forward jumps split into two physically different cases,
            // told apart by whether the wall clock witnessed the gap.
            //
            // A **real** gap — live feed off-air, splice, edit point —
            // advances master by roughly as much as the source: the
            // content really was absent for that long. Passing it
            // through preserves PCR_FO rate accuracy (TR 101 290
            // ±30 ppm); bridging would accumulate negative rate drift
            // across every jump.
            //
            // An **artificial** jump — a file looping in the media
            // player — advances source PCR by the wrap delta while real
            // elapsed time is ~one packet interval. Passing that through
            // makes the output timeline gain that delta over the wall
            // clock on *every* loop, cumulatively. Hardware-measured on
            // bilby-bite: a 20.4 s video-only clip wraps +0.797 s per
            // loop (3.9 % ahead per iteration), and the display — pacing
            // to a PTS timeline running ever further ahead of real time —
            // decays from 30 fps presented to 10-17 fps with
            // `frames_dropped_mpsc_full` climbing without bound. The same
            // content at a 180 s loop period (0.44 % per iteration) is
            // fine, and the same content muxed to MP4 is fine, because
            // neither accumulates. Bridging with master elapsed keeps the
            // output wall-clock-true, exactly as the backward-jump arm
            // above already does.
            //
            // It first showed on a video-only clip: at the time an input
            // audio re-encode silence-padded every such jump, which kept
            // an audio-mastered display in step on sources with audio
            // (that pad is gone — the re-encoded audio follows its own
            // PES PTS). The jump is also smaller than the display's 5 s
            // `pts_jump` re-anchor threshold, so it never trips a
            // discontinuity reset — it just accumulates silently.
            let unwitnessed = (delta_src as u64).saturating_sub(delta_master);
            if unwitnessed > DISCONTINUITY_THRESHOLD_27MHZ {
                let out_at_last = self.anchored_27mhz(self.anchor.last_src_pcr_27mhz);
                let bridge = delta_master.min(MAX_BRIDGE_ADVANCE_27MHZ);
                self.anchor.src_27mhz = src_pcr_27mhz;
                self.anchor.out_27mhz = pcr_add_27mhz(out_at_last, bridge as i64);
                tracing::info!(
                    src_pcr_27mhz,
                    delta_src_27mhz = delta_src,
                    delta_master_27mhz = delta_master,
                    bridge_27mhz = bridge,
                    "ts_pts_rewriter: unwitnessed forward PCR jump bridged (DI=1)"
                );
            } else {
                tracing::info!(
                    src_pcr_27mhz,
                    delta_src_27mhz = delta_src,
                    delta_master_27mhz = delta_master,
                    "ts_pts_rewriter: forward PCR discontinuity passed through (DI=1)"
                );
            }
        }

        self.anchor.last_src_pcr_27mhz = src_pcr_27mhz;
        self.anchor.last_master_27mhz = master_now;

        (self.anchored_27mhz(src_pcr_27mhz), set_di)
    }

    /// Compute output PES PTS (and DTS if present) from input values
    /// using the shared anchor. Preserves source PCR→PTS pre-roll and
    /// PTS→DTS delta naturally because both are anchored on
    /// `anchor.src_27mhz`.
    fn rewrite_pes_values(
        &self,
        src_pts_90k: u64,
        src_dts_90k: Option<u64>,
        is_audio: bool,
    ) -> (u64, Option<u64>) {
        if !self.anchor.established {
            // No PCR seen yet — pass through. Real broadcast streams
            // have PCR ≤ 40 ms, so this is brief at flow start.
            return (src_pts_90k, src_dts_90k);
        }

        let lipsync_90k = if is_audio {
            self.pacer.lipsync_offset_90k()
        } else {
            0
        };

        let new_pts = compute_anchored_value(&self.anchor, src_pts_90k, lipsync_90k);
        let new_dts = src_dts_90k.map(|d| compute_anchored_value(&self.anchor, d, lipsync_90k));
        (new_pts, new_dts)
    }

    /// Learn the PMT PIDs from a PAT, and cache it for PSI_RR. A PAT
    /// announcing the next one (`current_next_indicator` 0) is neither: read
    /// as the PAT, one naming other PMT PIDs made the rewriter forget the
    /// program it had learned — its roles, the PCR PID — and a PSI_RR
    /// repetition could re-send it as the last copy of the PAT, which no
    /// receiver honouring the indicator takes for the PAT in force; one
    /// naming two programs latched the MPTS passthrough for good (edge#212).
    /// A packet carrying it ahead of the PAT in force is read, and cached,
    /// for the PAT in force behind it where that ends in the packet
    /// ([`pat_section_offset`]); one running on is passed over.
    fn observe_pat(&mut self, pkt: &[u8]) {
        let Some(sec_off) = pat_section_offset(pkt) else {
            return;
        };
        // Always cache the bytes so PSI_RR injection has something to
        // emit when source PSI cadence is sparse — independent of
        // whether the version actually changed.
        let mut cached = [0u8; TS_PACKET_SIZE];
        cached.copy_from_slice(pkt);
        self.cached_pat = Some(cached);

        if sec_off + 8 > TS_PACKET_SIZE {
            return;
        }
        let version = (pkt[sec_off + 5] >> 1) & 0x1F;
        let programs = parse_pat_programs_at(pkt, sec_off);
        if !programs.is_empty() {
            self.pat_seen = true;
        }
        if self.last_pat_version == Some(version) {
            // Same version is normally the same PAT. A spliced source — a
            // playlist of files that all carry version 0 — can move to a
            // different program layout without bumping it, so a PAT whose
            // PMT PIDs differ still counts as new, provided its CRC verifies
            // (a damaged repeat must not tear down what was learned).
            let pids: HashSet<u16> = programs.iter().map(|(_, p)| *p).collect();
            if pids == self.pmt_pids || !super::ts_parse::verify_psi_crc(pkt, sec_off) {
                return;
            }
        }
        self.last_pat_version = Some(version);

        // MPTS guard: any PAT showing > 1 program latches the rewriter
        // into verbatim-passthrough mode permanently. See
        // `mpts_passthrough_latch` doc-comment for the SPTS-only
        // `ClockAnchor` rationale. The check runs before the PMT-PID
        // diff math below so the latch reflects the program count
        // implied by THIS PAT, not the cumulative cache of previous
        // PMT-PIDs (which can be stale after PMT removal).
        if !self.mpts_passthrough_latch && programs.len() > 1 {
            self.mpts_passthrough_latch = true;
            if self.anchor.established {
                self.latch_di = self.pcr_pids.clone();
            }
            tracing::info!(
                program_count = programs.len(),
                "ts_pts_rewriter: MPTS detected — latching into verbatim passthrough \
                 (use upstream `program_number` filter to down-select to SPTS for muxer-mode)"
            );
        }
        let new_pmt_pids: HashSet<u16> = programs.into_iter().map(|(_, p)| p).collect();
        let lost: Vec<u16> = self.pmt_pids.difference(&new_pmt_pids).copied().collect();
        for pid in lost {
            self.last_pmt_versions.remove(&pid);
            self.cached_pmts.remove(&pid);
            self.pmt_units.remove(&pid);
            self.forget_program(pid);
        }
        self.pmt_pids = new_pmt_pids;
    }

    /// Forget what the PMT on `pmt_pid` taught — its PCR PID and PES roles,
    /// unless another learned program claims them — and, when no learned
    /// PMT remains, re-arm the roles-unlearned window: PCR regeneration
    /// continues, but if the new program's PMT cannot be learned within
    /// [`ROLES_UNLEARNED_WINDOW_27MHZ`] the source clock passes through, as
    /// at start-up. Without this the invariant latched once per rewriter:
    /// a later program whose PMT could not be parsed kept a regenerated
    /// PCR over source-clock PES timestamps.
    fn forget_program(&mut self, pmt_pid: u16) {
        let Some((pcr, es)) = self.learned_by_pmt.remove(&pmt_pid) else {
            return;
        };
        let claimed = |pid: u16, l: &HashMap<u16, (Option<u16>, Vec<u16>)>| {
            l.values().any(|(p, e)| *p == Some(pid) || e.contains(&pid))
        };
        for es_pid in es {
            if !claimed(es_pid, &self.learned_by_pmt) {
                self.pid_role.remove(&es_pid);
                self.scte35_pids.remove(&es_pid);
            }
        }
        if let Some(pcr) = pcr
            && !claimed(pcr, &self.learned_by_pmt)
        {
            self.pcr_pids.remove(&pcr);
        }
        if self.learned_by_pmt.is_empty() && self.pmt_learned {
            self.pmt_learned = false;
            self.unlearned_src_27mhz = 0;
            self.unlearned_last_pcr = None;
            self.unlearned_pcr_pid = None;
            tracing::info!(
                pmt_pid,
                "ts_pts_rewriter: the PAT dropped the learned program — re-learning roles \
                 (source clock passes through if no PMT is learned within {} ms)",
                ROLES_UNLEARNED_WINDOW_27MHZ / 27_000
            );
        }
    }

    /// Feed one packet on a PMT PID through its unit collector: cache each
    /// complete PMT unit (every packet of it) carrying a PMT in force for
    /// PSI_RR injection, and learn PCR PIDs and ES roles from every
    /// complete PMT section in force. Walking every section (not just the
    /// one at the pointer target) is what finds a PMT sitting behind a
    /// user-private table on its PID. A PMT announcing the next one
    /// (`current_next_indicator` 0) teaches nothing: read as the table, it
    /// alternated with the one in force, so its version read as a change at
    /// every repetition and its streams' roles replaced the program's.
    fn observe_pmt(&mut self, pkt: &[u8]) {
        let pmt_pid = ts_pid(pkt);
        let mut sections: Vec<Vec<u8>> = Vec::new();
        let collector = self.pmt_units.entry(pmt_pid).or_insert_with(PsiUnitCollector::pmt);
        let unit = collector.push_packet(pkt, |s| {
            if s.first() == Some(&0x02) && s.len() >= 16 && !announces_next(s, 0) {
                sections.push(s.to_vec());
            }
        });
        if let Some(unit) = unit {
            self.cached_pmts.insert(pmt_pid, unit);
        }
        for section in sections {
            self.learn_pmt_section(pmt_pid, &section);
        }
    }

    fn learn_pmt_section(&mut self, pmt_pid: u16, sec: &[u8]) {
        let version = (sec[5] >> 1) & 0x1F;
        if self.pmt_learned && self.last_pmt_versions.get(&pmt_pid) == Some(&version) {
            return;
        }
        self.last_pmt_versions.insert(pmt_pid, version);
        let section_length = (((sec[1] & 0x0F) as usize) << 8) | (sec[2] as usize);
        let data_end = (3 + section_length).min(sec.len()).saturating_sub(4);
        // PCR_PID at bytes 8..10 (13-bit, top 3 reserved).
        let pcr_pid = (((sec[8] & 0x1F) as u16) << 8) | (sec[9] as u16);
        if pcr_pid != 0x1FFF {
            self.pcr_pids.insert(pcr_pid);
        }
        let mut es_pids = Vec::new();
        let program_info_length = (((sec[10] & 0x0F) as usize) << 8) | (sec[11] as usize);
        let mut pos = 12 + program_info_length;
        while pos + 5 <= data_end {
            let stream_type = sec[pos];
            let es_pid = (((sec[pos + 1] & 0x1F) as u16) << 8) | (sec[pos + 2] as u16);
            let es_info_length = (((sec[pos + 3] & 0x0F) as usize) << 8) | (sec[pos + 4] as usize);
            // ES-info descriptor loop (clamped to the section bounds) —
            // discriminates DVB 0x06 audio (AC-3/E-AC-3/AAC-LATM/DTS by
            // descriptor) from teletext / subtitling on the same
            // stream_type.
            let es_info_end = (pos + 5 + es_info_length).min(data_end);
            let es_info = &sec[pos + 5..es_info_end];
            self.pid_role.insert(es_pid, classify_es(stream_type, es_info));
            es_pids.push(es_pid);
            // SCTE-35 splice-info PID: stream_type 0x86 (per SCTE 35 §6).
            // Track separately so the rewriter can adjust pts_adjustment
            // under muxer mode (otherwise splice events fire at the wrong
            // moment because PCR/PES PTS have been re-anchored).
            if stream_type == 0x86 {
                self.scte35_pids.insert(es_pid);
            }
            pos += 5 + es_info_length;
        }
        self.learned_by_pmt
            .insert(pmt_pid, ((pcr_pid != 0x1FFF).then_some(pcr_pid), es_pids));
        if !self.pmt_learned {
            self.pmt_learned = true;
            if self.clock_passthrough_unlearned {
                // Roles known at last: regenerate from here. The anchor
                // re-establishes on the next PCR, which carries DI=1 for
                // the switch back onto the master timeline.
                self.clock_passthrough_unlearned = false;
                self.anchor = ClockAnchor::default();
                self.last_emitted_out_pcr_27mhz = None;
                self.pending_di = true;
                tracing::info!(
                    pmt_pid,
                    "ts_pts_rewriter: PMT learned after the source-clock fallback — \
                     regenerating PCR / PES timestamps from the next PCR (DI=1)"
                );
            }
        }
    }

    /// Account source time while PCR is being rewritten without a learned
    /// PMT, and fall back to the source clock once
    /// [`ROLES_UNLEARNED_WINDOW_27MHZ`] expires.
    fn note_unlearned_pcr(&mut self, pid: u16, src_pcr: u64) {
        if self.clock_passthrough_unlearned
            || *self.unlearned_pcr_pid.get_or_insert(pid) != pid
        {
            return;
        }
        if let Some(prev) = self.unlearned_last_pcr {
            let delta = (src_pcr + PCR_MODULUS_27MHZ - prev) % PCR_MODULUS_27MHZ;
            // Forward steps only, each capped at 1 s, so a discontinuity or
            // a wrap cannot expire the window on its own.
            if delta < PCR_MODULUS_27MHZ / 2 {
                self.unlearned_src_27mhz += delta.min(27_000_000);
            }
        }
        self.unlearned_last_pcr = Some(src_pcr);
        if self.unlearned_src_27mhz < ROLES_UNLEARNED_WINDOW_27MHZ {
            return;
        }
        self.fall_back_unlearned();
    }

    /// The roles-unlearned window expired — on source-PCR time, or on the
    /// PES gate's PES / wall time: pass the source clock through and raise
    /// `clock_rewrite_pmt_not_learned`.
    fn fall_back_unlearned(&mut self) {
        if self.clock_passthrough_unlearned {
            return;
        }
        self.clock_passthrough_unlearned = true;
        self.pending_di = self.anchor.established;
        let pmt_pids: Vec<u16> = {
            let mut v: Vec<u16> = self.pmt_pids.iter().copied().collect();
            v.sort_unstable();
            v
        };
        let message = format!(
            "no PMT could be parsed within {} ms of the first PCR — passing the source clock \
             through (PCR / PTS not regenerated) so PCR and PES timestamps stay consistent",
            ROLES_UNLEARNED_WINDOW_27MHZ / 27_000
        );
        tracing::warn!(?pmt_pids, error_code = "clock_rewrite_pmt_not_learned", "ts_pts_rewriter: {message}");
        self.warn(
            &message,
            serde_json::json!({
                "error_code": "clock_rewrite_pmt_not_learned",
                "pmt_pids": pmt_pids,
                "waited_ms": ROLES_UNLEARNED_WINDOW_27MHZ / 27_000,
            }),
        );
    }
}

/// The output value (27 MHz, reduced) of source value `src_27mhz`:
/// `anchor.out + (src − anchor.src)` in the modular PCR space — the forward
/// distance, so an anchor held past half the modulus still maps right.
fn anchored_27mhz(anchor: &ClockAnchor, src_27mhz: u64) -> u64 {
    pcr_add_27mhz(anchor.out_27mhz, pcr_fwd_27mhz(src_27mhz, anchor.src_27mhz) as i64)
}

/// Anchored value computation — shared by PES PTS, DTS, and PCR paths.
fn compute_anchored_value(anchor: &ClockAnchor, src_pts_90k: u64, lipsync_90k: i64) -> u64 {
    let src_pts_27mhz = (src_pts_90k & 0x1_FFFF_FFFF) * 300;
    let out_pts_90k = anchored_27mhz(anchor, src_pts_27mhz) / 300;
    let with_lipsync = (out_pts_90k as i64).wrapping_add(lipsync_90k);
    (with_lipsync as u64) & 0x1_FFFF_FFFF
}

/// Rewrite the 33-bit `pts_adjustment` field in a SCTE-35
/// `splice_info_section` payload of a PUSI=1 TS packet, then
/// recompute the section CRC. Returns `None` if the packet layout
/// doesn't match a splice_info_section (caller passes through
/// unchanged).
///
/// SCTE-35 section layout (per SCTE 35 §9):
/// ```text
/// pointer_field            (1)
/// table_id = 0xFC          (1)
/// section_syntax_indicator (1 bit) | private (1) | reserved (2)
///   | section_length       (12 bits)
/// protocol_version         (8)
/// encrypted_packet         (1)
/// encryption_algorithm     (6)
/// pts_adjustment           (33 bits) ← this field
/// cw_index                 (8)
/// tier                     (12)
/// splice_command_length    (12)
/// ...
/// CRC_32                   (32) ← recomputed
/// ```
fn rewrite_scte35_pts_adjustment(
    pkt: &mut [u8; TS_PACKET_SIZE],
    offset_90k: u64,
) -> Option<()> {
    // Locate payload start (skip AF if present).
    let afc = (pkt[3] >> 4) & 0x03;
    let payload_offset: usize = match afc {
        0b01 => 4,
        0b11 => {
            let af_len = pkt[4] as usize;
            5 + af_len
        }
        _ => return None,
    };
    if payload_offset >= TS_PACKET_SIZE {
        return None;
    }
    // PUSI packets carry a pointer_field byte first.
    let pointer = pkt[payload_offset] as usize;
    let sec_off = payload_offset + 1 + pointer;
    if sec_off + 12 > TS_PACKET_SIZE {
        return None;
    }
    // table_id must be 0xFC (splice_info_section).
    if pkt[sec_off] != 0xFC {
        return None;
    }
    let section_length =
        (((pkt[sec_off + 1] & 0x0F) as usize) << 8) | (pkt[sec_off + 2] as usize);
    let section_end = sec_off + 3 + section_length;
    if section_end > TS_PACKET_SIZE {
        // Multi-packet splice_info — not handled in this minimal pass.
        return None;
    }
    // pts_adjustment occupies bits in bytes sec_off+4..sec_off+9:
    //  byte 4 high bit = encrypted_packet, then 6 bits encryption_algo,
    //  then top bit of pts_adjustment. Bytes 5..9 = remaining 32 bits.
    let b4 = pkt[sec_off + 4];
    let src_pts_adj: u64 = (((b4 & 0x01) as u64) << 32)
        | ((pkt[sec_off + 5] as u64) << 24)
        | ((pkt[sec_off + 6] as u64) << 16)
        | ((pkt[sec_off + 7] as u64) << 8)
        | (pkt[sec_off + 8] as u64);
    let new_pts_adj = src_pts_adj.wrapping_add(offset_90k) & 0x1_FFFF_FFFF;
    pkt[sec_off + 4] = (b4 & 0xFE) | (((new_pts_adj >> 32) & 0x01) as u8);
    pkt[sec_off + 5] = ((new_pts_adj >> 24) & 0xFF) as u8;
    pkt[sec_off + 6] = ((new_pts_adj >> 16) & 0xFF) as u8;
    pkt[sec_off + 7] = ((new_pts_adj >> 8) & 0xFF) as u8;
    pkt[sec_off + 8] = (new_pts_adj & 0xFF) as u8;
    // Recompute CRC over section table_id..crc (exclusive of the 4 CRC
    // bytes themselves). mpeg2_crc32 inputs full coverage minus trailing
    // CRC; result becomes the trailing 4 bytes.
    if section_end < 4 || section_end - 4 < sec_off {
        return None;
    }
    let crc = mpeg2_crc32(&pkt[sec_off..section_end - 4]);
    pkt[section_end - 4] = (crc >> 24) as u8;
    pkt[section_end - 3] = (crc >> 16) as u8;
    pkt[section_end - 2] = (crc >> 8) as u8;
    pkt[section_end - 1] = (crc & 0xFF) as u8;
    Some(())
}

/// An adaptation-field-only packet on `pid` with CC `cc` whose only content
/// is `discontinuity_indicator` (the rest stuffing): what carries the DI
/// ahead of a first packet that has no adaptation field
/// ([`TsPtsRewriter::mark_first_packets`]).
fn di_carrier_packet(pid: u16, cc: u8) -> [u8; TS_PACKET_SIZE] {
    let mut pkt = [0xFFu8; TS_PACKET_SIZE];
    pkt[0] = TS_SYNC_BYTE;
    pkt[1] = (pid >> 8) as u8 & 0x1F;
    pkt[2] = pid as u8;
    pkt[3] = 0x20 | (cc & 0x0F); // AFC=10 (AF only)
    pkt[4] = 183;
    pkt[5] = 0x80; // discontinuity_indicator
    pkt
}

/// Construct a synthetic PCR-only padding packet:
/// `adaptation_field_control = 0b10` (AF only, no payload), AF length
/// 183 with PCR_flag set and 176 bytes of 0xFF stuffing. CC is the
/// caller-supplied last-observed CC on the PCR_PID (AF-only packets
/// MUST NOT advance CC per H.222.0 §2.4.3.3).
fn build_synthetic_pcr_packet(pid: u16, cc: u8, pcr_27mhz: u64) -> [u8; TS_PACKET_SIZE] {
    let mut pkt = [0xFFu8; TS_PACKET_SIZE];
    pkt[0] = TS_SYNC_BYTE;
    pkt[1] = ((pid >> 8) as u8) & 0x1F;          // PUSI=0, TEI=0
    pkt[2] = (pid & 0xFF) as u8;
    pkt[3] = 0x20 | (cc & 0x0F);                  // AFC=10 (AF only)
    pkt[4] = 183;                                  // AF length
    pkt[5] = 0x10;                                 // AF flags: PCR_flag=1
    let _ = write_pcr_field_in_packet(&mut pkt, pcr_27mhz);
    // bytes 12..188 stay 0xFF (stuffing)
    pkt
}

/// Overwrite the 6-byte PCR field inside a TS packet's adaptation
/// field. Returns `None` if the packet doesn't carry a PCR.
fn write_pcr_field_in_packet(pkt: &mut [u8; TS_PACKET_SIZE], pcr_27mhz: u64) -> Option<()> {
    if !ts_has_adaptation(pkt) {
        return None;
    }
    let af_len = pkt[4] as usize;
    if af_len < 7 {
        return None;
    }
    let flags = pkt[5];
    if flags & 0x10 == 0 {
        return None;
    }
    // PCR bytes start at offset 6 in the TS packet.
    let base = (pcr_27mhz / 300) & 0x1_FFFF_FFFF;
    let ext = (pcr_27mhz % 300) as u32;
    pkt[6] = ((base >> 25) & 0xFF) as u8;
    pkt[7] = ((base >> 17) & 0xFF) as u8;
    pkt[8] = ((base >> 9) & 0xFF) as u8;
    pkt[9] = ((base >> 1) & 0xFF) as u8;
    pkt[10] = (((base & 1) << 7) as u8) | 0x7E | (((ext >> 8) & 0x01) as u8);
    pkt[11] = (ext & 0xFF) as u8;
    Some(())
}

/// Overwrite the PES PTS (and DTS if `new_dts` is `Some`) fields in a
/// PUSI packet in place. Returns `None` if the layout doesn't match.
fn write_pes_timestamps(
    pkt: &mut [u8; TS_PACKET_SIZE],
    new_pts: u64,
    new_dts: Option<u64>,
) -> Option<()> {
    let afc = (pkt[3] >> 4) & 0x03;
    let payload_offset: usize = match afc {
        0b01 => 4,
        0b11 => {
            let af_len = pkt[4] as usize;
            5 + af_len
        }
        _ => return None,
    };
    if payload_offset + 14 > TS_PACKET_SIZE {
        return None;
    }
    {
        let payload = &pkt[payload_offset..];
        if payload[0] != 0x00 || payload[1] != 0x00 || payload[2] != 0x01 {
            return None;
        }
        let pts_dts_flags = (payload[7] >> 6) & 0x03;
        if pts_dts_flags != 0b10 && pts_dts_flags != 0b11 {
            return None;
        }
    }
    let pts_dts_flags = (pkt[payload_offset + 7] >> 6) & 0x03;
    let pts_marker_top_nibble = if pts_dts_flags == 0b11 { 0x30 } else { 0x20 };
    write_pts_5bytes(
        &mut pkt[payload_offset + 9..payload_offset + 14],
        pts_marker_top_nibble,
        new_pts,
    );
    if pts_dts_flags == 0b11
        && let Some(d) = new_dts {
            if payload_offset + 19 > TS_PACKET_SIZE {
                return None;
            }
            write_pts_5bytes(
                &mut pkt[payload_offset + 14..payload_offset + 19],
                0x10,
                d,
            );
        }
    Some(())
}

/// Encode a 33-bit value into a 5-byte PES PTS/DTS field per
/// ISO/IEC 13818-1 §2.4.3.7.
fn write_pts_5bytes(dst: &mut [u8], marker_top_nibble: u8, value_33bit: u64) {
    let v = value_33bit & 0x1_FFFF_FFFF;
    dst[0] = marker_top_nibble | (((v >> 29) as u8) & 0x0E) | 0x01;
    dst[1] = ((v >> 22) & 0xFF) as u8;
    dst[2] = (((v >> 14) as u8) & 0xFE) | 0x01;
    dst[3] = ((v >> 7) & 0xFF) as u8;
    dst[4] = (((v << 1) as u8) & 0xFE) | 0x01;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::master_clock::{MasterClockHandle, MasterClockKind, WallclockMaster};

    /// Build a PUSI TS packet on `pid` whose payload is a PES with
    /// PTS only.
    fn build_pes_packet_pts_only(pid: u16, pts: u64) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40 | (((pid >> 8) as u8) & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x10;
        let p = 4;
        pkt[p] = 0x00;
        pkt[p + 1] = 0x00;
        pkt[p + 2] = 0x01;
        pkt[p + 3] = 0xE0;
        pkt[p + 4] = 0x00;
        pkt[p + 5] = 0x00;
        pkt[p + 6] = 0x80;
        pkt[p + 7] = 0x80;
        pkt[p + 8] = 0x05;
        write_pts_5bytes(&mut pkt[p + 9..p + 14], 0x20, pts);
        pkt
    }

    fn build_pes_packet_pts_and_dts(
        pid: u16,
        pts: u64,
        dts: u64,
    ) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40 | (((pid >> 8) as u8) & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x10;
        let p = 4;
        pkt[p] = 0x00;
        pkt[p + 1] = 0x00;
        pkt[p + 2] = 0x01;
        pkt[p + 3] = 0xE0;
        pkt[p + 4] = 0x00;
        pkt[p + 5] = 0x00;
        pkt[p + 6] = 0x80;
        pkt[p + 7] = 0xC0;
        pkt[p + 8] = 0x0A;
        write_pts_5bytes(&mut pkt[p + 9..p + 14], 0x30, pts);
        write_pts_5bytes(&mut pkt[p + 14..p + 19], 0x10, dts);
        pkt
    }

    /// Build a PCR-bearing TS packet on `pid` with the given PCR value.
    /// Includes a minimal AF + payload pad.
    fn build_pcr_packet(pid: u16, pcr_27mhz: u64) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = ((pid >> 8) as u8) & 0x1F; // PUSI=0
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x30; // AF + payload
        pkt[4] = 7; // AF length: 1 flags byte + 6 PCR bytes
        pkt[5] = 0x10; // PCR flag set
        write_pcr_field_in_packet(&mut pkt, pcr_27mhz).unwrap();
        pkt
    }

    /// PMT PID of [`build_psi`] / [`build_psi_with_scte35`]. It used to be
    /// 0x100 — the video / PCR PID the tests pass — so one PID carried both
    /// the PMT and the PES / PCR stream, which ISO/IEC 13818-1 forbids and
    /// which blurred which packets the rewriter must treat as PSI.
    const PSI_PMT_PID: u16 = 0x1000;

    fn build_psi(video_pid: u16, audio_pid: u16) -> Vec<u8> {
        use crate::engine::ts_parse::mpeg2_crc32;
        let mut pat = [0xFFu8; TS_PACKET_SIZE];
        pat[0] = TS_SYNC_BYTE;
        pat[1] = 0x40;
        pat[2] = 0x00;
        pat[3] = 0x10;
        pat[4] = 0x00;
        let section_length: usize = 5 + 4 + 4;
        pat[5] = 0x00;
        pat[6] = 0xB0 | (((section_length >> 8) as u8) & 0x0F);
        pat[7] = (section_length & 0xFF) as u8;
        pat[8] = 0x00;
        pat[9] = 0x01;
        pat[10] = 0xC1;
        pat[11] = 0x00;
        pat[12] = 0x00;
        pat[13] = 0x00;
        pat[14] = 0x01;
        pat[15] = 0xE0 | (((PSI_PMT_PID >> 8) as u8) & 0x1F);
        pat[16] = 0x00;
        let crc_end = 5 + 3 + section_length;
        let crc = mpeg2_crc32(&pat[5..crc_end - 4]);
        pat[crc_end - 4] = (crc >> 24) as u8;
        pat[crc_end - 3] = (crc >> 16) as u8;
        pat[crc_end - 2] = (crc >> 8) as u8;
        pat[crc_end - 1] = crc as u8;

        let mut pmt = [0xFFu8; TS_PACKET_SIZE];
        pmt[0] = TS_SYNC_BYTE;
        pmt[1] = 0x40 | (((PSI_PMT_PID >> 8) as u8) & 0x1F);
        pmt[2] = 0x00;
        pmt[3] = 0x10;
        pmt[4] = 0x00;
        let body_len: usize = 9 + 5 * 2 + 4;
        pmt[5] = 0x02;
        pmt[6] = 0xB0 | (((body_len >> 8) as u8) & 0x0F);
        pmt[7] = (body_len & 0xFF) as u8;
        pmt[8] = 0x00;
        pmt[9] = 0x01;
        pmt[10] = 0xC1;
        pmt[11] = 0x00;
        pmt[12] = 0x00;
        pmt[13] = 0xE0 | (((video_pid >> 8) as u8) & 0x1F);
        pmt[14] = (video_pid & 0xFF) as u8;
        pmt[15] = 0xF0;
        pmt[16] = 0x00;
        pmt[17] = 0x1B;
        pmt[18] = 0xE0 | (((video_pid >> 8) as u8) & 0x1F);
        pmt[19] = (video_pid & 0xFF) as u8;
        pmt[20] = 0xF0;
        pmt[21] = 0x00;
        pmt[22] = 0x0F;
        pmt[23] = 0xE0 | (((audio_pid >> 8) as u8) & 0x1F);
        pmt[24] = (audio_pid & 0xFF) as u8;
        pmt[25] = 0xF0;
        pmt[26] = 0x00;
        let pmt_crc_end = 5 + 3 + body_len;
        let pmt_crc = mpeg2_crc32(&pmt[5..pmt_crc_end - 4]);
        pmt[pmt_crc_end - 4] = (pmt_crc >> 24) as u8;
        pmt[pmt_crc_end - 3] = (pmt_crc >> 16) as u8;
        pmt[pmt_crc_end - 2] = (pmt_crc >> 8) as u8;
        pmt[pmt_crc_end - 1] = pmt_crc as u8;

        let mut out = Vec::with_capacity(2 * TS_PACKET_SIZE);
        out.extend_from_slice(&pat);
        out.extend_from_slice(&pmt);
        out
    }

    /// Variant of build_psi that adds a third PMT entry: stream_type
    /// 0x86 (SCTE-35) on `scte_pid`.
    fn build_psi_with_scte35(video_pid: u16, audio_pid: u16, scte_pid: u16) -> Vec<u8> {
        use crate::engine::ts_parse::mpeg2_crc32;
        let mut pat = [0xFFu8; TS_PACKET_SIZE];
        pat[0] = TS_SYNC_BYTE;
        pat[1] = 0x40;
        pat[2] = 0x00;
        pat[3] = 0x10;
        pat[4] = 0x00;
        let section_length: usize = 5 + 4 + 4;
        pat[5] = 0x00;
        pat[6] = 0xB0 | (((section_length >> 8) as u8) & 0x0F);
        pat[7] = (section_length & 0xFF) as u8;
        pat[8] = 0x00;
        pat[9] = 0x01;
        pat[10] = 0xC1;
        pat[11] = 0x00;
        pat[12] = 0x00;
        pat[13] = 0x00;
        pat[14] = 0x01;
        pat[15] = 0xE0 | (((PSI_PMT_PID >> 8) as u8) & 0x1F);
        pat[16] = 0x00;
        let crc_end = 5 + 3 + section_length;
        let crc = mpeg2_crc32(&pat[5..crc_end - 4]);
        pat[crc_end - 4] = (crc >> 24) as u8;
        pat[crc_end - 3] = (crc >> 16) as u8;
        pat[crc_end - 2] = (crc >> 8) as u8;
        pat[crc_end - 1] = crc as u8;

        let mut pmt = [0xFFu8; TS_PACKET_SIZE];
        pmt[0] = TS_SYNC_BYTE;
        pmt[1] = 0x40 | (((PSI_PMT_PID >> 8) as u8) & 0x1F);
        pmt[2] = 0x00;
        pmt[3] = 0x10;
        pmt[4] = 0x00;
        let body_len: usize = 9 + 5 * 3 + 4; // 3 ES entries
        pmt[5] = 0x02;
        pmt[6] = 0xB0 | (((body_len >> 8) as u8) & 0x0F);
        pmt[7] = (body_len & 0xFF) as u8;
        pmt[8] = 0x00;
        pmt[9] = 0x01;
        pmt[10] = 0xC1;
        pmt[11] = 0x00;
        pmt[12] = 0x00;
        pmt[13] = 0xE0 | (((video_pid >> 8) as u8) & 0x1F);
        pmt[14] = (video_pid & 0xFF) as u8;
        pmt[15] = 0xF0;
        pmt[16] = 0x00;
        // ES 1: H.264 video
        pmt[17] = 0x1B;
        pmt[18] = 0xE0 | (((video_pid >> 8) as u8) & 0x1F);
        pmt[19] = (video_pid & 0xFF) as u8;
        pmt[20] = 0xF0;
        pmt[21] = 0x00;
        // ES 2: AAC audio
        pmt[22] = 0x0F;
        pmt[23] = 0xE0 | (((audio_pid >> 8) as u8) & 0x1F);
        pmt[24] = (audio_pid & 0xFF) as u8;
        pmt[25] = 0xF0;
        pmt[26] = 0x00;
        // ES 3: SCTE-35
        pmt[27] = 0x86;
        pmt[28] = 0xE0 | (((scte_pid >> 8) as u8) & 0x1F);
        pmt[29] = (scte_pid & 0xFF) as u8;
        pmt[30] = 0xF0;
        pmt[31] = 0x00;
        let pmt_crc_end = 5 + 3 + body_len;
        let pmt_crc = mpeg2_crc32(&pmt[5..pmt_crc_end - 4]);
        pmt[pmt_crc_end - 4] = (pmt_crc >> 24) as u8;
        pmt[pmt_crc_end - 3] = (pmt_crc >> 16) as u8;
        pmt[pmt_crc_end - 2] = (pmt_crc >> 8) as u8;
        pmt[pmt_crc_end - 1] = pmt_crc as u8;

        let mut out = Vec::with_capacity(2 * TS_PACKET_SIZE);
        out.extend_from_slice(&pat);
        out.extend_from_slice(&pmt);
        out
    }

    /// Build a minimal SCTE-35 splice_info_section TS packet with a
    /// `time_signal` command carrying no splice_time (small enough to
    /// fit one TS packet). Uses `pts_adjustment = pts_adj`.
    fn build_scte35_splice_info_packet(pid: u16, pts_adj: u64) -> [u8; TS_PACKET_SIZE] {
        use crate::engine::ts_parse::mpeg2_crc32;
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40 | (((pid >> 8) as u8) & 0x1F); // PUSI=1
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x10; // payload-only
        pkt[4] = 0x00; // pointer_field
        let sec = 5;
        pkt[sec] = 0xFC; // table_id
        // section_length: 11 bytes header tail + 6 bytes command + 4 CRC = 21? Let me compute precisely.
        // After section_length: protocol_version(1) + encrypted+algo+pts_adj(5) + cw_index(1) + tier+splice_command_length(3) + splice_command_type(1) + splice_command(...) + descriptor_loop_length(2) + descriptors + CRC(4)
        // Use a `time_signal` (type 0x06) with time_specified_flag=0: just 1 byte (the flag byte) for the splice_time().
        // descriptor_loop_length = 0
        // body bytes after section_length: 1 + 5 + 1 + 3 + 1 + 1 + 2 + 4 = 18
        let section_length: usize = 18;
        pkt[sec + 1] = 0x00 | (((section_length >> 8) as u8) & 0x0F);
        pkt[sec + 2] = (section_length & 0xFF) as u8;
        pkt[sec + 3] = 0x00; // protocol_version
        // pts_adjustment 33 bits packed with encrypted_packet(1) + encryption_algo(6) + pts_adjustment[32]
        pkt[sec + 4] = (((pts_adj >> 32) & 0x01) as u8) & 0x01; // encrypted=0, algo=0, pts_adj high bit
        pkt[sec + 5] = ((pts_adj >> 24) & 0xFF) as u8;
        pkt[sec + 6] = ((pts_adj >> 16) & 0xFF) as u8;
        pkt[sec + 7] = ((pts_adj >> 8) & 0xFF) as u8;
        pkt[sec + 8] = (pts_adj & 0xFF) as u8;
        pkt[sec + 9] = 0x00; // cw_index
        pkt[sec + 10] = 0x00; // tier high
        pkt[sec + 11] = 0x00;
        pkt[sec + 12] = 0x01; // tier low + splice_command_length=0 packed? simplified: splice_command_length=1
        pkt[sec + 13] = 0x06; // splice_command_type = time_signal
        pkt[sec + 14] = 0x00; // splice_time: time_specified_flag=0
        pkt[sec + 15] = 0x00; // descriptor_loop_length high
        pkt[sec + 16] = 0x00; // descriptor_loop_length low
        // CRC at sec+17..sec+21
        let section_end = sec + 3 + section_length;
        let crc = mpeg2_crc32(&pkt[sec..section_end - 4]);
        pkt[section_end - 4] = (crc >> 24) as u8;
        pkt[section_end - 3] = (crc >> 16) as u8;
        pkt[section_end - 2] = (crc >> 8) as u8;
        pkt[section_end - 1] = crc as u8;
        pkt
    }

    fn make_wallclock_pacer() -> Arc<AvSyncPacer> {
        let handle = MasterClockHandle::new(
            Arc::new(WallclockMaster::new()),
            MasterClockKind::Wallclock,
        );
        Arc::new(AvSyncPacer::new(handle))
    }

    /// The PIDs whose packets in `stream` a strict receiver drops as
    /// duplicates: a payload packet with the CC of the PID's last payload
    /// packet, with no `discontinuity_indicator` on it or on an
    /// adaptation-field-only packet just before it.
    fn read_as_duplicates(stream: &[u8]) -> Vec<u16> {
        use crate::engine::ts_parse::{ts_cc, ts_discontinuity_indicator, ts_has_payload};
        let mut last: HashMap<u16, u8> = HashMap::new();
        let mut di: HashSet<u16> = HashSet::new();
        let mut dups = Vec::new();
        for pkt in stream.chunks(TS_PACKET_SIZE) {
            let pid = ts_pid(pkt);
            if ts_discontinuity_indicator(pkt) {
                di.insert(pid);
            }
            if !ts_has_payload(pkt) {
                continue;
            }
            let cc = ts_cc(pkt);
            if last.get(&pid) == Some(&cc) && !di.contains(&pid) {
                dups.push(pid);
            }
            di.remove(&pid);
            last.insert(pid, cc);
        }
        dups
    }

    /// A restarted flow's rewriter marks its first packet on each PID with
    /// `discontinuity_indicator` — in place where the packet has an
    /// adaptation field, else on an adaptation-field-only packet just ahead
    /// of it, one CC before — so whatever CC the source has reached when it
    /// comes back, no packet reads as a duplicate of the previous
    /// instance's last on that PID. Without it, 1 restart in 16 per PID put
    /// the previous instance's last CC on the first packet with other bytes,
    /// and a strict receiver dropped that PES (7 of 20 restarts on a bench).
    /// Only the first packet per PID is touched.
    #[test]
    fn a_restarted_rewriters_first_packets_never_read_as_duplicates() {
        use crate::engine::ts_parse::{ts_cc, ts_discontinuity_indicator, ts_has_payload};
        const V: u16 = 0x100;
        const A: u16 = 0x101;
        let base: u64 = 5_000_000_000;
        // Chunk `k` of the source: PSI, a PCR on the video PID and an audio
        // PES start, each PID's CC counting on by one a chunk.
        let chunk = |k: u64| {
            let cc = (k & 0x0F) as u8;
            let mut c = build_psi(V, A);
            let mut pcr = build_pcr_packet(V, base + k * 40 * 27_000);
            let mut audio = build_pes_packet_pts_only(A, base / 300 + k * 3_600 + 9_000);
            for p in [&mut pcr[..], &mut audio[..]] {
                p[3] = (p[3] & 0xF0) | cc;
            }
            for p in c.chunks_mut(TS_PACKET_SIZE) {
                p[3] = (p[3] & 0xF0) | cc;
            }
            c.extend_from_slice(&pcr);
            c.extend_from_slice(&audio);
            c
        };
        for lost in 0..16u64 {
            let mut wire = Vec::new();
            let mut first = TsPtsRewriter::new(make_wallclock_pacer());
            for k in 0..20 {
                first.process(&chunk(k), &mut wire);
            }
            let restart = wire.len();
            let mut second = TsPtsRewriter::new(make_wallclock_pacer());
            for k in 20 + lost..40 + lost {
                second.process(&chunk(k), &mut wire);
            }
            assert!(read_as_duplicates(&wire).is_empty(), "{lost} chunks lost: {:?}", read_as_duplicates(&wire));
            // Each PID's first packet after the restart carries the DI, or
            // follows an adaptation-field-only packet that does.
            let after: Vec<&[u8]> = wire[restart..].chunks(TS_PACKET_SIZE).collect();
            for pid in [0, PSI_PMT_PID, V, A] {
                let i = after.iter().position(|p| ts_pid(p) == pid).expect("the PID goes out");
                let p = after[i];
                if !ts_discontinuity_indicator(p) {
                    assert!(ts_has_payload(p), "0x{pid:X}");
                    let carrier = after[..i].iter().rev().find(|q| ts_pid(q) == pid).expect("a carrier");
                    assert!(ts_discontinuity_indicator(carrier), "0x{pid:X}");
                    assert!(!ts_has_payload(carrier), "0x{pid:X}: AF only");
                    assert_eq!(ts_cc(carrier), ts_cc(p).wrapping_sub(1) & 0x0F, "0x{pid:X}: one CC before");
                }
                let later = after[i + 1..].iter().filter(|q| ts_pid(q) == pid);
                assert!(
                    later.into_iter().all(|q| !ts_discontinuity_indicator(q) || pid == V),
                    "0x{pid:X}: only the first is marked"
                );
            }
        }
    }

    /// VH1.ts: the PMT sits behind a 0xC0 section on its PID. The rewriter
    /// used to give up on the pointer-target table, re-anchor every PCR and
    /// leave every PES timestamp in the source timeline (−12.6 h PTS−PCR).
    #[test]
    fn vh1_pmt_behind_a_private_section_learns_roles() {
        use crate::engine::ts_test_fixtures::{vh1_pat_packet, vh1_pmt_packet};
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut out = Vec::new();
        r.process(&vh1_pat_packet(), &mut out);
        r.process(&vh1_pmt_packet(), &mut out);
        assert!(r.pcr_pids.contains(&0x0E0F));
        assert_eq!(r.pid_role.get(&0x0E0F), Some(&PidRole::Video));
        assert_eq!(r.pid_role.get(&0x0E10), Some(&PidRole::Audio));
        assert_eq!(r.pid_role.get(&0x0E11), Some(&PidRole::Sections));
        assert!(r.scte35_pids.contains(&0x0E11));
        assert!(r.pmt_learned);
    }

    /// A PMT spanning two packets is learned too (continuation packets go
    /// through the assembler), and the rewriter owns the CC on BOTH PMT
    /// packets rather than leaving the continuation on the source's CC.
    #[test]
    fn two_packet_pmt_is_learned_and_cc_owned() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, two_packet_pmt};
        let (sec, target) = two_packet_pmt(1, 0);
        let pmt = packetize_sections(0x100, &[&sec], 7);
        let mut r = TsPtsRewriter::new(make_wallclock_pacer()).without_start_marks();
        let mut out = Vec::new();
        r.process(&pat_packet(&[(1, 0x100)], 0, 0), &mut out);
        out.clear();
        // The same unit twice (a looping source repeats its CCs): the
        // rewriter's own counter must run across both packets of each unit.
        r.process(&[pmt[0], pmt[1]].concat(), &mut out);
        r.process(&[pmt[0], pmt[1]].concat(), &mut out);
        assert_eq!(r.pid_role.get(&target), Some(&PidRole::Audio));
        assert_eq!(out.len(), 4 * TS_PACKET_SIZE);
        let ccs: Vec<u8> = out.chunks(TS_PACKET_SIZE).map(|p| p[3] & 0x0F).collect();
        for w in ccs.windows(2) {
            assert_eq!((w[0] + 1) & 0x0F, w[1], "continuous PMT CC: {ccs:?}");
        }
    }

    /// Once the rewriter has stamped a PMT PID it owns the CC of EVERY
    /// packet on it. It used to own only the PUSI packet and the
    /// continuations the assembler still had in flight: a CC gap after the
    /// first packet of a three-packet PMT made the assembler give up, and
    /// the third packet went out with its source CC — a PID mixing owned
    /// and source CCs, a CC error on every repetition. An AF-only packet
    /// repeats the last payload CC rather than advancing it.
    #[test]
    fn every_packet_on_a_stamped_pmt_pid_is_cc_owned() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let descs: Vec<Vec<u8>> =
            (0..30u8).map(|i| vec![0x0A, 0x04, b'e', b'n', b'a' + i % 26, 0, 0x52, 0x01, i]).collect();
        let es: Vec<(u8, u16, &[u8])> =
            descs.iter().enumerate().map(|(i, d)| (0x06, 0x200 + i as u16, d.as_slice())).collect();
        let sec = pmt_section(1, 0, 0x200, &[], &es);
        let mut pmt = packetize_sections(0x100, &[&sec], 7);
        assert_eq!(pmt.len(), 3);
        // A CC gap between the first and second packet (7 → 12 → 13).
        pmt[1][3] = (pmt[1][3] & 0xF0) | 12;
        pmt[2][3] = (pmt[2][3] & 0xF0) | 13;
        let mut af_only = [0xFFu8; TS_PACKET_SIZE];
        af_only[0] = TS_SYNC_BYTE;
        af_only[1] = 0x01;
        af_only[2] = 0x00;
        af_only[3] = 0x20 | 13; // AF only, the source's last payload CC
        af_only[4] = 183;
        af_only[5] = 0x00;
        let mut r = TsPtsRewriter::new(make_wallclock_pacer()).without_start_marks();
        let mut out = Vec::new();
        r.process(&pat_packet(&[(1, 0x100)], 0, 0), &mut out);
        out.clear();
        r.process(&[pmt[0], pmt[1], pmt[2], af_only].concat(), &mut out);
        let ccs: Vec<u8> = out.chunks(TS_PACKET_SIZE).map(|p| p[3] & 0x0F).collect();
        assert_eq!(ccs, vec![7, 8, 9, 9], "owned, continuous, AF-only repeats");
    }

    /// A muxer that never advances the CC on PSI, with a PMT spanning two
    /// packets: the CC-strict assembler aborted the section at the
    /// continuation, so the rewriter never learned roles and, 2 s later,
    /// fell back to the source clock for good. The pointer-target parse it
    /// replaced had learned the first packet's roles.
    #[test]
    fn a_two_packet_pmt_whose_cc_never_advances_is_learned() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, two_packet_pmt};
        let (sec, target) = two_packet_pmt(1, 0);
        let mut pmt = packetize_sections(0x100, &[&sec], 4);
        pmt[1][3] = (pmt[1][3] & 0xF0) | 4;
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut out = Vec::new();
        r.process(&pat_packet(&[(1, 0x100)], 0, 0), &mut out);
        r.process(&[pmt[0], pmt[1]].concat(), &mut out);
        assert!(r.pmt_learned);
        assert_eq!(r.pid_role.get(&target), Some(&PidRole::Audio));
    }

    /// Roles learned from one program must not satisfy the never-regenerate-
    /// PCR-without-roles invariant for the next: when the PAT drops the
    /// learned PMT PID (a playlist item or re-muxed upstream moving to a new
    /// program) the rewriter forgets that program's roles and PCR PID and
    /// re-arms the 2 s window, so a new PMT it cannot learn ends in the
    /// source-clock fallback rather than master-clock PCR over source-clock
    /// PES. Covers a PAT with a new version, and a PAT that changes its PMT
    /// PID WITHOUT a version bump (files spliced back to back all carry
    /// version 0) — the latter only when its CRC verifies.
    #[test]
    fn a_pat_dropping_the_learned_program_rearms_the_roles_window() {
        use crate::engine::ts_test_fixtures::pat_packet;
        for (new_version, damaged) in [(1u8, false), (0, false), (0, true)] {
            let mut r = TsPtsRewriter::new(make_wallclock_pacer());
            let (tx, mut rx) = crate::manager::events::event_channel();
            r.set_event_sink(tx, "in-1");
            let base: u64 = 5_000_000_000;
            let step = 40 * 27_000; // 40 ms
            let mut out = Vec::new();
            r.process(&build_psi(0x200, 0x201), &mut out);
            assert!(r.pmt_learned);
            for i in 0..10u64 {
                r.process(&build_pcr_packet(0x200, base + i * step), &mut out);
            }
            // Program 1 moves to PMT PID 0x300, whose PMT never parses.
            let mut pat = pat_packet(&[(1, 0x300)], new_version, 1);
            if damaged {
                pat[10] ^= 0x01; // current_next_indicator: the CRC no longer verifies
            }
            r.process(&pat, &mut out);
            let mut first_passthrough = None;
            for i in 10..100u64 {
                let src = base + i * step;
                let mut out = Vec::new();
                r.process(&build_pcr_packet(0x200, src), &mut out);
                if extract_pcr(&out[out.len() - TS_PACKET_SIZE..]).unwrap() == src
                    && first_passthrough.is_none()
                {
                    first_passthrough = Some(i);
                }
            }
            let case = format!("version {new_version}, damaged {damaged}");
            if damaged {
                assert!(r.pmt_learned, "{case}: a damaged PAT changes nothing");
                assert_eq!(first_passthrough, None, "{case}");
                assert!(rx.try_recv().is_err(), "{case}");
                continue;
            }
            assert!(!r.pmt_learned, "{case}");
            assert!(!r.pid_role.contains_key(&0x201), "{case}: the lost program's roles forgotten");
            let at = first_passthrough.unwrap_or_else(|| panic!("{case}: source clock passed through"));
            assert!((60..=62).contains(&at), "{case}: ~2 s after the PAT change, got PCR #{at}");
            let ev = rx.try_recv().expect("warning emitted");
            assert_eq!(ev.details.unwrap()["error_code"], "clock_rewrite_pmt_not_learned");
        }
    }

    /// No PAT and no PMT within 2 s of source PCR time: the PCR is withheld
    /// until then (no PAT: one program or several is not known), then the
    /// source clock passes through — the first PCR the receiver sees, so no
    /// DI — so PCR and the untouched PES agree; a PMT learned later brings
    /// regeneration back with DI=1 on the re-anchoring PCR.
    #[test]
    fn unlearned_pmt_falls_back_to_the_source_clock_and_recovers() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let (tx, mut rx) = crate::manager::events::event_channel();
        r.set_event_sink(tx, "in-1");
        let base: u64 = 5_000_000_000;
        let step = 40 * 27_000; // 40 ms
        let mut last_out = Vec::new();
        let mut first_passthrough = None;
        for i in 0..60u64 {
            let src = base + i * step;
            let mut out = Vec::new();
            r.process(&build_pcr_packet(0x200, src), &mut out);
            let Some(got) = extract_pcr(&out[out.len() - TS_PACKET_SIZE..]) else {
                assert!(first_passthrough.is_none(), "withheld only until the fallback");
                continue;
            };
            assert_eq!(got, src, "never regenerated without a PAT");
            if first_passthrough.is_none() {
                first_passthrough = Some(i);
                assert!(
                    !crate::engine::ts_parse::ts_discontinuity_indicator(&out[out.len() - TS_PACKET_SIZE..]),
                    "the first PCR out needs no DI"
                );
            }
            last_out = out;
        }
        let at = first_passthrough.expect("source clock passed through");
        assert!((50..=52).contains(&at), "after ~2 s of source time, got PCR #{at}");
        assert_eq!(extract_pcr(&last_out).unwrap(), base + 59 * step);
        let ev = rx.try_recv().expect("warning emitted");
        assert_eq!(ev.details.unwrap()["error_code"], "clock_rewrite_pmt_not_learned");

        // PSI arrives late: the next PCR is regenerated again, with DI=1.
        let mut out = Vec::new();
        r.process(&build_psi(0x200, 0x201), &mut out);
        let mut out = Vec::new();
        let src = base + 60 * step;
        r.process(&build_pcr_packet(0x200, src), &mut out);
        let pkt = &out[out.len() - TS_PACKET_SIZE..];
        assert_ne!(extract_pcr(pkt).unwrap(), src, "regenerated again");
        assert!(crate::engine::ts_parse::ts_discontinuity_indicator(pkt));
    }

    /// A media-player MPTS carries several programs' PCRs, seconds apart,
    /// ahead of its first PAT (Spain: the PAT 368 ms in). None of them may
    /// leave regenerated: the rewriter used to anchor the first, bridge the
    /// others with DI=1 and, once the PAT latched verbatim passthrough, step
    /// each program back to its source value with no DI at all. Nothing
    /// goes out before the PAT; after it every PCR is the source's, and a
    /// PES the gate was dropping at the latch goes on being dropped, its
    /// CC continuous.
    #[test]
    fn an_mpts_sends_no_pcr_before_its_pat_and_only_source_pcrs_after() {
        use crate::engine::ts_parse::ts_discontinuity_indicator;
        use crate::engine::ts_test_fixtures::pes_start_packet;
        let mut r = TsPtsRewriter::new(make_wallclock_pacer()).without_start_marks();
        let ms = 27_000u64;
        let clocks = [(0x515u16, 92_934_974 * ms), (0x44D, 92_934_939 * ms), (0x4B1, 92_892_909 * ms)];
        let mut out = Vec::new();
        // A video PES (with a PCR) starting on 0x44D ahead of the PAT, and
        // two continuation packets of it.
        let pes = pes_start_packet(0x44D, 3, 0xE0, 8_000_000, None);
        let mut v = pes;
        v[3] = 0x30 | 3;
        v[4] = 7;
        v[5] = 0x10;
        v[12..].copy_from_slice(&pes[4..TS_PACKET_SIZE - 8]);
        crate::engine::ts_parse::write_pcr(&mut v, clocks[1].1);
        assert!(crate::engine::ts_parse::pes_payload_offset(&v).is_some());
        r.process(&v, &mut out);
        for k in 0..10u64 {
            for (pid, c) in clocks {
                r.process(&build_pcr_packet(pid, c + k * 30 * ms), &mut out);
            }
        }
        assert!(
            out.chunks_exact(TS_PACKET_SIZE).all(|p| extract_pcr(p).is_none() && ts_pid(p) != 0x44D),
            "no PCR, and none of the gated PES, before the PAT"
        );
        let cont = |cc: u8| {
            let mut p = [0xAAu8; TS_PACKET_SIZE];
            p[0] = TS_SYNC_BYTE;
            p[1] = 0x04;
            p[2] = 0x4D;
            p[3] = 0x10 | cc;
            p
        };
        r.process(&cont(4), &mut out);
        r.process(&build_mpts_pat(6), &mut out);
        assert!(r.mpts_passthrough_latch);
        r.process(&cont(5), &mut out);
        // A continuation of the dropped PES carrying the program's PCR:
        // the PCR goes on, adaptation-field-only.
        let mut with_pcr = cont(6);
        with_pcr[3] = 0x30 | 6;
        with_pcr[4] = 7;
        with_pcr[5] = 0x10;
        let carried = clocks[1].1 + 9 * 30 * ms;
        crate::engine::ts_parse::write_pcr(&mut with_pcr, carried);
        r.process(&with_pcr, &mut out);
        let next = pes_start_packet(0x44D, 7, 0xE0, 8_003_600, None);
        r.process(&next, &mut out);
        r.process(&cont(8), &mut out);
        for k in 10..20u64 {
            for (pid, c) in clocks {
                r.process(&build_pcr_packet(pid, c + k * 30 * ms), &mut out);
            }
        }
        let mut last: std::collections::HashMap<u16, u64> = Default::default();
        let mut ccs = Vec::new();
        for p in out.chunks_exact(TS_PACKET_SIZE) {
            let pid = ts_pid(p);
            if let Some(v) = extract_pcr(p) {
                assert!(!ts_discontinuity_indicator(p), "no DI on 0x{pid:X}");
                let (_, base) = clocks.iter().find(|(q, _)| *q == pid).unwrap();
                assert_eq!((v - base) % (30 * ms), 0, "a source value on 0x{pid:X}");
                if let Some(prev) = last.insert(pid, v) {
                    assert_eq!(v - prev, 30 * ms, "0x{pid:X} steps its own 30 ms");
                }
            }
            if pid == 0x44D && p[3] & 0x10 != 0 && extract_pcr(p).is_none() {
                ccs.push(p[3] & 0x0F);
            }
        }
        assert_eq!(last.len(), 3);
        assert_eq!(ccs.len(), 2, "the continuation of the dropped PES is dropped: {ccs:?}");
        assert_eq!((ccs[0] + 1) & 0x0F, ccs[1], "CC continuous: {ccs:?}");
        let af: Vec<&[u8]> = out
            .chunks_exact(TS_PACKET_SIZE)
            .filter(|p| ts_pid(p) == 0x44D && extract_pcr(p) == Some(carried))
            .collect();
        assert_eq!(af.len(), 1, "the PCR the dropped continuation carried goes out");
        assert_eq!(af[0][3] & 0x30, 0x20, "adaptation-field-only");
        assert_eq!(((af[0][3] & 0x0F) + 1) & 0x0F, ccs[0], "its CC the next payload packet's less one");
    }

    /// With no PMT yet, the 2 s roles-unlearned window runs on one PID's
    /// clock. Summed over an MPTS's programs, the forward steps between
    /// their clocks expired it within a few PCRs.
    #[test]
    fn the_unlearned_window_runs_on_one_programs_clock() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let ms = 27_000u64;
        let clocks = [(0x515u16, 92_934_974 * ms), (0x4B1, 92_892_909 * ms), (0x579, 92_900_785 * ms)];
        for k in 0..10u64 {
            for (pid, c) in clocks {
                r.note_unlearned_pcr(pid, c + k * 30 * ms);
            }
        }
        assert!(!r.clock_passthrough_unlearned, "270 ms of one clock is not 2 s");
        for k in 10..80u64 {
            r.note_unlearned_pcr(0x515, clocks[0].1 + k * 30 * ms);
        }
        assert!(r.clock_passthrough_unlearned, "2.37 s of it is");
    }

    /// PSI passes through unchanged.
    #[test]
    fn psi_packets_unchanged() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer()).without_start_marks();
        let psi = build_psi(0x100, 0x101);
        let mut buf = Vec::new();
        r.process(&psi, &mut buf);
        assert_eq!(buf, psi);
    }

    /// First PCR establishes the anchor; subsequent PCR values continue
    /// with source-delta arithmetic. Step size 40 ms (< 500 ms
    /// discontinuity threshold) verifies normal-path rate preservation.
    #[test]
    fn pcr_anchor_and_continue() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut buf);

        // First PCR: anchor
        let src_pcr_1: u64 = 10_000_000;
        let pkt1 = build_pcr_packet(0x100, src_pcr_1);
        let mut out1 = Vec::new();
        r.process(&pkt1, &mut out1);
        let new_pcr_1 = extract_pcr(&out1[..TS_PACKET_SIZE]).unwrap();

        // Second PCR: source advances by 40 ms = 1_080_000 ticks
        // (below discontinuity threshold of 13_500_000)
        let src_pcr_2 = src_pcr_1 + 1_080_000;
        let pkt2 = build_pcr_packet(0x100, src_pcr_2);
        let mut out2 = Vec::new();
        r.process(&pkt2, &mut out2);
        let new_pcr_2 = extract_pcr(&out2[..TS_PACKET_SIZE]).unwrap();

        let out_delta = new_pcr_2.wrapping_sub(new_pcr_1);
        assert_eq!(
            out_delta, 1_080_000,
            "PCR rate preserved by anchor model on normal path"
        );
    }

    /// Source PCR discontinuity (>500 ms backward jump = loop wrap)
    /// is bridged with master elapsed; output PCR stays monotonic
    /// (advances by tiny master_delta, never jumps backward).
    #[test]
    fn pcr_discontinuity_bridged_monotonic() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut buf);

        let src_pcr_1: u64 = 1_000_000_000;
        let mut out1 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_pcr_1), &mut out1);
        let new_pcr_1 = extract_pcr(&out1[..TS_PACKET_SIZE]).unwrap();

        // Source jumps back 30 seconds (loop wrap) — well above
        // DISCONTINUITY_THRESHOLD_27MHZ (500 ms = 13.5M ticks).
        let src_pcr_2: u64 = src_pcr_1 - 30 * 27_000_000;
        let mut out2 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_pcr_2), &mut out2);
        let new_pcr_2 = extract_pcr(&out2[..TS_PACKET_SIZE]).unwrap();

        // Forward advance (mod PCR space). 30s in either direction
        // would be ~810M ticks. A clean bridge gives ~ms (test
        // runtime). Either small forward (master elapsed) or zero is
        // acceptable; backward is a fail.
        let forward = (new_pcr_2 as i64).wrapping_sub(new_pcr_1 as i64);
        assert!(
            (0..100_000_000).contains(&forward),
            "output PCR should advance forward by at most ~ms after bridge; \
             got forward delta = {forward} 27 MHz ticks"
        );

        // DI=1 must be set on the bridged packet (TR 101 290 §PCR_DR).
        use crate::engine::ts_parse::ts_discontinuity_indicator;
        assert!(
            ts_discontinuity_indicator(&out2[..TS_PACKET_SIZE]),
            "backward PCR bridge MUST set DI=1 on the emitted packet"
        );
    }

    /// A master clock the test steps by hand.
    struct StepMaster(std::sync::atomic::AtomicU64);

    impl crate::engine::master_clock::MasterClock for StepMaster {
        fn now_27mhz(&self) -> u64 {
            self.0.load(std::sync::atomic::Ordering::Relaxed)
        }
        fn source_id(&self) -> &str {
            "step"
        }
        fn is_locked(&self) -> bool {
            true
        }
    }

    fn step_pacer(at_27mhz: u64) -> (Arc<StepMaster>, Arc<AvSyncPacer>) {
        let master = Arc::new(StepMaster(std::sync::atomic::AtomicU64::new(at_27mhz)));
        let handle = MasterClockHandle::new(master.clone(), MasterClockKind::Wallclock);
        (master, Arc::new(AvSyncPacer::new(handle)))
    }

    /// The source's 33-bit clock wraps every 26.5 h, and the wrap is no
    /// discontinuity: the output PCR steps by the source's step with no DI
    /// and every PES keeps its lead over the PCR. The step used to be a
    /// plain difference — the wrap read as a backward jump of the whole
    /// modulus, bridged with DI — and the anchored values u64 sums, which
    /// across the wrap carried `2^64 mod (2^33 × 300)`: a PES past the wrap
    /// from an anchor below it came out 16 543.6 s back (the media-player
    /// loop's IDR on the rig). The output timeline is kept well clear of
    /// its own wrap here, so only the source's is crossed.
    #[test]
    fn a_source_clock_wrap_is_no_discontinuity() {
        use crate::engine::ts_parse::{pcr_add_27mhz, pcr_fwd_27mhz, ts_discontinuity_indicator};
        const MS: u64 = 27_000;
        let (master, pacer) = step_pacer(5_000 * MS);
        let mut r = TsPtsRewriter::new(pacer).without_start_marks();
        let mut out = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut out);
        let src0 = PCR_MODULUS_27MHZ - 3_000 * MS;
        let mut last_pcr: Option<u64> = None;
        let mut pes = 0;
        for k in 0..200u64 {
            let src = pcr_add_27mhz(src0, (k * 30 * MS) as i64);
            master.0.fetch_add(30 * MS, std::sync::atomic::Ordering::Relaxed);
            let mut o = Vec::new();
            r.process(&build_pcr_packet(0x100, src), &mut o);
            // Audio 100 ms ahead of the PCR, its PTS wrapping 100 ms before it.
            let pts = (src / 300 + 9_000) & 0x1_FFFF_FFFF;
            r.process(&build_pes_packet_pts_only(0x101, pts), &mut o);
            for p in o.chunks(TS_PACKET_SIZE) {
                if let Some(v) = extract_pcr(p) {
                    assert!(!ts_discontinuity_indicator(p), "PCR {k}: DI at the source's wrap");
                    if let Some(l) = last_pcr {
                        assert_eq!(pcr_fwd_27mhz(v, l), 30 * MS, "PCR {k}: the source's step");
                    }
                    last_pcr = Some(v);
                }
                if ts_pid(p) == 0x101 && ts_pusi(p) {
                    let out_pts = extract_pes_pts(p).unwrap();
                    let lead = (out_pts + (1 << 33) - last_pcr.unwrap() / 300) % (1 << 33);
                    assert_eq!(lead, 9_000, "PES {k}: 100 ms ahead of its PCR");
                    pes += 1;
                }
            }
        }
        assert_eq!(pes, 200);
    }

    /// PSI_RR runs on the master clock, which wraps with the PCR space: a
    /// wrap between two PSI emissions is still a gap to fill. Measured as a
    /// u64 difference it read as a huge one and injected nothing, until the
    /// source's own PSI next came by.
    #[test]
    fn psi_rr_injects_across_a_master_clock_wrap() {
        use crate::engine::ts_parse::pcr_add_27mhz;
        const MS: u64 = 27_000;
        let (master, pacer) = step_pacer(PCR_MODULUS_27MHZ - 200 * MS);
        let mut r = TsPtsRewriter::new(pacer);
        let mut out = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut out);
        let mut injected_at = None;
        for k in 1..=30u64 {
            master
                .0
                .store(pcr_add_27mhz(PCR_MODULUS_27MHZ - 200 * MS, (k * 30 * MS) as i64), std::sync::atomic::Ordering::Relaxed);
            let mut o = Vec::new();
            r.process(&build_pcr_packet(0x100, 10_000 * MS + k * 30 * MS), &mut o);
            if injected_at.is_none() && o.chunks(TS_PACKET_SIZE).any(|p| ts_pid(p) == 0) {
                injected_at = Some(k * 30);
            }
        }
        let at = injected_at.expect("a PAT injected once 500 ms went by");
        assert!((500..=540).contains(&at), "injected {at} ms after the last PSI");
    }

    /// A forward PCR jump the wall clock never witnessed is an artefact
    /// of the *source* timeline (a file looping in the media player),
    /// not a real gap in content, so it must be bridged rather than
    /// propagated. Passing it through made the output timeline gain the
    /// wrap delta over real time on every single loop: hardware-measured
    /// on bilby-bite as a 20.4 s video-only clip wrapping +0.797 s per
    /// loop and decaying from 30 fps presented to 10-17 fps, with
    /// `frames_dropped_mpsc_full` climbing without bound. The same clip
    /// at a 180 s loop period, and the same video muxed to MP4, were both
    /// unaffected — neither accumulates.
    #[test]
    fn unwitnessed_forward_pcr_jump_is_bridged_not_propagated() {
        use crate::engine::ts_parse::ts_discontinuity_indicator;
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut buf);

        let src_pcr_1: u64 = 1_000_000_000;
        let mut out1 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_pcr_1), &mut out1);
        let new_pcr_1 = extract_pcr(&out1[..TS_PACKET_SIZE]).unwrap();

        // File-loop boundary: source PCR leaps 800 ms with no real time
        // elapsing between the two observations.
        let src_pcr_2: u64 = src_pcr_1 + 800 * 27_000;
        let mut out2 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_pcr_2), &mut out2);

        // Still exactly one packet — PCR_RR synthetics stay suppressed on
        // a discontinuity (phantom PCRs at a loop boundary would confuse
        // receivers and corrupt CC).
        let n_pkts = out2.len() / TS_PACKET_SIZE;
        assert_eq!(n_pkts, 1, "forward discontinuity: source only, no synthetic padding");
        let source_pkt = &out2[0..TS_PACKET_SIZE];
        let new_pcr_2 = extract_pcr(source_pkt).unwrap();

        let forward = (new_pcr_2 as i64).wrapping_sub(new_pcr_1 as i64);
        assert!(
            forward < 100 * 27_000,
            "unwitnessed forward jump must be bridged to real elapsed time, \
             not propagated; output advanced {forward} 27 MHz ticks \
             (~{} ms) across a wrap that took no wall-clock time",
            forward / 27_000,
        );

        assert!(
            ts_discontinuity_indicator(source_pkt),
            "bridged forward jump MUST still set DI=1 so receivers re-anchor"
        );
    }

    /// A bridge must never advance the output timeline by more than one
    /// packet interval, however long the source-side stall actually was.
    /// The content either side of a bridged discontinuity is contiguous
    /// (a loop wrap serves frame N then frame 1 back to back), so any
    /// larger advance inserts a hole that output PTS carries forward
    /// forever. Charging the real reopen latency — ~163 ms per loop on
    /// the MPEG-2 clip, ~38 ms on the H.264 one — made output PTS creep
    /// ahead of its own content until the display was presenting 18 fps
    /// of a 30 fps decode with the queue shedding the rest.
    #[test]
    fn bridge_advance_is_clamped_to_one_packet_interval() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut buf);

        let src_pcr_1: u64 = 1_000_000_000;
        let mut out1 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_pcr_1), &mut out1);
        let new_pcr_1 = extract_pcr(&out1[..TS_PACKET_SIZE]).unwrap();

        // A slow file reopen: 250 ms of real time passes, well past the
        // 40 ms packet interval, while the source wraps backward to the
        // top of the file.
        std::thread::sleep(std::time::Duration::from_millis(250));

        let src_pcr_2: u64 = src_pcr_1 - 5_000 * 27_000;
        let mut out2 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_pcr_2), &mut out2);
        let new_pcr_2 = extract_pcr(&out2[..TS_PACKET_SIZE]).unwrap();

        let forward = (new_pcr_2 as i64).wrapping_sub(new_pcr_1 as i64);
        assert!(
            forward > 0,
            "bridge must keep output PCR monotonic across a backward source jump"
        );
        assert!(
            forward <= MAX_BRIDGE_ADVANCE_27MHZ as i64,
            "bridge advanced {forward} ticks (~{} ms) — must be clamped to one \
             {}ms packet interval so the reopen latency is not charged to the \
             presentation timeline",
            forward / 27_000,
            MAX_BRIDGE_ADVANCE_27MHZ / 27_000,
        );
    }

    /// Pins the clamp's *cost*, so the trade-off is a decision rather than an
    /// accident. A long genuine outage — an input that reconnects after
    /// 30 s — is charged the same 40 ms as an instantaneous loop seam, so the
    /// output timeline ends up ~30 s behind wall clock and stays there for
    /// the life of this anchor.
    ///
    /// That is deliberate. Output remains monotonic and PCR-conformant, which
    /// is what receivers require; the alternative (trusting raw
    /// `delta_master`) was measured shedding frames continuously. But it does
    /// mean absolute wall-clock alignment is not preserved across a long gap,
    /// and this test exists so that fact cannot be rediscovered by surprise.
    ///
    /// Uses a simulated 30 s source-side gap with only a short real sleep —
    /// the clamp reads `delta_master`, so a large *source* jump plus a small
    /// real elapsed time is exactly the shape under test.
    #[test]
    fn bridge_clamp_charges_a_long_outage_only_one_pcr_rr_interval() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut buf);

        let src_pcr_1: u64 = 1_000_000_000;
        let mut out1 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_pcr_1), &mut out1);
        let new_pcr_1 = extract_pcr(&out1[..TS_PACKET_SIZE]).unwrap();

        // 120 ms of real time — a reconnect, not an instantaneous seam.
        std::thread::sleep(std::time::Duration::from_millis(120));

        // Source resumes 30 s *earlier* (encoder restarted, PCR reset).
        let src_pcr_2: u64 = src_pcr_1 - 30_000 * 27_000;
        let mut out2 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_pcr_2), &mut out2);
        let new_pcr_2 = extract_pcr(&out2[..TS_PACKET_SIZE]).unwrap();

        let forward = (new_pcr_2 as i64).wrapping_sub(new_pcr_1 as i64);
        assert!(forward > 0, "output must stay monotonic across the outage");
        assert!(
            forward <= MAX_BRIDGE_ADVANCE_27MHZ as i64,
            "a 120 ms real gap is still charged at most {} ms — the clamp does \
             not distinguish a long outage from a loop seam, and that is the \
             documented trade-off",
            MAX_BRIDGE_ADVANCE_27MHZ / 27_000,
        );
    }

    /// The complement: a forward jump the wall clock *did* witness is a
    /// genuine gap in the content — a live feed off-air, a splice, an
    /// edit point — and must still pass through untouched. Bridging a
    /// real gap would truncate it and accumulate negative rate drift
    /// against TR 101 290 PCR_FO (±30 ppm) on every occurrence. Sleeping
    /// is unavoidable here: the discriminator is literally whether the
    /// master clock advanced alongside the source.
    #[test]
    fn witnessed_forward_pcr_jump_still_passes_through() {
        use crate::engine::ts_parse::ts_discontinuity_indicator;
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut buf);

        let src_pcr_1: u64 = 1_000_000_000;
        let mut out1 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_pcr_1), &mut out1);
        let new_pcr_1 = extract_pcr(&out1[..TS_PACKET_SIZE]).unwrap();

        // Real time passes: the source really was absent. 350 ms against
        // an 800 ms source jump leaves 450 ms unwitnessed, inside the
        // 500 ms tolerance, so this is classified as a genuine gap.
        std::thread::sleep(std::time::Duration::from_millis(350));

        let src_pcr_2: u64 = src_pcr_1 + 800 * 27_000;
        let mut out2 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_pcr_2), &mut out2);

        let source_pkt = &out2[0..TS_PACKET_SIZE];
        let new_pcr_2 = extract_pcr(source_pkt).unwrap();

        let forward = (new_pcr_2 as i64).wrapping_sub(new_pcr_1 as i64);
        assert_eq!(
            forward,
            800 * 27_000,
            "a wall-clock-witnessed gap must preserve the source's forward jump"
        );

        assert!(
            ts_discontinuity_indicator(source_pkt),
            "forward PCR discontinuity MUST set DI=1 on source packet"
        );
    }

    /// PCR_RR injection: when source PCR cadence is sparse
    /// (> 40 ms gap), the rewriter injects synthetic PCR-only
    /// padding packets so the receiver sees TR 101 290-compliant
    /// inter-PCR intervals.
    #[test]
    fn pcr_rr_injects_padding_when_source_sparse() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut buf);

        // First PCR: anchor, no injection
        let src_1: u64 = 1_000_000_000;
        let mut out1 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_1), &mut out1);
        assert_eq!(out1.len(), TS_PACKET_SIZE, "first PCR: no injection");

        // Source has a 200 ms gap (5× 40 ms) — 4 synthetics expected
        let src_2: u64 = src_1 + 200 * 27_000;
        let mut out2 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_2), &mut out2);
        let n_pkts = out2.len() / TS_PACKET_SIZE;
        assert_eq!(
            n_pkts, 5,
            "200 ms gap: 4 synthetic + 1 source = 5 packets emitted"
        );

        // Validate each synthetic carries a PCR + AF-only AFC + same CC
        for i in 0..4 {
            let p = &out2[i * TS_PACKET_SIZE..(i + 1) * TS_PACKET_SIZE];
            assert_eq!(p[0], TS_SYNC_BYTE);
            assert_eq!(ts_pid(p), 0x100);
            assert_eq!((p[3] >> 4) & 0x03, 0b10, "AF-only AFC");
            assert!(extract_pcr(p).is_some(), "synthetic packet carries PCR");
        }

        // The 4 synthetics' PCRs should be at 40, 80, 120, 160 ms past
        // the first packet's PCR
        let first_pcr = extract_pcr(&out1[..TS_PACKET_SIZE]).unwrap();
        for i in 0..4 {
            let p = &out2[i * TS_PACKET_SIZE..(i + 1) * TS_PACKET_SIZE];
            let synth_pcr = extract_pcr(p).unwrap();
            let expected = first_pcr + (i as u64 + 1) * 40 * 27_000;
            assert_eq!(
                synth_pcr, expected,
                "synthetic {i} PCR mismatch: expected {expected}, got {synth_pcr}"
            );
        }
    }

    /// PCR_RR synthetic AF-only packets must carry the **previous
    /// payload** CC on the PCR_PID — not the previous *PCR-bearing*
    /// packet's CC. When PCR_PID == video_PID (the typical broadcast
    /// configuration), several PES-continuation payload packets land
    /// between PCRs; each advances the receiver-side CC. The synthetic
    /// must equal the most-recent of those continuation CCs per
    /// H.222.0 §2.4.3.3, otherwise every injection emits a duplicate
    /// or out-of-order CC that the decoder reports as a discontinuity.
    ///
    /// Regression cover for the bug that produced ~20 CC errors / s
    /// on PID 256 over 120 s of media-player capture (2 492 unexpected
    /// discontinuities in `tsanalyze --error`).
    #[test]
    fn pcr_rr_synthetic_cc_follows_last_payload_not_last_pcr() {
        fn build_payload_packet(pid: u16, cc: u8) -> [u8; TS_PACKET_SIZE] {
            let mut pkt = [0xFFu8; TS_PACKET_SIZE];
            pkt[0] = TS_SYNC_BYTE;
            pkt[1] = ((pid >> 8) as u8) & 0x1F; // PUSI=0
            pkt[2] = (pid & 0xFF) as u8;
            pkt[3] = 0x10 | (cc & 0x0F); // AFC=01 (payload only)
            pkt
        }

        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        // Learn PMT → PCR_PID = 0x100.
        r.process(&build_psi(0x100, 0x101), &mut buf);

        // First PCR establishes the anchor; CC=0 (build_pcr_packet's
        // default). No injection yet because we have no prior emitted
        // PCR to compare gap against.
        let src_1: u64 = 1_000_000_000;
        let mut out1 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_1), &mut out1);
        assert_eq!(out1.len(), TS_PACKET_SIZE, "first PCR: no injection");
        assert_eq!(out1[3] & 0x0F, 0, "first PCR's CC unchanged");

        // 7 payload-bearing PES-continuation packets on the same PID,
        // CCs 1..=7 — the typical pattern between consecutive PCRs in
        // a video stream where PCR_PID == video_PID.
        for cc in 1u8..=7 {
            let mut out = Vec::new();
            r.process(&build_payload_packet(0x100, cc), &mut out);
        }

        // Second PCR with a gap of 200 ms (5× PCR_RR_MAX) — should
        // inject 4 synthetics. Patch in CC=8 so the natural source
        // continues monotonically after the continuation packets.
        let mut pcr2 = build_pcr_packet(0x100, src_1 + 200 * 27_000);
        pcr2[3] = 0x30 | 0x08; // AF+payload, CC=8
        let mut out2 = Vec::new();
        r.process(&pcr2, &mut out2);

        let n_pkts = out2.len() / TS_PACKET_SIZE;
        assert_eq!(
            n_pkts, 5,
            "200 ms gap should produce 4 synthetic + 1 source = 5 packets"
        );

        // Every synthetic AF-only packet must carry CC=7 (the last
        // payload-bearing packet's CC on PID 0x100), NOT CC=0 (the
        // previous PCR-bearing packet's CC, which is what the pre-fix
        // implementation emitted).
        for i in 0..4 {
            let p = &out2[i * TS_PACKET_SIZE..(i + 1) * TS_PACKET_SIZE];
            assert_eq!(ts_pid(p), 0x100, "synthetic {i}: PID");
            assert_eq!((p[3] >> 4) & 0x03, 0b10, "synthetic {i}: AF-only AFC");
            assert_eq!(
                p[3] & 0x0F,
                7,
                "synthetic {i}: CC must equal last payload CC (=7), \
                 not last PCR CC (=0)"
            );
        }
        // And the source PCR packet's CC sails through unchanged (=8).
        let source = &out2[4 * TS_PACKET_SIZE..5 * TS_PACKET_SIZE];
        assert_eq!(
            source[3] & 0x0F,
            8,
            "source PCR2 emitted with its natural CC"
        );
    }

    /// PSI_RR injection: when no PSI flows for > 500 ms, the rewriter
    /// emits cached PAT + PMT(s) ahead of the next non-PSI packet so
    /// the receiver never alarms on missing PAT/PMT (TR 101 290
    /// §PAT_error / §PMT_error).
    #[test]
    fn psi_rr_injects_cached_psi_after_gap() {
        let pacer = make_wallclock_pacer();
        let mut r = TsPtsRewriter::new(pacer.clone());
        let mut buf = Vec::new();
        // Feed source PSI to populate the cache.
        r.process(&build_psi(0x100, 0x101), &mut buf);
        assert!(r.cached_pat.is_some());
        assert_eq!(r.cached_pmts.len(), 1);

        // Simulate 600 ms of non-PSI silence by walking the timer back.
        let master_now = pacer.now_27mhz();
        r.last_psi_emit_master_27mhz = Some(crate::engine::ts_parse::pcr_add_27mhz(master_now, -600 * 27_000));

        // Feed a single non-PSI packet (PCR-bearing on PCR_PID).
        let pcr_pkt = build_pcr_packet(0x100, 50_000_000);
        let mut out = Vec::new();
        r.process(&pcr_pkt, &mut out);

        // Expect: cached PAT + cached PMT + the source PCR packet (3 packets)
        let n_pkts = out.len() / TS_PACKET_SIZE;
        assert_eq!(n_pkts, 3, "PSI_RR should inject PAT + PMT before source");
        // First packet is the PAT (PID 0)
        assert_eq!(ts_pid(&out[0..TS_PACKET_SIZE]), 0, "first injection: PAT");
        // Second is the PMT
        assert_eq!(ts_pid(&out[TS_PACKET_SIZE..2 * TS_PACKET_SIZE]), PSI_PMT_PID, "second: PMT");
        // Third is the source PCR packet (PID 0x100).
        // Last_psi_emit must have advanced.
        let now = pacer.now_27mhz();
        let last = r.last_psi_emit_master_27mhz.unwrap();
        assert!(
            now.wrapping_sub(last) < 1_000_000,
            "PSI_RR timer should reset after injection"
        );
    }

    /// PSI_RR injection rewrites cached PAT/PMT CC monotonically so the
    /// receiver sees a continuous CC sequence on every PSI PID across
    /// repeated injections — regression cover for the bug where
    /// `maybe_inject_psi_padding` emitted cached bytes verbatim,
    /// re-using the CC stamped at observe time and producing
    /// duplicate-CC errors at the decoder.
    #[test]
    fn psi_rr_injection_advances_cc_monotonically() {
        let pacer = make_wallclock_pacer();
        let mut r = TsPtsRewriter::new(pacer.clone());
        let mut warmup = Vec::new();
        // Prime: one natural PSI emit. Both PAT and PMT come in with
        // source CC=0 (build_psi convention) and are stamped at the
        // first-seen seed (CC=0). Tracker afterwards: PAT=0, PMT=0.
        r.process(&build_psi(0x100, 0x101), &mut warmup);
        let pcr_pkt = build_pcr_packet(0x100, 50_000_000);

        // Trigger 5 successive injections; expect CC=1..=5 on each
        // injected PAT and PMT.
        for expected_cc in 1u8..=5 {
            let master_now = pacer.now_27mhz();
            r.last_psi_emit_master_27mhz =
                Some(crate::engine::ts_parse::pcr_add_27mhz(master_now, -600 * 27_000));
            let mut out = Vec::new();
            r.process(&pcr_pkt, &mut out);
            let pat = &out[..TS_PACKET_SIZE];
            let pmt = &out[TS_PACKET_SIZE..2 * TS_PACKET_SIZE];
            assert_eq!(
                pat[3] & 0x0F, expected_cc & 0x0F,
                "injection #{expected_cc}: PAT CC must advance monotonically"
            );
            assert_eq!(
                pmt[3] & 0x0F, expected_cc & 0x0F,
                "injection #{expected_cc}: PMT CC must advance monotonically"
            );
        }
    }

    /// Natural PSI emit interleaved with PSI_RR injection — the
    /// rewriter's CC counter must advance past the injected packets so
    /// subsequent natural emits don't collide with them (which is the
    /// receiver-visible failure mode pre-fix: cached injection at CC=N,
    /// then upstream's `rewrite_cc` produces natural CC=N → duplicate).
    #[test]
    fn psi_rr_natural_emit_advances_past_injections() {
        let pacer = make_wallclock_pacer();
        let mut r = TsPtsRewriter::new(pacer.clone()).without_start_marks();
        let pcr_pkt = build_pcr_packet(0x100, 50_000_000);

        // 1) First natural PSI emit: CC preserved from source (=0).
        let mut out1 = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut out1);
        assert_eq!(out1[3] & 0x0F, 0, "first natural PAT preserves source CC");
        assert_eq!(
            out1[TS_PACKET_SIZE + 3] & 0x0F,
            0,
            "first natural PMT preserves source CC"
        );

        // 2) Force an injection — PAT/PMT bumped to CC=1.
        let master_now = pacer.now_27mhz();
        r.last_psi_emit_master_27mhz =
            Some(crate::engine::ts_parse::pcr_add_27mhz(master_now, -600 * 27_000));
        let mut out2 = Vec::new();
        r.process(&pcr_pkt, &mut out2);
        assert_eq!(out2[3] & 0x0F, 1, "injected PAT CC bumps to 1");
        assert_eq!(
            out2[TS_PACKET_SIZE + 3] & 0x0F,
            1,
            "injected PMT CC bumps to 1"
        );

        // 3) Next natural PSI: source CC still 0, but the rewriter
        //    overrides to CC=2 so the on-wire sequence stays monotonic.
        let mut out3 = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut out3);
        assert_eq!(
            out3[3] & 0x0F,
            2,
            "next natural PAT continues at CC=2 post-injection"
        );
        assert_eq!(
            out3[TS_PACKET_SIZE + 3] & 0x0F,
            2,
            "next natural PMT continues at CC=2 post-injection"
        );
    }

    /// PSI_RR re-emits a PMT that spans two packets whole — both packets,
    /// on consecutive CCs — so a receiver can reassemble it. The cache used
    /// to hold only the PUSI packet: the injection was a lone first packet,
    /// a PMT no receiver could complete. A later unit that a CC gap cut
    /// short does not replace the cached good one.
    #[test]
    fn psi_rr_injects_a_multi_packet_pmt_whole() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, two_packet_pmt};
        const PMT_PID: u16 = 0x1000;
        let (sec, _) = two_packet_pmt(1, 0);
        let pmt = packetize_sections(PMT_PID, &[&sec], 3);
        assert_eq!(pmt.len(), 2);
        let pacer = make_wallclock_pacer();
        let mut r = TsPtsRewriter::new(pacer.clone());
        let mut natural = Vec::new();
        r.process(&pat_packet(&[(1, PMT_PID)], 0, 0), &mut natural);
        r.process(&[pmt[0], pmt[1]].concat(), &mut natural);
        // A damaged repeat: the continuation lost (CC gap) — cut short.
        let mut cut = pmt;
        cut[1][3] = (cut[1][3] & 0xF0) | ((cut[1][3] + 5) & 0x0F);
        r.process(&[cut[0], cut[1]].concat(), &mut natural);
        let last_natural_cc = natural[natural.len() - TS_PACKET_SIZE + 3] & 0x0F;

        r.last_psi_emit_master_27mhz = Some(crate::engine::ts_parse::pcr_add_27mhz(pacer.now_27mhz(), -600 * 27_000));
        let mut out = Vec::new();
        r.process(&build_pcr_packet(0x100, 50_000_000), &mut out);

        let pkts: Vec<&[u8]> = out.chunks(TS_PACKET_SIZE).collect();
        let pids: Vec<u16> = pkts.iter().map(|p| ts_pid(p)).collect();
        assert_eq!(pids, vec![PAT_PID, PMT_PID, PMT_PID, 0x100], "PAT, the whole PMT, then source");
        assert_eq!(pkts[1][3] & 0x0F, (last_natural_cc + 1) & 0x0F);
        assert_eq!(pkts[2][3] & 0x0F, (last_natural_cc + 2) & 0x0F);
        let mut asm = crate::engine::ts_parse::SectionAssembler::new();
        let mut got = Vec::new();
        for p in &pkts[1..3] {
            got.extend(asm.push_packet(p).map(|s| s.to_vec()));
        }
        assert_eq!(got, vec![sec.clone()], "the injected packets reassemble the source PMT");
        assert_eq!(mpeg2_crc32(&got[0]), 0);
    }

    /// A PAT and a PMT announcing the next ones (`current_next_indicator` 0)
    /// teach the rewriter nothing and are never what PSI_RR repeats. Read as
    /// the PAT, this one — two programs, other PMT PIDs — latched the MPTS
    /// passthrough for good and made the rewriter forget the program it had
    /// learned; read as the PMT, this one put its PCR PID among the
    /// program's; cached, either was the last copy of its table a PSI_RR
    /// repetition re-sent, which no receiver honouring the indicator takes
    /// for the table in force.
    #[test]
    fn announced_tables_teach_nothing_and_are_not_repeated() {
        use crate::engine::ts_test_fixtures::{
            announced, announced_section, packetize_sections, pat_packet, pmt_section,
        };
        const PMT_PID: u16 = 0x1000;
        let pat = pat_packet(&[(1, PMT_PID)], 0, 0);
        let pmt = packetize_sections(PMT_PID, &[&pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[])])], 0);
        let next_pmt = announced_section(pmt_section(1, 1, 0x101, &[], &[(0x24, 0x101, &[])]));
        let next_pmt = packetize_sections(PMT_PID, &[&next_pmt], 1);
        let next_pat = announced(pat_packet(&[(1, 0x1001), (2, 0x1002)], 1, 1));
        let pacer = make_wallclock_pacer();
        let mut r = TsPtsRewriter::new(pacer.clone());
        let mut natural = Vec::new();
        for pkt in [pat, pmt[0], next_pmt[0], next_pat] {
            r.process(&pkt, &mut natural);
        }
        assert!(!r.mpts_passthrough_latch, "one program in force");
        assert_eq!(r.pmt_pids, HashSet::from([PMT_PID]));
        assert_eq!(r.pcr_pids, HashSet::from([0x100]));
        assert_eq!(r.cached_pat, Some(pat));
        assert_eq!(r.cached_pmts.get(&PMT_PID), Some(&pmt));

        r.last_psi_emit_master_27mhz = Some(pcr_add_27mhz(pacer.now_27mhz(), -600 * 27_000));
        let mut out = Vec::new();
        r.process(&build_pcr_packet(0x100, 50_000_000), &mut out);
        let pkts: Vec<&[u8]> = out.chunks(TS_PACKET_SIZE).collect();
        assert_eq!(pkts.len(), 3, "PAT, PMT, then source");
        assert_eq!(&pkts[0][4..], &pat[4..], "the PAT in force");
        assert_eq!(&pkts[1][4..], &pmt[0][4..], "the PMT in force");
    }

    /// A source announcing its next PAT may send it ahead of the PAT in
    /// force in every PAT packet. The rewriter learns the program from the
    /// PAT in force behind it, caches the packet for PSI_RR, and follows the
    /// source when it applies the next one. Passing the whole packet over, a
    /// rewriter starting during the announcement learned no program — no
    /// PMT PID, no PCR PID — and had no PAT to repeat (edge#212).
    #[test]
    fn the_pat_in_force_behind_the_next_one_is_read() {
        use crate::engine::ts_test_fixtures::{
            next_pat_then_pat_in_force, packetize_sections, pat_packet, pmt_section,
        };
        let both = next_pat_then_pat_in_force(&[(1, 0x1001), (2, 0x1002)], &[(1, 0x1000)], 0, 0);
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[])]);
        let pmt = packetize_sections(0x1000, &[&pmt], 0);
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut out = Vec::new();
        for pkt in [both, pmt[0]] {
            r.process(&pkt, &mut out);
        }
        assert!(!r.mpts_passthrough_latch, "one program in force");
        assert_eq!(r.pmt_pids, HashSet::from([0x1000]));
        assert_eq!(r.pcr_pids, HashSet::from([0x100]));
        assert_eq!(r.cached_pat, Some(both));
        // The source applies the PAT it announced (version 1).
        let applied = pat_packet(&[(1, 0x1001)], 1, 1);
        r.process(&applied, &mut out);
        assert_eq!(r.pmt_pids, HashSet::from([0x1001]));
        assert_eq!(r.cached_pat, Some(applied));
    }

    /// First-emit CC seeding — the rewriter's first emit on a PSI PID
    /// preserves the source CC so cold start aligns with upstream's
    /// `rewrite_cc` value (no synthetic CC jump on the very first
    /// packet of the stream).
    #[test]
    fn psi_first_emit_preserves_source_cc() {
        let pacer = make_wallclock_pacer();
        let mut r = TsPtsRewriter::new(pacer).without_start_marks();
        let mut psi = build_psi(0x100, 0x101);
        // Patch source CCs to non-zero values so the seed is visible.
        psi[3] = (psi[3] & 0xF0) | 0x07;
        psi[TS_PACKET_SIZE + 3] = (psi[TS_PACKET_SIZE + 3] & 0xF0) | 0x0B;

        let mut out = Vec::new();
        r.process(&psi, &mut out);

        assert_eq!(
            out[3] & 0x0F,
            7,
            "first PAT emit must preserve the source CC (cold-start seed)"
        );
        assert_eq!(
            out[TS_PACKET_SIZE + 3] & 0x0F,
            11,
            "first PMT emit must preserve the source CC (cold-start seed)"
        );
    }

    /// SCTE-35 pts_adjustment is rewritten by the anchor offset so
    /// splice events fire at the correct moment relative to the
    /// regenerated PCR. CRC is recomputed to keep the section valid.
    #[test]
    fn scte35_pts_adjustment_rewritten() {
        use crate::engine::ts_parse::mpeg2_crc32 as crc32;
        let pacer = make_wallclock_pacer();
        let mut r = TsPtsRewriter::new(pacer);

        // Build PSI with an SCTE-35 PID (stream_type 0x86) at 0x1FFE.
        let psi = build_psi_with_scte35(0x100, 0x101, 0x1FFE);
        let mut buf = Vec::new();
        r.process(&psi, &mut buf);
        assert!(
            r.scte35_pids.contains(&0x1FFE),
            "SCTE-35 PID 0x1FFE must be classified"
        );

        // Establish anchor via a PCR packet.
        let _ = r.rewrite_pcr_value(123_456_789);

        // Build a SCTE-35 splice_info packet with known pts_adjustment.
        let src_pts_adj: u64 = 0x1_2345_6789;
        let scte_pkt = build_scte35_splice_info_packet(0x1FFE, src_pts_adj);
        let mut out = Vec::new();
        r.process(&scte_pkt, &mut out);

        // Find the SCTE packet in output (PSI_RR may inject PAT+PMT first;
        // SCTE packet is last). Last 188-byte chunk.
        let last_off = out.len() - TS_PACKET_SIZE;
        let last_pkt = &out[last_off..last_off + TS_PACKET_SIZE];
        assert_eq!(ts_pid(last_pkt), 0x1FFE);
        // Decode the rewritten pts_adjustment.
        let p = 4; // payload_offset (payload-only)
        let pointer = last_pkt[p] as usize;
        let sec = p + 1 + pointer;
        assert_eq!(last_pkt[sec], 0xFC, "table_id");
        let b4 = last_pkt[sec + 4];
        let new_pts_adj: u64 = (((b4 & 0x01) as u64) << 32)
            | ((last_pkt[sec + 5] as u64) << 24)
            | ((last_pkt[sec + 6] as u64) << 16)
            | ((last_pkt[sec + 7] as u64) << 8)
            | (last_pkt[sec + 8] as u64);
        let expected_offset = r.anchor_offset_90k();
        let expected = src_pts_adj.wrapping_add(expected_offset) & 0x1_FFFF_FFFF;
        assert_eq!(
            new_pts_adj, expected,
            "pts_adjustment must be shifted by anchor offset"
        );

        // CRC must validate (section computed over [table_id..crc) gives
        // the trailing 4 CRC bytes).
        let section_length =
            (((last_pkt[sec + 1] & 0x0F) as usize) << 8) | (last_pkt[sec + 2] as usize);
        let section_end = sec + 3 + section_length;
        let computed_crc = crc32(&last_pkt[sec..section_end - 4]);
        let stored_crc: u32 = ((last_pkt[section_end - 4] as u32) << 24)
            | ((last_pkt[section_end - 3] as u32) << 16)
            | ((last_pkt[section_end - 2] as u32) << 8)
            | (last_pkt[section_end - 1] as u32);
        assert_eq!(computed_crc, stored_crc, "CRC must be recomputed");
    }

    /// Continuous-segment PCR (< 500 ms inter-PCR delta) does NOT
    /// set DI=1.
    #[test]
    fn continuous_pcr_no_di() {
        use crate::engine::ts_parse::ts_discontinuity_indicator;
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut buf);

        let src_pcr_1: u64 = 1_000_000_000;
        let mut out1 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_pcr_1), &mut out1);

        // Normal 40 ms inter-PCR
        let src_pcr_2: u64 = src_pcr_1 + 40 * 27_000;
        let mut out2 = Vec::new();
        r.process(&build_pcr_packet(0x100, src_pcr_2), &mut out2);
        assert!(
            !ts_discontinuity_indicator(&out2[..TS_PACKET_SIZE]),
            "continuous-segment PCR must NOT set DI=1"
        );
    }

    /// A PES that starts before the first PCR — no anchor yet — is dropped
    /// whole (7a: it used to leave with its source timestamps, ~20 550 s off
    /// the live timeline, and trip a spurious DI downstream). The first PCR,
    /// riding in one of its continuation packets as on Sky, survives
    /// adaptation-field-only; the next PES is re-anchored; the PID's CC
    /// stays continuous.
    #[test]
    fn a_pes_started_before_the_first_pcr_is_dropped_whole() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut out = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut out);
        out.clear();
        let with_cc = |mut p: [u8; TS_PACKET_SIZE], cc: u8| {
            p[3] = (p[3] & 0xF0) | cc;
            p
        };
        let src_pcr = 900_000_000u64;
        let mut input = Vec::new();
        input.extend_from_slice(&with_cc(build_pes_packet_pts_only(0x100, 12_345_678), 4));
        input.extend_from_slice(&with_cc(crate::engine::ts_test_fixtures::payload_packet(0x100, 0), 5));
        input.extend_from_slice(&with_cc(build_pcr_packet(0x100, src_pcr), 6));
        input.extend_from_slice(&with_cc(crate::engine::ts_test_fixtures::payload_packet(0x100, 0), 7));
        let pts2 = src_pcr / 300 + 9_000;
        input.extend_from_slice(&with_cc(build_pes_packet_pts_only(0x100, pts2), 8));
        input.extend_from_slice(&with_cc(crate::engine::ts_test_fixtures::payload_packet(0x100, 0), 9));
        r.process(&input, &mut out);
        let v: Vec<&[u8]> = out.chunks(TS_PACKET_SIZE).filter(|p| ts_pid(p) == 0x100).collect();
        assert_eq!(v.len(), 3, "the PCR carrier and the second PES's two packets");
        assert_eq!(v[0][3] >> 4 & 0x3, 0b10, "the PCR survives adaptation-field-only");
        assert!(extract_pcr(v[0]).is_some());
        assert!(v.iter().all(|p| extract_pes_pts(p) != Some(12_345_678)), "no un-anchored PES");
        let pts_out = extract_pes_pts(v[1]).unwrap();
        let pcr_out = extract_pcr(v[0]).unwrap() / 300;
        assert_eq!((pts_out + (1 << 33) - pcr_out) % (1 << 33), 9_000, "re-anchored");
        let ccs: Vec<u8> = v.iter().map(|p| p[3] & 0x0F).collect();
        assert_eq!(ccs, vec![5, 6, 7], "AF-only then payload, continuous");
    }

    /// A PID joined mid-PES sends that PES's tail before its first PES
    /// start, which the gate then holds. The drop must be renumbered like
    /// any other: counted as "nothing sent yet", it left one continuity
    /// error at flow start on each such PID — every ES PID but the PMT's
    /// on a media-player MPTS, whose other programs run ahead of its PAT.
    #[test]
    fn a_pid_joined_mid_pes_keeps_its_cc_across_the_pes_the_gate_holds() {
        use crate::engine::ts_test_fixtures::{payload_packet, pes_start_packet};
        let ccs_on = |out: &[u8], pid: u16| -> Vec<u8> {
            out.chunks_exact(TS_PACKET_SIZE)
                .filter(|p| ts_pid(p) == pid && ts_has_payload(p))
                .map(|p| p[3] & 0x0F)
                .collect()
        };
        // One program: the tail goes out, the PES started before the
        // first PCR is held, the next passes once the PCR anchored.
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut out = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut out);
        out.clear();
        let src_pcr = 900_000_000u64;
        r.process(&payload_packet(0x101, 3), &mut out);
        r.process(&payload_packet(0x101, 4), &mut out);
        r.process(&pes_start_packet(0x101, 5, 0xC0, 12_345_678, None), &mut out);
        r.process(&payload_packet(0x101, 6), &mut out);
        r.process(&build_pcr_packet(0x100, src_pcr), &mut out);
        r.process(&pes_start_packet(0x101, 7, 0xC0, src_pcr / 300 + 9_000, None), &mut out);
        r.process(&payload_packet(0x101, 8), &mut out);
        assert!(
            out.chunks_exact(TS_PACKET_SIZE).all(|p| extract_pes_pts(p) != Some(12_345_678)),
            "the PES started before the anchor is held"
        );
        assert_eq!(ccs_on(&out, 0x101), vec![3, 4, 5, 6], "SPTS: CC continuous");

        // A media-player MPTS: the tail ahead of the PAT, the held PES,
        // the latch into verbatim passthrough, the next PES.
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut out = Vec::new();
        r.process(&payload_packet(0x44D, 0), &mut out);
        r.process(&payload_packet(0x44D, 1), &mut out);
        r.process(&pes_start_packet(0x44D, 2, 0xE0, 8_000_000, None), &mut out);
        r.process(&payload_packet(0x44D, 3), &mut out);
        r.process(&build_mpts_pat(6), &mut out);
        assert!(r.mpts_passthrough_latch);
        r.process(&payload_packet(0x44D, 4), &mut out);
        r.process(&pes_start_packet(0x44D, 5, 0xE0, 8_003_600, None), &mut out);
        r.process(&payload_packet(0x44D, 6), &mut out);
        assert_eq!(ccs_on(&out, 0x44D), vec![0, 1, 2, 3], "MPTS: CC continuous");
    }

    /// A small backward PCR step is the source's own and passes through as
    /// the step it is — with its DI when the source set one (an upstream
    /// transcode chain raising its PCR delay). Bridging it would move every
    /// PES timestamp forward instead.
    #[test]
    fn a_small_backward_pcr_step_passes_through_with_its_di() {
        for di in [true, false] {
            let mut r = TsPtsRewriter::new(make_wallclock_pacer());
            let mut out = Vec::new();
            r.process(&build_psi(0x100, 0x101), &mut out);
            let t = 2_000_000_000u64;
            out.clear();
            r.process(&build_pcr_packet(0x100, t), &mut out);
            let first = extract_pcr(&out[out.len() - TS_PACKET_SIZE..]).unwrap();
            let mut step = build_pcr_packet(0x100, t - 10 * 27_000);
            if di {
                set_discontinuity_indicator(&mut step);
            }
            out.clear();
            r.process(&step, &mut out);
            let p = &out[out.len() - TS_PACKET_SIZE..];
            assert_eq!(first - extract_pcr(p).unwrap(), 10 * 27_000, "di {di}");
            assert_eq!(ts_discontinuity_indicator(p), di, "the source's DI, and only that");
        }
    }

    /// An ingress transcode raising its PCR delay (`ts_pcr_remux`) steps
    /// only its PCR back, with DI. Through the muxer-mode rewriter that
    /// stays a PCR step: every PES timestamp keeps one offset from its
    /// source value across the raise, so PTS-driven outputs see no gap —
    /// also for a raise past the rewriter's 500 ms discontinuity threshold
    /// (a frame 1 s late: a deep encoder pipeline's first latch), which the
    /// transcode names as its own step (`note_upstream_pcr_steps`). Bridged
    /// as a source discontinuity, that moved every PES on the flow, the
    /// passthrough audio's included, on by the raise.
    #[test]
    fn an_ingress_pcr_delay_raise_keeps_pes_timestamps_continuous() {
        use crate::engine::ts_parse::pcr_only_packet;
        use crate::engine::ts_pcr_remux::TsPcrRemux;
        use crate::engine::ts_test_fixtures::pes_start_packet;
        const MS: u64 = 27_000;
        for late_ms in [150u64, 1_000] {
            let (v, a) = (0x100u16, 0x101u16);
            let t0 = 900_000_000u64;
            let mut input = build_psi(v, a);
            let mut src_pes = Vec::new();
            let (mut vcc, mut acc) = (0u8, 0u8);
            for k in 0..40u64 {
                let t = t0 + k * 40 * MS;
                input.extend_from_slice(&pcr_only_packet(v, vcc.wrapping_sub(1) & 0x0F, t, false));
                let apts = (t + 100 * MS) / 300;
                input.extend_from_slice(&pes_start_packet(a, acc, 0xC0, apts, None));
                acc = (acc + 1) & 0x0F;
                // Re-encoded video 50 ms ahead of its PCR — except frame
                // 20, `late_ms` late: the guard raises D.
                let vdts = (if k == 20 { t - late_ms * MS } else { t + 50 * MS }) / 300;
                input.extend_from_slice(&pes_start_packet(v, vcc, 0xE0, vdts, Some(vdts)));
                vcc = (vcc + 1) & 0x0F;
                src_pes.push(apts);
                src_pes.push(vdts);
            }
            let mut remux = TsPcrRemux::new();
            remux.report_pcr_steps();
            remux.set_replaced_pids(None, Some(v));
            let mut mid = Vec::new();
            remux.process(&input, &mut mid);
            let d = remux.offset_27mhz();
            if late_ms == 150 {
                assert_eq!(d, 230 * MS, "the guard raised D");
            } else {
                assert!(d > 580 * MS, "a raise past the rewriter's 500 ms threshold: D {} ms", d / MS);
            }
            let mut r = TsPtsRewriter::new(make_wallclock_pacer());
            r.note_upstream_pcr_steps(remux.take_pcr_steps());
            let mut out = Vec::new();
            r.process(&mid, &mut out);
            let mut pes = Vec::new();
            let mut pcrs = Vec::new();
            for p in out.chunks(TS_PACKET_SIZE) {
                if let Some(v) = extract_pcr(p) {
                    pcrs.push((v, ts_discontinuity_indicator(p)));
                }
                if ts_pusi(p)
                    && let Some(pts) = extract_pes_pts(p)
                {
                    pes.push(pts);
                }
            }
            assert_eq!(pes.len(), src_pes.len(), "{late_ms}: no PES dropped");
            let off = |o: u64, s: u64| (o + (1 << 33) - s) % (1 << 33);
            let first = off(pes[0], src_pes[0]);
            for (i, (o, s)) in pes.iter().zip(&src_pes).enumerate() {
                assert_eq!(off(*o, *s), first, "{late_ms}: PES {i}: one offset across the raise");
            }
            // The raise is one DI'd PCR step back of the raise less the 40 ms
            // the input moved on.
            let steps: Vec<(i64, bool)> =
                pcrs.windows(2).map(|w| (w[1].0 as i64 - w[0].0 as i64, w[1].1)).collect();
            assert_eq!(steps.iter().filter(|s| s.1).count(), 1, "{late_ms}: one DI");
            let back = steps.iter().find(|s| s.1).unwrap();
            assert_eq!(back.0, 40 * MS as i64 - (d - 80 * MS) as i64, "{late_ms}");
            assert!(steps.iter().filter(|s| !s.1).all(|s| s.0 == 40 * MS as i64));
        }
    }

    /// A step the transcode did not make is still the source's: without its
    /// report the same 1 s-late raise is bridged (the PCR stays monotonic,
    /// the PES move) — what the report exists to prevent.
    #[test]
    fn an_unreported_pcr_step_past_500_ms_is_bridged() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut out = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut out);
        let ms = 27_000u64;
        let t0 = 900_000_000u64;
        r.process(&build_pcr_packet(0x100, t0), &mut out);
        r.process(&build_pcr_packet(0x100, t0 + 40 * ms), &mut out);
        let before = r.anchor.src_27mhz;
        r.process(&build_pcr_packet(0x100, t0 + 80 * ms - 900 * ms), &mut out);
        assert_ne!(r.anchor.src_27mhz, before, "bridged: the anchor moved");
        // Reported, the same step leaves the anchor alone.
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        r.process(&build_psi(0x100, 0x101), &mut out);
        r.process(&build_pcr_packet(0x100, t0), &mut out);
        r.process(&build_pcr_packet(0x100, t0 + 40 * ms), &mut out);
        let before = r.anchor.src_27mhz;
        let stepped = t0 + 80 * ms - 900 * ms;
        r.note_upstream_pcr_steps(vec![(stepped, 900 * ms as i64)]);
        out.clear();
        r.process(&build_pcr_packet(0x100, stepped), &mut out);
        assert_eq!(r.anchor.src_27mhz, before, "passed through: the anchor stays");
        let p = &out[out.len() - TS_PACKET_SIZE..];
        assert!(extract_pcr(p).is_some() && !ts_discontinuity_indicator(p), "the step as it came, no bridge DI");
        // A report names only the chunk it came with.
        r.process(&build_pcr_packet(0x100, stepped + 40 * ms), &mut out);
        assert!(r.upstream_pcr_steps.is_empty());
    }

    /// PES on a program whose PCR_PID never carries a PCR — an audio-only
    /// RTMP publish (the muxer names the absent video PID) — are held for
    /// at most 2 s of PES time, then pass on the source clock with
    /// `clock_rewrite_no_pcr`. A PCR arriving later starts regeneration,
    /// with DI.
    #[test]
    fn pes_with_no_pcr_on_the_pcr_pid_pass_after_the_hold_window() {
        use crate::engine::ts_test_fixtures::pes_start_packet;
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let (tx, mut rx) = crate::manager::events::event_channel();
        r.set_event_sink(tx, "in-1");
        let mut out = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut out);
        out.clear();
        // 3 s of AAC frames (1920 ticks = 21.3 ms) on the audio PID.
        let pts0 = 1_000_000u64;
        let frames: Vec<u64> = (0..141u64).map(|k| pts0 + k * 1_920).collect();
        for (k, pts) in frames.iter().enumerate() {
            r.process(&pes_start_packet(0x101, k as u8, 0xC0, *pts, None), &mut out);
        }
        let got: Vec<u64> = out.chunks(TS_PACKET_SIZE).filter_map(extract_pes_pts).collect();
        assert!(!got.is_empty(), "the gate opened");
        // The PES that expired the window passes; so does everything after.
        let first = got[0];
        // 94 steps of 1920 ticks are the first to reach 2 s.
        assert_eq!(first, pts0 + 94 * 1_920, "2 s of PES time held");
        let at = frames.iter().position(|p| *p == first).unwrap();
        assert_eq!(got, frames[at..].to_vec(), "source timestamps, unchanged");
        let ev = rx.try_recv().expect("warning emitted");
        assert_eq!(ev.details.unwrap()["error_code"], "clock_rewrite_no_pcr");
        // A PCR on the PCR PID: the anchor is established, with DI, and the
        // next PES are regenerated against it.
        out.clear();
        let src_pcr = (pts0 + 141 * 1_920) * 300;
        r.process(&build_pcr_packet(0x100, src_pcr), &mut out);
        assert!(ts_discontinuity_indicator(&out[out.len() - TS_PACKET_SIZE..]));
        let out_pcr = extract_pcr(&out[out.len() - TS_PACKET_SIZE..]).unwrap();
        out.clear();
        let pts = pts0 + 142 * 1_920;
        r.process(&pes_start_packet(0x101, 1, 0xC0, pts, None), &mut out);
        let rewritten = extract_pes_pts(&out[out.len() - TS_PACKET_SIZE..]).unwrap();
        assert_eq!(rewritten, (out_pcr / 300 + 1_920) & ((1 << 33) - 1));
    }

    /// A PMT whose PCR_PID is 0x1FFF over a stream with no PCR anywhere
    /// still emits its PES once the hold window expires.
    #[test]
    fn a_pmt_with_pcr_pid_1fff_and_no_pcr_still_emits_pes() {
        use crate::engine::ts_test_fixtures::{
            packetize_sections, pat_packet, pes_start_packet, pmt_section,
        };
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut out = Vec::new();
        r.process(&pat_packet(&[(1, 0x1000)], 0, 0), &mut out);
        let pmt = pmt_section(1, 0, 0x1FFF, &[], &[(0x0F, 0x101, &[])]);
        r.process(&packetize_sections(0x1000, &[&pmt], 0)[0], &mut out);
        assert!(r.pmt_learned && r.pcr_pids.is_empty());
        out.clear();
        for k in 0..200u64 {
            r.process(&pes_start_packet(0x101, k as u8, 0xC0, 90_000 + k * 1_920, None), &mut out);
        }
        let n = out.chunks(TS_PACKET_SIZE).filter(|p| extract_pes_pts(p).is_some()).count();
        assert!(n > 100, "PES flow after the window: {n}");
    }

    /// A PCR on a PID the PMT does not name as its PCR_PID — a source with
    /// the PCR on its video PID as well as on a PID of its own — passes on
    /// the source clock, while that PID's PES timestamps are regenerated
    /// against the PCR PID's. A PID-bus slot that reads such a PID from an
    /// input-host flow's input carries those PCRs (docs/clocking.md, "PCR
    /// rewriting and PCR passthrough are all-or-nothing per input").
    #[test]
    fn a_pcr_off_the_pcr_pid_passes_on_the_source_clock() {
        use crate::engine::ts_test_fixtures::{
            packetize_sections, pat_packet, pes_start_packet, pmt_section,
        };
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut out = Vec::new();
        r.process(&pat_packet(&[(1, 0x1000)], 0, 0), &mut out);
        let pmt = pmt_section(1, 0, 0x1FE, &[], &[(0x1B, 0x100, &[])]);
        r.process(&packetize_sections(0x1000, &[&pmt], 0)[0], &mut out);
        let src_pcr = 900_000 * 300;
        out.clear();
        r.process(&build_pcr_packet(0x1FE, src_pcr), &mut out);
        let regenerated = extract_pcr(&out[out.len() - TS_PACKET_SIZE..]).unwrap();
        out.clear();
        r.process(&build_pcr_packet(0x100, src_pcr), &mut out);
        assert_eq!(out.len(), TS_PACKET_SIZE);
        assert_eq!(extract_pcr(&out), Some(src_pcr), "the video PID's PCR, as it came");
        out.clear();
        r.process(&pes_start_packet(0x100, 1, 0xE0, 900_000 + 3_600, None), &mut out);
        let pts = extract_pes_pts(&out[out.len() - TS_PACKET_SIZE..]).unwrap();
        assert_eq!(pts, (regenerated / 300 + 3_600) & ((1 << 33) - 1), "the video PID's PTS, regenerated");
    }

    /// After PCR anchor, PES PTS rewrites preserve source PCR→PTS delta.
    #[test]
    fn pes_pts_preserves_pcr_pts_delta_after_anchor() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut buf);

        let src_pcr: u64 = 10_000_000; // 27 MHz
        let src_pcr_90k = src_pcr / 300;
        let _ = r.rewrite_pcr_value(src_pcr); // anchor

        // PES PTS at src_pcr_90k + 7200 (80 ms ahead = standard pre-roll)
        let src_pts = src_pcr_90k + 7200;
        let (new_pts, _) = r.rewrite_pes_values(src_pts, None, false);
        // Output PCR at anchor time = (master_now - PCR_PREROLL) / 300
        // Output PTS - Output PCR = (src_pts - src_pcr_90k) = 7200
        // So new_pts - new_pcr_90k = 7200
        let new_pcr_90k = (r.anchor.out_27mhz / 300) & 0x1_FFFF_FFFF;
        let delta = new_pts.wrapping_sub(new_pcr_90k) & 0x1_FFFF_FFFF;
        // Should be ~7200 (PCR pre-roll delta from source preserved)
        assert!(
            delta == 7200 || delta == 7199 || delta == 7201,
            "PCR-PTS delta should be preserved ~7200 (source pre-roll); got {delta}"
        );
    }

    /// DTS-PTS delta preserved.
    #[test]
    fn dts_pts_delta_preserved() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut buf);
        // Anchor with PCR.
        let _ = r.rewrite_pcr_value(5_000_000);
        let src_pts: u64 = 5_000_000 / 300 + 9000; // 100 ms after PCR
        let src_dts: u64 = src_pts - 3600; // DTS leads PTS by 40 ms
        let (new_pts, new_dts) = r.rewrite_pes_values(src_pts, Some(src_dts), false);
        let new_delta = new_pts.wrapping_sub(new_dts.unwrap()) & 0x1_FFFF_FFFF;
        let src_delta = src_pts.wrapping_sub(src_dts);
        assert_eq!(new_delta, src_delta, "PTS-DTS delta preserved");
    }

    /// A PES header carrying **both** PTS and DTS must come out of the
    /// byte-level rewrite with both fields updated *and* the right marker
    /// nibbles — `0b0011` on the PTS field, `0b0001` on the DTS field
    /// (ISO/IEC 13818-1 §2.4.3.7). Leaving the PTS-only marker (`0b0010`) on a
    /// PTS+DTS header makes a conforming demuxer misparse the pair, so the
    /// marker is as load-bearing as the value — and `extract_pes_*` read the
    /// values without checking it. `dts_pts_delta_preserved` covers the
    /// arithmetic in `rewrite_pes_values`; this covers the packet rewrite that
    /// carries it onto the wire.
    #[test]
    fn pes_dts_rewritten_in_place_with_correct_markers() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut buf);
        let _ = r.rewrite_pcr_value(5_000_000); // anchor

        let src_pts: u64 = 5_000_000 / 300 + 9000; // 100 ms after PCR
        let src_dts: u64 = src_pts - 3600; // DTS leads PTS by 40 ms

        let mut out = Vec::new();
        r.process(&build_pes_packet_pts_and_dts(0x100, src_pts, src_dts), &mut out);

        // `process` may emit injected PSI / padding ahead of the PES, so find
        // the video PES rather than assuming it is the first packet out.
        let pes = out
            .chunks_exact(TS_PACKET_SIZE)
            .find(|p| {
                let pid = (((p[1] & 0x1F) as u16) << 8) | p[2] as u16;
                pid == 0x100 && p[1] & 0x40 != 0
            })
            .expect("video PES packet present in output");

        let new_pts = extract_pes_pts(pes).expect("PES PTS present");
        let new_dts = extract_pes_dts(pes).expect("PES DTS present");

        // Guard against a vacuous pass: the source packet already carries the
        // right delta and markers, so assert the rewrite actually moved both
        // fields off their source values before checking what it preserved.
        assert_ne!(new_pts, src_pts, "PTS must be re-anchored after the PCR anchor");
        assert_ne!(new_dts, src_dts, "DTS must be re-anchored after the PCR anchor");

        // Decode order and the B-frame reorder gap survive the rewrite.
        assert_eq!(
            new_pts.wrapping_sub(new_dts) & 0x1_FFFF_FFFF,
            src_pts - src_dts,
            "PTS-DTS delta must survive the byte-level rewrite",
        );

        // AFC is 0b01 on this packet, so the payload starts at offset 4: the
        // PTS field is at 4+9 and the DTS field at 4+14.
        assert_eq!(
            pes[13] >> 4,
            0b0011,
            "PTS marker nibble must stay 0b0011 while DTS is present",
        );
        assert_eq!(pes[18] >> 4, 0b0001, "DTS marker nibble must be 0b0001");
    }

    /// Audio lipsync offset is applied; video unaffected.
    #[test]
    fn lipsync_audio_only() {
        let handle = MasterClockHandle::new(
            Arc::new(WallclockMaster::new()),
            MasterClockKind::Wallclock,
        );
        handle.set_lipsync_offset_90k(900); // +10 ms
        let pacer = Arc::new(AvSyncPacer::new(handle));
        let mut r = TsPtsRewriter::new(pacer);
        let mut buf = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut buf);
        let _ = r.rewrite_pcr_value(10_000_000);
        let src_pts: u64 = 33_333 + 7_200; // some PTS in the future
        let (audio_pts, _) = r.rewrite_pes_values(src_pts, None, true);
        let (video_pts, _) = r.rewrite_pes_values(src_pts, None, false);
        let diff = audio_pts.wrapping_sub(video_pts) & 0x1_FFFF_FFFF;
        assert_eq!(diff, 900, "audio PTS should be lipsync_offset (900) ahead of video");
    }

    /// PCR rate matches source rate over many samples.
    #[test]
    fn pcr_rate_tracking() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        r.process(&build_psi(0x100, 0x101), &mut buf);
        // Feed 10 PCRs each 40 ms apart (broadcast standard)
        let start: u64 = 100_000_000;
        let step: u64 = 40 * 27_000;
        let mut last_out = None;
        for i in 0..10 {
            let pkt = build_pcr_packet(0x100, start + i * step);
            let mut out = Vec::new();
            r.process(&pkt, &mut out);
            let pcr = extract_pcr(&out[..TS_PACKET_SIZE]).unwrap();
            if let Some(prev) = last_out {
                let delta: u64 = pcr.wrapping_sub(prev);
                assert_eq!(
                    delta, step,
                    "output PCR advance should match source step exactly"
                );
            }
            last_out = Some(pcr);
        }
    }

    /// Build a minimal MPTS PAT (one TS packet) listing N programs, each
    /// pointing at PMT PID `0x100 + i`. Helper for the MPTS-passthrough
    /// regression below.
    fn build_mpts_pat(program_count: usize) -> [u8; TS_PACKET_SIZE] {
        use crate::engine::ts_parse::mpeg2_crc32;
        assert!((1..=16).contains(&program_count));
        let mut pat = [0xFFu8; TS_PACKET_SIZE];
        pat[0] = TS_SYNC_BYTE;
        pat[1] = 0x40;
        pat[2] = 0x00;
        pat[3] = 0x10;
        pat[4] = 0x00;
        // Section payload: 5 fixed bytes + 4×N + 4 CRC.
        let section_length: usize = 5 + 4 * program_count + 4;
        pat[5] = 0x00;
        pat[6] = 0xB0 | (((section_length >> 8) as u8) & 0x0F);
        pat[7] = (section_length & 0xFF) as u8;
        pat[8] = 0x00;
        pat[9] = 0x01;
        pat[10] = 0xC1;
        pat[11] = 0x00;
        pat[12] = 0x00;
        for i in 0..program_count {
            let off = 13 + i * 4;
            let prog_no = (i as u16) + 1;
            let pmt_pid = 0x100u16 + i as u16;
            pat[off] = ((prog_no >> 8) & 0xFF) as u8;
            pat[off + 1] = (prog_no & 0xFF) as u8;
            pat[off + 2] = 0xE0 | (((pmt_pid >> 8) as u8) & 0x1F);
            pat[off + 3] = (pmt_pid & 0xFF) as u8;
        }
        let crc_end = 5 + 3 + section_length;
        let crc = mpeg2_crc32(&pat[5..crc_end - 4]);
        pat[crc_end - 4] = (crc >> 24) as u8;
        pat[crc_end - 3] = (crc >> 16) as u8;
        pat[crc_end - 2] = (crc >> 8) as u8;
        pat[crc_end - 1] = crc as u8;
        pat
    }

    /// MPTS guard: a PAT showing > 1 program latches the rewriter into
    /// verbatim passthrough mode. Subsequent PCR + PES packets emit
    /// byte-for-byte unchanged, regardless of how far apart the per-PID
    /// source PCR values are. Without this latch, the shared
    /// `ClockAnchor` model treats every PID's PCR as a discontinuity
    /// against the previous-PID's PCR, fires DI=1 on every PCR, and
    /// corrupts output PCR values by the inter-PID clock skew
    /// (commonly multi-second on real-world MPTS captures).
    #[test]
    fn mpts_pat_latches_into_verbatim_passthrough() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer()).without_start_marks();
        let mut buf = Vec::new();
        // 10-program PAT — typical of a broadcast MPTS capture (matches
        // `broadcast-mpts-hevc-1080p-hd-russia-dttv.ts` shape that
        // exposed the original bug).
        let pat = build_mpts_pat(10);
        r.process(&pat, &mut buf);
        assert!(r.mpts_passthrough_latch, "PAT with 10 programs MUST latch the MPTS guard");
        assert_eq!(buf.len(), TS_PACKET_SIZE);
        assert_eq!(&buf[..], &pat[..], "PAT itself passes verbatim");

        // PCRs from two different "program" clock domains, 13 seconds
        // apart in the source 27 MHz space — mirrors the real-world
        // multi-program MPTS pattern where each program has its own
        // independent encoder clock. Without the latch, the second PCR
        // would trip the backward-discontinuity bridge and emit a
        // bridged (not source) PCR value.
        let src_pcr_a: u64 = 1_000_000_000;
        let src_pcr_b: u64 = src_pcr_a - 13 * 27_000_000; // 13 s "earlier"

        let pkt_a = build_pcr_packet(0x200, src_pcr_a);
        let pkt_b = build_pcr_packet(0x300, src_pcr_b);

        let mut out_a = Vec::new();
        r.process(&pkt_a, &mut out_a);
        assert_eq!(out_a.len(), TS_PACKET_SIZE);
        assert_eq!(&out_a[..], &pkt_a[..], "PCR-A passes verbatim under MPTS latch");
        assert_eq!(extract_pcr(&out_a).unwrap(), src_pcr_a, "PCR-A value unchanged");

        let mut out_b = Vec::new();
        r.process(&pkt_b, &mut out_b);
        assert_eq!(out_b.len(), TS_PACKET_SIZE);
        assert_eq!(&out_b[..], &pkt_b[..], "PCR-B passes verbatim under MPTS latch");
        assert_eq!(
            extract_pcr(&out_b).unwrap(),
            src_pcr_b,
            "PCR-B value preserved exactly — no anchor bridge, no DI=1 flag, \
             source clocks pass through untouched"
        );

        // DI=1 must NOT be set (the source didn't have it; the latch
        // prevented us from spuriously adding it).
        use crate::engine::ts_parse::ts_discontinuity_indicator;
        assert!(
            !ts_discontinuity_indicator(&out_b),
            "MPTS latch must NOT flag DI=1 on cross-PID PCRs"
        );
    }

    /// Counter-regression: an SPTS PAT (single program) must NOT latch.
    /// The muxer-mode rewriter must continue to regenerate PCR + PES PTS
    /// on SPTS streams — that's the primary use case.
    #[test]
    fn spts_pat_does_not_latch() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        let pat = build_mpts_pat(1);
        r.process(&pat, &mut buf);
        assert!(
            !r.mpts_passthrough_latch,
            "single-program PAT must leave the rewriter in muxer mode"
        );
    }

    /// A stream that becomes several programs after its PCR was regenerated:
    /// the first source PCR on that PCR PID is on another clock and carries
    /// DI=1, with the packets around it and every other PID's as they come.
    /// With no PCR regenerated there is none to mark.
    #[test]
    fn the_latch_marks_the_pcr_it_stops_regenerating() {
        use crate::engine::ts_parse::ts_discontinuity_indicator;
        let pcr_at = |pid: u16, s: u64| build_pcr_packet(pid, s * 27_000_000);
        for regenerated in [true, false] {
            let mut r = TsPtsRewriter::new(make_wallclock_pacer()).without_start_marks();
            let mut out = Vec::new();
            r.process(&build_psi(0x200, 0x201), &mut out);
            // A PES ahead of any PCR is dropped: the PID is renumbered from here.
            r.process(&build_pes_packet_pts_only(0x200, 90_000), &mut out);
            if regenerated {
                out.clear();
                r.process(&pcr_at(0x200, 1_000), &mut out);
                assert_ne!(extract_pcr(&out), Some(1_000 * 27_000_000), "regenerated");
            }
            let stream = [
                build_mpts_pat(2),
                build_pes_packet_pts_only(0x200, 90_000),
                pcr_at(0x201, 1_001),
                pcr_at(0x300, 5),
                pcr_at(0x200, 1_001),
                pcr_at(0x200, 1_002),
            ];
            out.clear();
            r.process(&stream.concat(), &mut out);
            assert!(r.mpts_passthrough_latch);
            assert_eq!(out.len(), stream.len() * TS_PACKET_SIZE);
            for (i, (got, sent)) in out.chunks(TS_PACKET_SIZE).zip(&stream).enumerate().skip(1) {
                let marked = regenerated && i == 4;
                assert_eq!(ts_discontinuity_indicator(got), marked, "packet {i}");
                let mut expected = sent.to_vec();
                expected[3] = expected[3] & 0xF0 | got[3] & 0x0F;
                expected[5] |= if marked { 0x80 } else { 0 };
                assert_eq!(got, expected, "packet {i}: {regenerated}");
            }
        }
    }

    /// One-way latch: once SPTS-rewriter mode is left behind, a later
    /// MPTS PAT version must keep the latch ON. PMT-version churn on
    /// real broadcast captures bumps the PAT once per loop wrap — if
    /// the latch unlatched on a single-program PAT, the rewriter would
    /// flip back into muxer mode (with the discontinuity bridge firing
    /// on the next cross-PID PCR) and produce a one-time anchor reset
    /// glitch every time the PAT churn happens to drop a program.
    #[test]
    fn mpts_latch_is_one_way() {
        let mut r = TsPtsRewriter::new(make_wallclock_pacer());
        let mut buf = Vec::new();
        // First PAT: 5 programs → latches.
        r.process(&build_mpts_pat(5), &mut buf);
        assert!(r.mpts_passthrough_latch);
        // Bump the PAT version and report only 1 program. The latch
        // must STAY set — there's no path to unlatch.
        let mut spts_pat = build_mpts_pat(1);
        // Bump version (bits 1..5 of the version_number byte at
        // sec_off + 5 = byte 10).
        spts_pat[10] = (spts_pat[10] & 0xC1) | (0x01 << 1);
        // Recompute CRC since we tampered with the section body.
        use crate::engine::ts_parse::mpeg2_crc32;
        let section_length = (((spts_pat[6] & 0x0F) as usize) << 8) | (spts_pat[7] as usize);
        let crc_end = 5 + 3 + section_length;
        let crc = mpeg2_crc32(&spts_pat[5..crc_end - 4]);
        spts_pat[crc_end - 4] = (crc >> 24) as u8;
        spts_pat[crc_end - 3] = (crc >> 16) as u8;
        spts_pat[crc_end - 2] = (crc >> 8) as u8;
        spts_pat[crc_end - 1] = crc as u8;
        let mut out = Vec::new();
        r.process(&spts_pat, &mut out);
        assert!(
            r.mpts_passthrough_latch,
            "subsequent SPTS PAT must NOT unlatch — latch is one-way"
        );
    }

    // ── DVB 0x06 private-ES classification (descriptor-aware) ─────────

    /// PAT (program 1 → PMT 0x20) + PMT on PID 0x20 with PCR_PID 0x100
    /// and an arbitrary ES list of `(stream_type, pid, descriptors)`.
    fn build_psi_with_es(entries: &[(u8, u16, &[u8])]) -> Vec<u8> {
        use crate::engine::ts_parse::mpeg2_crc32;
        let pmt_pid: u16 = 0x20;

        let mut pat = [0xFFu8; TS_PACKET_SIZE];
        pat[0] = TS_SYNC_BYTE;
        pat[1] = 0x40;
        pat[2] = 0x00;
        pat[3] = 0x10;
        pat[4] = 0x00;
        let section_length: usize = 5 + 4 + 4;
        pat[5] = 0x00;
        pat[6] = 0xB0 | (((section_length >> 8) as u8) & 0x0F);
        pat[7] = (section_length & 0xFF) as u8;
        pat[8] = 0x00;
        pat[9] = 0x01;
        pat[10] = 0xC1;
        pat[11] = 0x00;
        pat[12] = 0x00;
        pat[13] = 0x00;
        pat[14] = 0x01;
        pat[15] = 0xE0 | (((pmt_pid >> 8) as u8) & 0x1F);
        pat[16] = (pmt_pid & 0xFF) as u8;
        let crc_end = 5 + 3 + section_length;
        let crc = mpeg2_crc32(&pat[5..crc_end - 4]);
        pat[crc_end - 4] = (crc >> 24) as u8;
        pat[crc_end - 3] = (crc >> 16) as u8;
        pat[crc_end - 2] = (crc >> 8) as u8;
        pat[crc_end - 1] = crc as u8;

        let es_bytes: usize = entries.iter().map(|(_, _, d)| 5 + d.len()).sum();
        let body_len: usize = 9 + es_bytes + 4;
        let mut pmt = [0xFFu8; TS_PACKET_SIZE];
        pmt[0] = TS_SYNC_BYTE;
        pmt[1] = 0x40 | (((pmt_pid >> 8) as u8) & 0x1F);
        pmt[2] = (pmt_pid & 0xFF) as u8;
        pmt[3] = 0x10;
        pmt[4] = 0x00;
        pmt[5] = 0x02;
        pmt[6] = 0xB0 | (((body_len >> 8) as u8) & 0x0F);
        pmt[7] = (body_len & 0xFF) as u8;
        pmt[8] = 0x00;
        pmt[9] = 0x01;
        pmt[10] = 0xC1;
        pmt[11] = 0x00;
        pmt[12] = 0x00;
        // PCR_PID = 0x100
        pmt[13] = 0xE0 | (((0x100u16 >> 8) as u8) & 0x1F);
        pmt[14] = 0x00;
        pmt[15] = 0xF0;
        pmt[16] = 0x00; // program_info_length = 0
        let mut pos = 17;
        for (st, pid, descs) in entries {
            pmt[pos] = *st;
            pmt[pos + 1] = 0xE0 | (((pid >> 8) as u8) & 0x1F);
            pmt[pos + 2] = (pid & 0xFF) as u8;
            pmt[pos + 3] = 0xF0 | (((descs.len() >> 8) as u8) & 0x0F);
            pmt[pos + 4] = (descs.len() & 0xFF) as u8;
            pmt[pos + 5..pos + 5 + descs.len()].copy_from_slice(descs);
            pos += 5 + descs.len();
        }
        let pmt_crc_end = 5 + 3 + body_len;
        let pmt_crc = mpeg2_crc32(&pmt[5..pmt_crc_end - 4]);
        pmt[pmt_crc_end - 4] = (pmt_crc >> 24) as u8;
        pmt[pmt_crc_end - 3] = (pmt_crc >> 16) as u8;
        pmt[pmt_crc_end - 2] = (pmt_crc >> 8) as u8;
        pmt[pmt_crc_end - 1] = pmt_crc as u8;

        let mut out = Vec::with_capacity(2 * TS_PACKET_SIZE);
        out.extend_from_slice(&pat);
        out.extend_from_slice(&pmt);
        out
    }

    /// The Network-TEN shape that produced silent audio in production:
    /// H.264 video (0x1B) + AC-3 carried as DVB 0x06 + AC-3 descriptor
    /// (0x6A) + teletext as a second 0x06 ES. ALL three PES streams
    /// must be re-anchored coherently with the regenerated PCR, the
    /// AC-3 PID must be classified Audio (lipsync trim applies), and
    /// teletext must be re-anchored WITHOUT lipsync.
    #[test]
    fn dvb_ac3_in_0x06_and_teletext_pes_are_reanchored() {
        const VIDEO_PID: u16 = 0x100;
        const AC3_PID: u16 = 0x101;
        const TTXT_PID: u16 = 0x102;
        const LIPSYNC_90K: i64 = 9_000; // +100 ms trim to prove routing

        let handle = MasterClockHandle::new(
            Arc::new(WallclockMaster::new()),
            MasterClockKind::Wallclock,
        );
        handle.set_lipsync_offset_90k(LIPSYNC_90K);
        let mut r = TsPtsRewriter::new(Arc::new(AvSyncPacer::new(handle))).without_start_marks();

        let ac3_descs: &[u8] = &[0x0A, 0x04, b'e', b'n', b'g', 0x00, 0x6A, 0x01, 0x44];
        let ttxt_descs: &[u8] = &[0x56, 0x05, b'e', b'n', b'g', 0x10, 0x01];
        let psi = build_psi_with_es(&[
            (0x1B, VIDEO_PID, &[]),
            (0x06, AC3_PID, ac3_descs),
            (0x06, TTXT_PID, ttxt_descs),
        ]);
        let mut buf = Vec::new();
        r.process(&psi, &mut buf);

        // Establish the anchor with a PCR on the PCR PID.
        let src_pcr: u64 = 27_000_000; // 1 s in 27 MHz
        let mut pcr_out = Vec::new();
        r.process(&build_pcr_packet(VIDEO_PID, src_pcr), &mut pcr_out);
        let out_pcr = extract_pcr(&pcr_out[..TS_PACKET_SIZE]).unwrap();

        // One PES on each ES PID, all at the same source PTS.
        let src_pts: u64 = src_pcr / 300 + 7_200; // PCR + 80 ms pre-roll
        let mut outs = Vec::new();
        for pid in [VIDEO_PID, AC3_PID, TTXT_PID] {
            let mut out = Vec::new();
            r.process(&build_pes_packet_pts_only(pid, src_pts), &mut out);
            outs.push(extract_pes_pts(&out[..TS_PACKET_SIZE]).expect("PES PTS present"));
        }
        let (video_pts, ac3_pts, ttxt_pts) = (outs[0], outs[1], outs[2]);

        // All three must be re-anchored: source value never survives
        // (the wallclock anchor is far from the 1 s source timeline).
        for (label, v) in [("video", video_pts), ("ac3", ac3_pts), ("ttxt", ttxt_pts)] {
            assert_ne!(v, src_pts, "{label} PES PTS must be rewritten");
        }

        // Video + teletext re-anchor with PCR coherence: out_pts −
        // out_pcr == src_pts − src_pcr (±1 tick of 90 kHz flooring).
        let expected_no_lipsync =
            (out_pcr / 300 + (src_pts - src_pcr / 300)) as i64;
        for (label, v) in [("video", video_pts), ("ttxt", ttxt_pts)] {
            let err = (v as i64 - expected_no_lipsync).abs();
            assert!(
                err <= 1,
                "{label} PES PTS must track the regenerated PCR \
                 (got {v}, expected ≈{expected_no_lipsync})"
            );
        }

        // The AC-3-in-0x06 PID is AUDIO: same anchor plus lipsync trim.
        let err = (ac3_pts as i64 - (expected_no_lipsync + LIPSYNC_90K)).abs();
        assert!(
            err <= 1,
            "AC-3-in-0x06 must be classified audio and receive the \
             lipsync trim (got {ac3_pts}, expected ≈{})",
            expected_no_lipsync + LIPSYNC_90K
        );
    }

    /// A bare 0x06 ES with no recognisable descriptors (KLV metadata,
    /// proprietary data) is still PES — its PTS must be re-anchored
    /// (no lipsync), never left in the source timebase.
    #[test]
    fn bare_0x06_pes_is_reanchored_without_lipsync() {
        const VIDEO_PID: u16 = 0x100;
        const KLV_PID: u16 = 0x103;

        let mut r = TsPtsRewriter::new(make_wallclock_pacer()).without_start_marks();
        let psi = build_psi_with_es(&[(0x1B, VIDEO_PID, &[]), (0x06, KLV_PID, &[])]);
        let mut buf = Vec::new();
        r.process(&psi, &mut buf);

        let src_pcr: u64 = 27_000_000;
        let mut pcr_out = Vec::new();
        r.process(&build_pcr_packet(VIDEO_PID, src_pcr), &mut pcr_out);
        let out_pcr = extract_pcr(&pcr_out[..TS_PACKET_SIZE]).unwrap();

        let src_pts: u64 = src_pcr / 300 + 7_200;
        let mut out = Vec::new();
        r.process(&build_pes_packet_pts_only(KLV_PID, src_pts), &mut out);
        let klv_pts = extract_pes_pts(&out[..TS_PACKET_SIZE]).expect("PES PTS present");

        assert_ne!(klv_pts, src_pts, "bare 0x06 PES PTS must be rewritten");
        let expected = (out_pcr / 300 + (src_pts - src_pcr / 300)) as i64;
        assert!(
            (klv_pts as i64 - expected).abs() <= 1,
            "bare 0x06 PES must track the regenerated PCR"
        );
    }

    /// Section-carrying stream types (0x05 private sections / AIT) are
    /// never PES-rewritten even if a packet on that PID happens to
    /// parse as PES — the role gate excludes them entirely.
    #[test]
    fn section_stream_types_never_pes_rewritten() {
        const VIDEO_PID: u16 = 0x100;
        const AIT_PID: u16 = 0x104;

        let mut r = TsPtsRewriter::new(make_wallclock_pacer()).without_start_marks();
        let psi = build_psi_with_es(&[(0x1B, VIDEO_PID, &[]), (0x05, AIT_PID, &[])]);
        let mut buf = Vec::new();
        r.process(&psi, &mut buf);

        let mut pcr_out = Vec::new();
        r.process(&build_pcr_packet(VIDEO_PID, 27_000_000), &mut pcr_out);

        // Contrived: a PES-shaped packet on the sections PID. The role
        // gate (Sections) must pass it through byte-identical.
        let pes = build_pes_packet_pts_only(AIT_PID, 123_456);
        let mut out = Vec::new();
        r.process(&pes, &mut out);
        assert_eq!(
            &out[..TS_PACKET_SIZE],
            &pes[..],
            "sections PID must pass through unchanged"
        );
    }
}
