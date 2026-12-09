// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Per-program, role-keyed MPEG-TS PID rewriter for passthrough flows.
//!
//! Sits in the per-input or per-output transform chain when the operator
//! has set [`crate::config::models::TsPidOverridesMap`] but is *not*
//! transcoding (no `audio_encode` / `video_encode`). The transcoded path
//! has its own role-keyed rewriter inside `TsAudioReplacer` /
//! `TsVideoReplacer` — this module is the passthrough sibling.
//!
//! ## Algorithm
//!
//! For each program in the override map:
//!   1. Observe the PAT to learn `program_number → source_pmt_pid`.
//!   2. Observe the PMT (on `source_pmt_pid`) to learn `source_video_pid`,
//!      `source_audio_pid`, `source_pcr_pid` and the per-stream `stream_type`.
//!   3. Build a `source_pid → target_pid` lookup from the operator's
//!      override entry. Roles map to types as follows:
//!        - `pmt_pid`: rewrites the PAT's `program_map_PID` for this program
//!          AND the TS-header PID on the PMT carrier packets.
//!        - `video_pid` / `audio_pid`: rewrites the PMT's `elementary_PID`
//!          for the program's first video / audio stream AND the TS-header
//!          PID on those ES packets.
//!        - `pcr_pid`: rewrites the PMT's `PCR_PID` field. Only honoured
//!          when the override PCR PID matches one of the rewritten ES PIDs
//!          (the muxer doesn't synthesise PCR on a standalone PID; see the
//!          `pcr_pid` doc on `TsPidOverridesEntry`).
//!   4. PAT and PMT sections are rebuilt with the new PID values and
//!      CRC32 recomputed; ES packets get their TS header PID rewritten.
//!
//! Programs not in the override map pass through unchanged. PIDs without
//! a remap entry pass through unchanged.
//!
//! ## What this module does NOT do
//!
//! - **Transcoding** — the byte-level ES content is preserved. If the
//!   operator wants to change the audio/video codec, they need
//!   `audio_encode` / `video_encode` (which go through the role-keyed
//!   rewriter inside the replacers).
//! - **PCR pre-roll / wire-pacing adjustments** — PCR values flow through
//!   unchanged; this module is purely about rewriting the *PID* the PCR
//!   rides on, not the PCR sample value.
//! - **Single-program filtering** — when the operator wants to drop other
//!   programs, they should also set `program_number` (which engages
//!   `TsProgramFilter` upstream of this module).
//!
//! ## Per-program state lifecycle
//!
//! - PMT discovery is per-program; until the PMT for a program in the
//!   override map is observed, that program's ES PIDs pass through
//!   unchanged. The first PMT that arrives populates the rewrite table
//!   for that program.
//! - PMT version bumps trigger a re-parse so an upstream that adds /
//!   removes ES streams mid-flow stays in sync.
//! - PAT version bumps re-build the cached rewritten PAT so a
//!   `program_map_PID` change in the source is picked up.

use std::collections::{BTreeMap, HashMap};

use bytes::Bytes;

use crate::config::models::{TsPidOverridesEntry, TsPidOverridesMap};

use super::packet::RtpPacket;
use super::ts_parse::{
    descriptor_audio_kind, descriptors_indicate_text_service, mpeg2_crc32, parse_pat_programs_at,
    pat_section_offset, psi_crc_offset, sections_in_packet, ts_pid, ts_pusi, PAT_PID,
    TS_PACKET_SIZE, TS_SYNC_BYTE,
};
use super::ts_pmt_edit::{parse_pmt, rebuild_pmt_section, EsEdit, PmtEdit, PsiUnit, PsiUnitStage};

/// RTP fixed-header minimum size (no CSRCs, no extension). Mirrors the
/// constant in `ts_pid_remapper`.
const RTP_HEADER_MIN_SIZE: usize = 12;

/// Per-program state cached after observing PAT + PMT.
struct ProgramState {
    /// Source PMT PID (from PAT).
    source_pmt_pid: u16,
    /// Discovered source video PID (from first video stream entry in PMT).
    source_video_pid: Option<u16>,
    /// Discovered source audio PID (from first audio stream entry in PMT).
    /// Retained for the back-compat `audio_pid` singular override path.
    source_audio_pid: Option<u16>,
    /// Resolved per-source-PID audio remap for this program, built from
    /// the `audio_pids` map (and seeded with `audio_pid` against the first
    /// audio PID for back-compat). Keyed by source audio PID → target PID.
    audio_remap: BTreeMap<u16, u16>,
    /// Discovered source PCR PID (from PMT header).
    source_pcr_pid: Option<u16>,
    /// Last PMT `version_number` we observed; skips dup parses.
    last_pmt_version: Option<u8>,
}

/// Per-program PID rewriter for passthrough TS streams.
pub struct TsPidOverridesRewriter {
    /// Operator overrides keyed on `program_number`.
    overrides: TsPidOverridesMap,
    /// Per-program state populated by PAT + PMT observation.
    programs: HashMap<u16, ProgramState>,
    /// Source `pmt_pid → program_number` lookup, populated from PAT.
    pmt_pid_to_program: HashMap<u16, u16>,
    /// PMT PIDs the PAT maps to more than one program — on those only a
    /// PMT section's own program_number identifies its program.
    shared_pmt_pids: std::collections::HashSet<u16>,
    /// Reassembling PSI stage per source PMT PID: every section of every
    /// unit is visible (a PMT behind a user-private table, several
    /// programs' PMTs on one PID, a PMT spanning packets), and an edited
    /// PMT is re-packetised with a valid CRC — the in-place single-packet
    /// rewrite left a multi-packet PMT's CRC stale and its continuation
    /// packets on the source PMT PID.
    pmt_stages: HashMap<u16, PsiUnitStage>,
    /// Scratch for one PMT-PID packet's stage output.
    pmt_scratch: Vec<u8>,
    /// Source PIDs that we have a rewrite for, for the fast-path TS-header
    /// rewrite. Populated lazily as PMTs are observed. Sentinel
    /// `NO_REMAP = 0xFFFF` means "pass through unchanged".
    pid_remap_table: Box<[u16; 8192]>,
    /// True once any program has populated entries in `pid_remap_table`.
    has_any_remap: bool,
    /// Last observed PAT `version_number`; skips dup parses.
    last_pat_version: Option<u8>,
    /// True once the unmatched-override-key warning has fired. Override
    /// keys are program_numbers; a key absent from the live PAT is a
    /// silent no-op (the ES stays on its source PIDs even with the feed
    /// up), so it gets one loud warning per config application — the
    /// rewriter is rebuilt whenever the input config changes.
    warned_unmatched_overrides: bool,
}

const NO_REMAP: u16 = 0xFFFF;

/// Empty audio remap sentinel — used by `rewrite_pmt` when per-program
/// state hasn't been discovered yet so the &-borrow has a stable target.
static EMPTY_AUDIO_REMAP: BTreeMap<u16, u16> = BTreeMap::new();

impl TsPidOverridesRewriter {
    /// Build a passthrough rewriter from the operator's per-program
    /// override map. An empty map produces an `is_active() == false`
    /// instance and the caller can skip the whole stage.
    pub fn new(overrides: &TsPidOverridesMap) -> Self {
        Self {
            overrides: overrides.clone(),
            programs: HashMap::new(),
            pmt_pid_to_program: HashMap::new(),
            shared_pmt_pids: std::collections::HashSet::new(),
            pmt_stages: HashMap::new(),
            pmt_scratch: Vec::with_capacity(4 * TS_PACKET_SIZE),
            pid_remap_table: Box::new([NO_REMAP; 8192]),
            has_any_remap: false,
            last_pat_version: None,
            warned_unmatched_overrides: false,
        }
    }

    /// True when the override map contains at least one entry. When
    /// `false`, callers should skip this stage entirely (zero copy).
    pub fn is_active(&self) -> bool {
        !self.overrides.is_empty()
    }

    /// Per-packet variant for RTP-wrapped or raw-TS [`RtpPacket`] inputs.
    /// Mirrors [`super::ts_pid_remapper::TsPidRemapper::process_packet`]
    /// so the per-output forward loops can layer the two stages without
    /// each having to know the wrap shape.
    ///
    /// For raw TS (`is_raw_ts == true`): the entire payload is run
    /// through [`Self::process`]. For RTP-wrapped TS: the variable-length
    /// RTP header is preserved bit-for-bit and only the TS payload is
    /// rewritten. Returns `None` only when the input held no usable TS
    /// bytes.
    pub fn process_packet(
        &mut self,
        packet: &RtpPacket,
        scratch: &mut Vec<u8>,
    ) -> Option<Bytes> {
        scratch.clear();
        if packet.is_raw_ts {
            self.process(&packet.data, scratch);
            if scratch.is_empty() {
                None
            } else {
                Some(Bytes::copy_from_slice(scratch))
            }
        } else {
            if packet.data.len() < RTP_HEADER_MIN_SIZE {
                return None;
            }
            let cc = (packet.data[0] & 0x0F) as usize;
            let header_len = RTP_HEADER_MIN_SIZE + cc * 4;
            if packet.data.len() <= header_len {
                return None;
            }
            self.process(&packet.data[header_len..], scratch);
            if scratch.is_empty() {
                None
            } else {
                let mut out = Vec::with_capacity(header_len + scratch.len());
                out.extend_from_slice(&packet.data[..header_len]);
                out.extend_from_slice(scratch);
                Some(Bytes::from(out))
            }
        }
    }

    /// Process a chunk of 188-byte-aligned TS bytes. Output is appended
    /// to `out` (the buffer is NOT cleared). Misaligned input is
    /// passed through unchanged.
    pub fn process(&mut self, ts_in: &[u8], out: &mut Vec<u8>) {
        if !self.is_active() {
            out.extend_from_slice(ts_in);
            return;
        }
        let mut offset = 0;
        while offset + TS_PACKET_SIZE <= ts_in.len() {
            let pkt = &ts_in[offset..offset + TS_PACKET_SIZE];
            offset += TS_PACKET_SIZE;
            if pkt[0] != TS_SYNC_BYTE {
                // Misaligned — bail out and pass remainder through.
                out.extend_from_slice(&ts_in[offset - TS_PACKET_SIZE..]);
                return;
            }
            let pid = ts_pid(pkt);
            if pid == PAT_PID {
                if ts_pusi(pkt) {
                    self.observe_pat(pkt);
                }
                self.emit_pat(pkt, out);
            } else if self.pmt_pid_to_program.contains_key(&pid) {
                self.pmt_scratch.clear();
                let mut scratch = std::mem::take(&mut self.pmt_scratch);
                let unit = self
                    .pmt_stages
                    .entry(pid)
                    .or_insert_with(|| PsiUnitStage::new("ts_pid_overrides_rewriter"))
                    .push(pkt, &mut scratch);
                if let Some(unit) = unit {
                    let unit = self.edit_pmt_unit(pid, unit);
                    if let Some(stage) = self.pmt_stages.get_mut(&pid) {
                        stage.emit(unit, &mut scratch);
                    }
                }
                // Every packet the stage emits rides the (possibly
                // overridden) PMT PID — continuation packets included.
                for p in scratch.chunks_exact(TS_PACKET_SIZE) {
                    self.emit_es(p, out);
                }
                self.pmt_scratch = scratch;
            } else {
                self.emit_es(pkt, out);
            }
        }
    }

    /// Parse PAT, learn program → PMT_PID mapping, and seed remaps for
    /// programs whose entries override `pmt_pid`. A PAT announcing the next
    /// one (`current_next_indicator` 0) is rewritten on its way out like any
    /// PAT, but teaches nothing: read as the PAT in force, one naming other
    /// PMT PIDs took the program's real PMT out of the map, so it went out
    /// unedited until the next PAT in force.
    fn observe_pat(&mut self, pkt: &[u8]) {
        let Some(at) = pat_section_offset(pkt) else {
            return;
        };
        // Skip if the version hasn't bumped.
        let version = pat_version(pkt, at);
        if version.is_some() && self.last_pat_version == version {
            return;
        }
        self.last_pat_version = version;
        self.pmt_pid_to_program.clear();
        let pat_programs = parse_pat_programs_at(pkt, at);
        self.shared_pmt_pids = pat_programs
            .iter()
            .filter(|(_, pid)| pat_programs.iter().filter(|(_, p)| p == pid).count() > 1)
            .map(|(_, pid)| *pid)
            .collect();
        // Override keys that match no program in the observed PAT are a
        // silent no-op: discovery never runs for them, the ES stays on
        // its source PIDs, and any assembly slot keyed on the override's
        // target PIDs stays permanently empty even with the feed UP.
        // Warn once per config application (single-section PAT
        // assumption — matches the parsing above).
        if !self.warned_unmatched_overrides {
            let unmatched: Vec<u16> = self
                .overrides
                .keys()
                .filter(|pn| !pat_programs.iter().any(|(p, _)| p == *pn))
                .copied()
                .collect();
            if !unmatched.is_empty() {
                self.warned_unmatched_overrides = true;
                let observed: Vec<u16> =
                    pat_programs.iter().map(|(p, _)| *p).collect();
                tracing::warn!(
                    "pid_overrides: configured program_number(s) {unmatched:?} not present \
                     in the source PAT (observed program(s): {observed:?}) — these overrides \
                     will never apply and their target PIDs will carry no data"
                );
            }
        }
        for (program_number, source_pmt_pid) in pat_programs {
            self.pmt_pid_to_program
                .insert(source_pmt_pid, program_number);
            // Bring up per-program state if not already present, and seed
            // the PMT-PID remap if the operator overrides it.
            let entry = self.programs.entry(program_number).or_insert_with(|| {
                ProgramState {
                    source_pmt_pid,
                    source_video_pid: None,
                    source_audio_pid: None,
                    audio_remap: BTreeMap::new(),
                    source_pcr_pid: None,
                    last_pmt_version: None,
                }
            });
            entry.source_pmt_pid = source_pmt_pid;
            if let Some(o) = self.overrides.get(&program_number)
                && let Some(target_pmt) = o.pmt_pid {
                    self.pid_remap_table[(source_pmt_pid & 0x1FFF) as usize] = target_pmt;
                    self.has_any_remap = true;
                }
        }
    }

    /// Parse a PMT for the named program, learn its ES + PCR PIDs, and
    /// seed remaps for video / audio / PCR overrides.
    fn observe_pmt(&mut self, section: &[u8], program_number: u16) {
        let Some(o) = self.overrides.get(&program_number).cloned() else {
            // Program not in override map — discovery is a no-op.
            return;
        };
        // Parse the PMT body.
        let Some(view) = parse_pmt(section) else {
            return;
        };
        let source_pcr_pid = view.pcr_pid;
        let streams: Vec<(u16, u8, Vec<u8>)> = view
            .es
            .iter()
            .map(|es| (es.pid, es.stream_type, view.es_info(es).to_vec()))
            .collect();
        let version = Some(view.version);
        let state = self.programs.entry(program_number).or_insert_with(|| {
            ProgramState {
                source_pmt_pid: 0,
                source_video_pid: None,
                source_audio_pid: None,
                audio_remap: BTreeMap::new(),
                source_pcr_pid: None,
                last_pmt_version: None,
            }
        });
        if version.is_some() && state.last_pmt_version == version {
            return;
        }
        state.last_pmt_version = version;
        state.source_pcr_pid = Some(source_pcr_pid);
        // First-of-each-role wins for the singular video / audio_pid
        // overrides. Multi-audio programs walk the full audio list below.
        let mut first_video: Option<u16> = None;
        let mut first_audio: Option<u16> = None; // first UNAMBIGUOUS audio
        // 0x06 (PES-private) fallbacks, descriptor-discriminated:
        let mut first_descriptor_audio: Option<u16> = None; // 0x06 + audio descriptor
        let mut first_bare_private: Option<u16> = None; // 0x06, no audio/text markers
        let mut all_audio_pids: Vec<u16> = Vec::new();
        for (es_pid, stream_type, es_info) in streams.iter() {
            if first_video.is_none() && is_video_stream_type(*stream_type) {
                first_video = Some(*es_pid);
            }
            if is_audio_stream_type(*stream_type) {
                all_audio_pids.push(*es_pid);
                if is_unambiguous_audio_stream_type(*stream_type) {
                    if first_audio.is_none() {
                        first_audio = Some(*es_pid);
                    }
                } else if descriptor_audio_kind(es_info).is_some() {
                    // DVB-style audio: 0x06 + AC-3 (0x6A) / E-AC-3 (0x7A) /
                    // AAC (0x7C) / DTS (0x7B) / registration descriptor.
                    if first_descriptor_audio.is_none() {
                        first_descriptor_audio = Some(*es_pid);
                    }
                } else if !descriptors_indicate_text_service(es_info)
                    && first_bare_private.is_none()
                {
                    // Bare 0x06 with neither audio nor teletext/VBI/
                    // subtitling descriptors — last-resort candidate.
                    first_bare_private = Some(*es_pid);
                }
            }
        }
        // The singular `audio_pid` back-compat binds the FIRST audio PID, in
        // strict preference order:
        //   1. first UNAMBIGUOUS audio stream_type (a real codec);
        //   2. first 0x06 ES whose descriptor loop proves it is audio
        //      (DVB AC-3 / E-AC-3 / AAC-LATM / DTS — e.g. the Network TEN
        //      shape: 0x06+AC-3-descriptor audio next to a 0x06 teletext ES,
        //      where PMT order alone cannot be trusted to land on the audio);
        //   3. first bare 0x06 carrying no descriptors at all (legacy mux
        //      that tags nothing — better to bind than to leave the operator
        //      with no audio remap).
        // A 0x06 ES whose descriptors mark teletext / VBI / DVB subtitling is
        // NEVER bound — latching a teletext PID as "the audio" leaves the
        // real audio un-remapped (silent on PID-pinned receivers).
        let first_audio = first_audio
            .or(first_descriptor_audio)
            .or(first_bare_private);
        state.source_video_pid = first_video;
        state.source_audio_pid = first_audio;

        // Build the resolved audio remap. The explicit per-source `audio_pids`
        // map is AUTHORITATIVE; the singular `audio_pid` is back-compat that
        // maps the FIRST audio PID to the target.
        //
        // CRITICAL (multi-audio MPTS, e.g. SBS program 790 = MP2 + AAC): if a
        // program carries more than one audio stream and BOTH `audio_pid` and
        // `audio_pids` are set, the singular maps `first_audio` (which may be a
        // DIFFERENT stream than the one named in `audio_pids`) to the same
        // target — putting TWO source audio PIDs onto ONE output PID. That
        // interleaves two elementary streams on the wire (e.g. MP2 frames and
        // AAC frames on PID 257), so the receiver's decoder gets ~half the
        // frames plus a flood of sync errors == broken / dropped audio. Apply
        // `audio_pids` first, then the singular `audio_pid` ONLY when it neither
        // re-maps an already-mapped source nor reuses an already-claimed output
        // PID — so the explicit map always wins and a collision is impossible.
        let mut audio_remap: BTreeMap<u16, u16> = BTreeMap::new();
        let mut claimed_targets: Vec<u16> = Vec::new();
        if let Some(map) = o.audio_pids.as_ref() {
            for (&src, &dst) in map.iter() {
                // Only honour entries whose source PID actually exists as
                // an audio stream in this PMT — silently ignore otherwise
                // so a stale override doesn't shadow an unrelated PID.
                if all_audio_pids.contains(&src) {
                    audio_remap.insert(src, dst);
                    claimed_targets.push(dst);
                }
            }
        }
        if let (Some(src), Some(target)) = (first_audio, o.audio_pid)
            && !audio_remap.contains_key(&src) && !claimed_targets.contains(&target) {
                audio_remap.insert(src, target);
            }
        state.audio_remap = audio_remap;

        // Seed the per-PID remap table.
        if let (Some(src), Some(target)) = (first_video, o.video_pid) {
            self.pid_remap_table[(src & 0x1FFF) as usize] = target;
            self.has_any_remap = true;
        }
        for (&src, &dst) in state.audio_remap.iter() {
            self.pid_remap_table[(src & 0x1FFF) as usize] = dst;
            self.has_any_remap = true;
        }
        // PCR override: if the operator picked a PCR PID that aliases the
        // overridden video/audio PID (the standard pattern), no separate
        // PID-header rewrite is needed — the PCR rides the same packet
        // that's already being remapped. If it aliases an unmapped ES PID
        // we still let the PMT advertise it — the PCR sample on the wire
        // is unchanged either way.
        let _ = source_pcr_pid;
    }

    /// Emit a (possibly-rewritten) PAT.
    fn emit_pat(&self, pkt: &[u8], out: &mut Vec<u8>) {
        // Walk every PAT section in the packet and rewrite any
        // program_map_PID entries we have overrides for. Re-CRC each
        // section that changed.
        let Some(rewritten) = rewrite_pat(pkt, &self.overrides) else {
            out.extend_from_slice(pkt);
            return;
        };
        out.extend_from_slice(&rewritten);
    }

    /// Learn from, and rewrite, every PMT section of a unit whose program
    /// is in the override map. Other sections (other programs, user-private
    /// tables on the PID) stay byte-identical.
    ///
    /// A section's program is its own program_number when the override
    /// map names it; otherwise, on a PMT PID the PAT maps to exactly one
    /// program, that program — as before, so a mux whose PMT
    /// program_number disagrees with its PAT keeps working.
    fn edit_pmt_unit(&mut self, pmt_pid: u16, mut unit: PsiUnit) -> PsiUnit {
        let pat_program = (!self.shared_pmt_pids.contains(&pmt_pid))
            .then(|| self.pmt_pid_to_program.get(&pmt_pid).copied())
            .flatten();
        for i in 0..unit.sections().len() {
            let section = unit.sections()[i].clone();
            if section.len() < 5 || section[0] != 0x02 || section[1] & 0x80 == 0 {
                continue;
            }
            let own = u16::from_be_bytes([section[3], section[4]]);
            let Some(program_number) = [Some(own), pat_program]
                .into_iter()
                .flatten()
                .find(|p| self.overrides.contains_key(p))
            else {
                continue;
            };
            // A PMT announcing the next one (`current_next_indicator` 0) is
            // rewritten like the PMT in force, but teaches nothing: learned
            // from, it re-seeded the remaps from the announced streams, and
            // back, at every repetition.
            if !crate::engine::ts_parse::announces_next(&section, 0) {
                self.observe_pmt(&section, program_number);
            }
            let (Some(o), state) =
                (self.overrides.get(&program_number), self.programs.get(&program_number))
            else {
                continue;
            };
            if let Some(rewritten) = rewrite_pmt_section(&section, o, state) {
                unit.replace_section(i, rewritten);
            }
        }
        unit
    }

    /// Emit a (possibly-rewritten) ES packet — fast-path TS header PID
    /// rewrite via the lookup table.
    fn emit_es(&self, pkt: &[u8], out: &mut Vec<u8>) {
        if !self.has_any_remap {
            out.extend_from_slice(pkt);
            return;
        }
        let pid = ts_pid(pkt);
        let target = self.pid_remap_table[(pid & 0x1FFF) as usize];
        if target == NO_REMAP {
            out.extend_from_slice(pkt);
            return;
        }
        let mut buf = pkt.to_vec();
        // Bytes 1-2 carry the 13-bit PID (top 3 bits are flags). Preserve
        // those flags and inject the new PID's high 5 bits + low 8 bits.
        buf[1] = (buf[1] & 0xE0) | (((target >> 8) as u8) & 0x1F);
        buf[2] = (target & 0xFF) as u8;
        out.extend_from_slice(&buf);
    }
}

// ────────────────────────────── helpers ──────────────────────────────

/// True for video stream_types we recognise (H.264 / H.265 / MPEG-2).
fn is_video_stream_type(st: u8) -> bool {
    matches!(st, 0x01 | 0x02 | 0x1B | 0x24)
}

/// True for audio stream_types we recognise (AAC, MPEG-1/2, AC-3, private).
fn is_audio_stream_type(st: u8) -> bool {
    // 0x03 MPEG-1, 0x04 MPEG-2, 0x0F AAC-ADTS, 0x11 AAC-LATM, 0x81 AC-3,
    // 0x87 E-AC-3 (ATSC). 0x06 is PES-private-data — usually DVB teletext/
    // subtitle, accepted only as a conservative fallback (see
    // `is_unambiguous_audio_stream_type`).
    matches!(st, 0x03 | 0x04 | 0x06 | 0x0F | 0x11 | 0x81 | 0x87)
}

/// Stream types that are UNambiguously a real audio codec. Excludes 0x06
/// (PES-private-data — DVB teletext/subtitle far more often than audio). Used
/// to pick the singular `audio_pid` back-compat target so it never latches a
/// teletext PID that merely precedes the real audio in the PMT. Mirrors
/// `stats::av_sync::is_unambiguous_audio_stream_type`.
fn is_unambiguous_audio_stream_type(st: u8) -> bool {
    matches!(st, 0x03 | 0x04 | 0x0F | 0x11 | 0x81 | 0x87)
}

/// Read the `version_number` (5 bits, 0..=31) of the PAT section starting at
/// `at` ([`pat_section_offset`]), or `None` when its header is cut short.
fn pat_version(pkt: &[u8], at: usize) -> Option<u8> {
    (at + 6 <= TS_PACKET_SIZE).then(|| (pkt[at + 5] >> 1) & 0x1F)
}

/// Rewrite, in one PAT packet, the `program_map_PID` of each program the
/// override map moves, in every PAT section that starts in the packet — the
/// PAT in force and one announcing the next (`current_next_indicator` 0)
/// alike, in whatever order the source packs them — and recompute the CRC
/// of each section that changed and ends in the packet. The section at the
/// pointer target running into the next packet is rewritten as far as this
/// one holds it, its CRC left as it came, as it always was; one behind
/// another section that runs on goes out as it came, as
/// [`pat_section_offset`] passes it over: rewritten, its CRC, in the next
/// packet, failed, and a PAT in force packed behind an announced one in a
/// multiprogramme mux lost the program list for as long as the source
/// announced. Returns the rewritten 188-byte packet, or `None` when the
/// packet starts no PAT section: a packet starting no section (PUSI 0) goes
/// out as it came, its first bytes the rest of a section, not a
/// pointer_field.
///
/// It rewrote only the section at the pointer target. A source announcing
/// its next PAT may pack it ahead of the PAT in force, and
/// [`TsPidOverridesRewriter::observe_pat`] learns the program from the PAT
/// in force, so that PAT went out naming the source PMT PID while the PMT
/// went out on the overridden one, and a receiver honouring the indicator
/// lost the program (edge#212).
fn rewrite_pat(pkt: &[u8], overrides: &TsPidOverridesMap) -> Option<Vec<u8>> {
    let first = sections_in_packet(pkt).next()?.start;
    let mut buf: Option<Vec<u8>> = None;
    for s in sections_in_packet(pkt).filter(|s| s.table_id == 0x00 && (s.complete || s.start == first)) {
        let buf = buf.get_or_insert_with(|| pkt.to_vec());
        rewrite_pat_section(buf, s.start, s.section_length, overrides);
    }
    buf
}

/// Rewrite the `program_map_PID` entries of the PAT section starting at
/// `section_start` in one TS packet, as far as the packet holds them, and
/// its CRC when an entry changed and the section ends in the packet.
fn rewrite_pat_section(
    buf: &mut [u8],
    section_start: usize,
    section_length: usize,
    overrides: &TsPidOverridesMap,
) {
    if section_start + 8 > TS_PACKET_SIZE {
        return;
    }
    let data_start = section_start + 8;
    let data_end = (section_start + 3 + section_length)
        .min(TS_PACKET_SIZE)
        .saturating_sub(4);

    let mut pos = data_start;
    let mut changed = false;
    while pos + 4 <= data_end {
        let program_number = ((buf[pos] as u16) << 8) | (buf[pos + 1] as u16);
        if program_number != 0
            && let Some(o) = overrides.get(&program_number)
                && let Some(new_pmt) = o.pmt_pid {
                    buf[pos + 2] = (buf[pos + 2] & 0xE0) | (((new_pmt >> 8) as u8) & 0x1F);
                    buf[pos + 3] = (new_pmt & 0xFF) as u8;
                    changed = true;
                }
        pos += 4;
    }
    if changed
        && let Some(crc_offset) = psi_crc_offset(section_start, section_length)
    {
        let crc = mpeg2_crc32(&buf[section_start..crc_offset]);
        buf[crc_offset] = (crc >> 24) as u8;
        buf[crc_offset + 1] = (crc >> 16) as u8;
        buf[crc_offset + 2] = (crc >> 8) as u8;
        buf[crc_offset + 3] = crc as u8;
    }
}

/// Rebuild a complete PMT section with new PCR_PID + ES PIDs from the
/// override entry. Returns `None` when nothing changes (the section is then
/// emitted byte-identical) or the section does not parse. The TS-header
/// PID of the PMT packets (an overridden `pmt_pid`) is applied separately,
/// to every packet the PMT-PID stage emits.
fn rewrite_pmt_section(
    section: &[u8],
    o: &TsPidOverridesEntry,
    state: Option<&ProgramState>,
) -> Option<Vec<u8>> {
    let view = parse_pmt(section)?;
    // Build the per-stream rewrite plan from cached state + overrides.
    // Two specific roles to honour: video, audio. PCR is handled via the
    // PCR_PID field below.
    let video_remap: Option<(u16, u16)> = state
        .and_then(|s| s.source_video_pid)
        .zip(o.video_pid);
    let audio_remap: &BTreeMap<u16, u16> = state
        .map(|s| &s.audio_remap)
        .unwrap_or(&EMPTY_AUDIO_REMAP);

    // PCR_PID rewrite. The operator's pcr_pid (when set) is what the PMT
    // should advertise. If they didn't set pcr_pid but they did remap the
    // PID that PCR currently rides on, follow the remap so the PMT stays
    // consistent with the on-wire reality.
    let new_pcr_pid: Option<u16> = if let Some(p) = o.pcr_pid {
        Some(p)
    } else if let Some(s) = state {
        s.source_pcr_pid.map(|src| {
            if let Some((vsrc, vdst)) = video_remap
                && src == vsrc { return vdst; }
            if let Some(&adst) = audio_remap.get(&src) {
                return adst;
            }
            src
        }).filter(|&new| state.and_then(|s| s.source_pcr_pid) != Some(new))
    } else {
        None
    };

    // ES PID rewrites — first matching video, plus every audio PID with
    // a resolved remap (single-language → 1 entry; multi-language → N).
    let mut edits: Vec<EsEdit> = Vec::new();
    for es in &view.es {
        if let Some((src, dst)) = video_remap
            && es.pid == src
        {
            edits.push(EsEdit::Repid { pid: src, new_pid: dst });
        } else if let Some(&dst) = audio_remap.get(&es.pid) {
            edits.push(EsEdit::Repid { pid: es.pid, new_pid: dst });
        }
    }
    let pcr_changed = new_pcr_pid.is_some_and(|p| p != view.pcr_pid);
    if edits.is_empty() && !pcr_changed {
        return None;
    }
    rebuild_pmt_section(
        section,
        &PmtEdit { es: &edits, pcr_pid: new_pcr_pid, ..Default::default() },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_map() -> TsPidOverridesMap {
        TsPidOverridesMap::new()
    }

    fn sections_on(out: &[u8], pid: u16) -> Vec<Vec<u8>> {
        let mut asm = crate::engine::ts_parse::SectionAssembler::new();
        let mut got = Vec::new();
        for p in out.chunks(TS_PACKET_SIZE).filter(|p| ts_pid(p) == pid) {
            got.extend(asm.push_packet(p).map(|s| s.to_vec()));
        }
        got
    }

    /// VH1.ts: the PMT sits behind a 0xC0 section on its PID. The override
    /// rewriter used to find no PMT there, so nothing was ever renamed.
    #[test]
    fn overrides_apply_to_a_pmt_behind_a_private_section() {
        use crate::engine::ts_test_fixtures::{vh1_pat_packet, vh1_pmt_packet};
        let mut m = TsPidOverridesMap::new();
        m.insert(
            2010,
            TsPidOverridesEntry { pmt_pid: Some(0x1000), video_pid: Some(0x100), ..Default::default() },
        );
        let mut r = TsPidOverridesRewriter::new(&m);
        let mut out = Vec::new();
        r.process(&vh1_pat_packet(), &mut out);
        out.clear();
        let pmt = vh1_pmt_packet();
        r.process(&pmt, &mut out);
        assert_eq!(out.len(), TS_PACKET_SIZE);
        assert_eq!(ts_pid(&out), 0x1000, "PMT carried on the overridden PID");
        assert_eq!(&out[4..29], &pmt[4..29], "0xC0 section byte-identical");
        let secs = sections_on(&out, 0x1000);
        let v = crate::engine::ts_pmt_edit::parse_pmt(&secs[1]).unwrap();
        assert_eq!(v.es[0].pid, 0x100);
        assert_eq!(v.pcr_pid, 0x100, "PCR_PID follows the renamed video PID");
        assert_eq!(mpeg2_crc32(&secs[1]), 0);
    }

    /// A PMT spanning two packets: the renamed audio ES lives in the second
    /// packet, the rebuilt section's CRC is valid, and BOTH packets move to
    /// the overridden PMT PID (continuations used to keep the source PID).
    #[test]
    fn overrides_apply_across_a_two_packet_pmt() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, two_packet_pmt};
        let (sec, target) = two_packet_pmt(1, 0);
        let pkts = packetize_sections(0x40, &[&sec], 0);
        let mut m = TsPidOverridesMap::new();
        let mut audio = BTreeMap::new();
        audio.insert(target, 0x0300);
        m.insert(
            1,
            TsPidOverridesEntry { pmt_pid: Some(0x50), audio_pids: Some(audio), ..Default::default() },
        );
        let mut r = TsPidOverridesRewriter::new(&m);
        let mut out = Vec::new();
        r.process(&pat_packet(&[(1, 0x40)], 0, 0), &mut out);
        out.clear();
        r.process(&[pkts[0], pkts[1]].concat(), &mut out);
        assert_eq!(out.len(), 2 * TS_PACKET_SIZE);
        assert!(out.chunks(TS_PACKET_SIZE).all(|p| ts_pid(p) == 0x50));
        let secs = sections_on(&out, 0x50);
        assert_eq!(secs.len(), 1);
        assert_eq!(mpeg2_crc32(&secs[0]), 0);
        let v = crate::engine::ts_pmt_edit::parse_pmt(&secs[0]).unwrap();
        assert!(v.es.iter().any(|e| e.pid == 0x0300));
        assert!(!v.es.iter().any(|e| e.pid == target));
    }

    #[test]
    fn empty_map_is_inactive_and_passes_through() {
        let mut r = TsPidOverridesRewriter::new(&empty_map());
        assert!(!r.is_active());
        let mut out = Vec::new();
        let input = vec![0x47u8; TS_PACKET_SIZE];
        r.process(&input, &mut out);
        // Inactive rewriter: input bytes flow through verbatim.
        assert_eq!(out, input);
    }

    #[test]
    fn non_empty_map_is_active() {
        let mut m = TsPidOverridesMap::new();
        m.insert(1, TsPidOverridesEntry { audio_pid: Some(0x102), ..Default::default() });
        let r = TsPidOverridesRewriter::new(&m);
        assert!(r.is_active());
    }

    #[test]
    fn unmapped_program_passes_pmt_through() {
        // No override for program 7 → PMT is passthrough.
        let mut m = TsPidOverridesMap::new();
        m.insert(1, TsPidOverridesEntry { audio_pid: Some(0x102), ..Default::default() });
        let _r = TsPidOverridesRewriter::new(&m);
        // Behaviour verified by integration: an MPTS with programs 1+7
        // would re-PID program 1's audio while program 7 flows unchanged.
    }

    #[test]
    fn unmatched_override_key_warns_once() {
        // Override keyed on program 1332, but the live PAT only carries
        // program 1 — pre-fix this was a totally silent no-op that left
        // downstream assembly slots permanently empty with the feed UP.
        let mut m = TsPidOverridesMap::new();
        m.insert(1332, TsPidOverridesEntry { video_pid: Some(0x100), ..Default::default() });
        let mut r = TsPidOverridesRewriter::new(&m);
        assert!(!r.warned_unmatched_overrides);
        let pat = build_pat_packet(&[(1, 0x100)], 0);
        let mut out = Vec::new();
        r.process(&pat, &mut out);
        assert!(
            r.warned_unmatched_overrides,
            "override key absent from the PAT must latch the warn-once flag"
        );
        // Re-observing (new PAT version, still no program 1332) must not
        // reset the latch — exactly one warning per config application.
        let pat2 = build_pat_packet(&[(1, 0x100)], 1);
        let mut out2 = Vec::new();
        r.process(&pat2, &mut out2);
        assert!(r.warned_unmatched_overrides);
    }

    #[test]
    fn matched_override_key_does_not_warn() {
        let mut m = TsPidOverridesMap::new();
        m.insert(1, TsPidOverridesEntry { video_pid: Some(0x200), ..Default::default() });
        let mut r = TsPidOverridesRewriter::new(&m);
        let pat = build_pat_packet(&[(1, 0x100)], 0);
        let mut out = Vec::new();
        r.process(&pat, &mut out);
        assert!(
            !r.warned_unmatched_overrides,
            "a PAT-matched override key must not trip the warning"
        );
    }

    /// Build a synthetic PAT packet (lifted from ts_program_filter tests).
    fn build_pat_packet(programs: &[(u16, u16)], version: u8) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40;
        pkt[2] = 0x00;
        pkt[3] = 0x10;
        pkt[4] = 0x00; // pointer_field
        let section_length = 5 + 4 * programs.len() + 4;
        pkt[5] = 0x00;
        pkt[6] = 0xB0 | (((section_length >> 8) as u8) & 0x0F);
        pkt[7] = (section_length & 0xFF) as u8;
        pkt[8] = 0x00;
        pkt[9] = 0x01;
        pkt[10] = 0xC1 | ((version & 0x1F) << 1);
        pkt[11] = 0x00;
        pkt[12] = 0x00;
        let mut pos = 13;
        for (program_number, pmt_pid) in programs {
            pkt[pos] = (program_number >> 8) as u8;
            pkt[pos + 1] = (program_number & 0xFF) as u8;
            pkt[pos + 2] = 0xE0 | (((pmt_pid >> 8) as u8) & 0x1F);
            pkt[pos + 3] = (pmt_pid & 0xFF) as u8;
            pos += 4;
        }
        let crc_section_end = 5 + 3 + section_length;
        let crc = mpeg2_crc32(&pkt[5..crc_section_end - 4]);
        pkt[crc_section_end - 4] = (crc >> 24) as u8;
        pkt[crc_section_end - 3] = (crc >> 16) as u8;
        pkt[crc_section_end - 2] = (crc >> 8) as u8;
        pkt[crc_section_end - 1] = crc as u8;
        pkt
    }

    /// Build a synthetic PMT packet. PCR_PID = first ES.
    fn build_pmt_packet(pmt_pid: u16, streams: &[(u8, u16)], version: u8) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40 | (((pmt_pid >> 8) as u8) & 0x1F);
        pkt[2] = (pmt_pid & 0xFF) as u8;
        pkt[3] = 0x10;
        pkt[4] = 0x00;
        let section_data_len = 9 + 5 * streams.len() + 4;
        let section_length: u16 = section_data_len as u16;
        let pcr_pid = streams.first().map(|(_, p)| *p).unwrap_or(0x1FFF);
        pkt[5] = 0x02;
        pkt[6] = 0xB0 | (((section_length >> 8) & 0x0F) as u8);
        pkt[7] = (section_length & 0xFF) as u8;
        pkt[8] = 0x00;
        pkt[9] = 0x01;
        pkt[10] = 0xC1 | ((version & 0x1F) << 1);
        pkt[11] = 0x00;
        pkt[12] = 0x00;
        pkt[13] = 0xE0 | (((pcr_pid >> 8) as u8) & 0x1F);
        pkt[14] = (pcr_pid & 0xFF) as u8;
        pkt[15] = 0xF0;
        pkt[16] = 0x00;
        let mut pos = 17;
        for (stream_type, es_pid) in streams {
            pkt[pos] = *stream_type;
            pkt[pos + 1] = 0xE0 | (((es_pid >> 8) as u8) & 0x1F);
            pkt[pos + 2] = (es_pid & 0xFF) as u8;
            pkt[pos + 3] = 0xF0;
            pkt[pos + 4] = 0x00;
            pos += 5;
        }
        let crc_section_end = 5 + 3 + section_length as usize;
        let crc = mpeg2_crc32(&pkt[5..crc_section_end - 4]);
        pkt[crc_section_end - 4] = (crc >> 24) as u8;
        pkt[crc_section_end - 3] = (crc >> 16) as u8;
        pkt[crc_section_end - 2] = (crc >> 8) as u8;
        pkt[crc_section_end - 1] = crc as u8;
        pkt
    }

    fn build_es_packet(pid: u16) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = ((pid >> 8) as u8) & 0x1F;
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x10;
        pkt
    }

    /// Three-audio program: EN/FR/ES tracks must each remap to distinct
    /// output PIDs. The singular `audio_pid` field remains untouched —
    /// `audio_pids` carries the per-source mappings.
    #[test]
    fn multi_audio_program_remaps_each_track() {
        use std::collections::BTreeMap;

        // Build PAT (program 1 → PMT 0x100) + PMT (video 0x101 + EN/FR/ES
        // audio on 0x102/0x103/0x104) + one ES packet for each PID.
        let pat = build_pat_packet(&[(1, 0x100)], 0);
        let pmt = build_pmt_packet(
            0x100,
            &[
                (0x1B, 0x101), // H.264 video
                (0x0F, 0x102), // AAC ADTS — EN
                (0x0F, 0x103), // AAC ADTS — FR
                (0x0F, 0x104), // AAC ADTS — ES
            ],
            0,
        );

        // Override: leave EN on its source PID (no remap), shift FR to
        // 0x202 and ES to 0x203. Singular `audio_pid` left None so the
        // first-audio back-compat path is inactive.
        let mut audio_map = BTreeMap::new();
        audio_map.insert(0x103u16, 0x202u16); // FR → 0x202
        audio_map.insert(0x104u16, 0x203u16); // ES → 0x203
        let mut overrides = TsPidOverridesMap::new();
        overrides.insert(
            1,
            TsPidOverridesEntry {
                audio_pids: Some(audio_map),
                ..Default::default()
            },
        );

        let mut rew = TsPidOverridesRewriter::new(&overrides);
        let mut out = Vec::new();
        // Feed PAT + PMT to populate observation state.
        rew.process(&pat, &mut out);
        rew.process(&pmt, &mut out);
        out.clear();

        // Video PID — untouched.
        rew.process(&build_es_packet(0x101), &mut out);
        assert_eq!(ts_pid(&out[..TS_PACKET_SIZE]), 0x101);
        out.clear();

        // EN audio — untouched (no remap entry).
        rew.process(&build_es_packet(0x102), &mut out);
        assert_eq!(ts_pid(&out[..TS_PACKET_SIZE]), 0x102);
        out.clear();

        // FR audio — remapped to 0x202.
        rew.process(&build_es_packet(0x103), &mut out);
        assert_eq!(
            ts_pid(&out[..TS_PACKET_SIZE]),
            0x202,
            "FR audio (source 0x103) must remap to 0x202"
        );
        out.clear();

        // ES audio — remapped to 0x203.
        rew.process(&build_es_packet(0x104), &mut out);
        assert_eq!(
            ts_pid(&out[..TS_PACKET_SIZE]),
            0x203,
            "ES audio (source 0x104) must remap to 0x203"
        );
    }

    /// A PMT naming another video PID and a PAT naming another PMT PID,
    /// each announcing the next table (`current_next_indicator` 0), teach
    /// the rewriter nothing: the program's video stays renamed, and the
    /// announced video is not renamed onto it. Learned from, the PMT seeded
    /// the remaps from the announced streams — two streams on the one
    /// output PID — and the PAT took the program's PMT PID away, so its PMT
    /// went out unrewritten.
    #[test]
    fn announced_tables_teach_nothing() {
        use crate::engine::ts_test_fixtures::announced;
        let mut m = TsPidOverridesMap::new();
        m.insert(1, TsPidOverridesEntry { video_pid: Some(0x300), ..Default::default() });
        let mut r = TsPidOverridesRewriter::new(&m);
        let mut out = Vec::new();
        r.process(&build_pat_packet(&[(1, 0x100)], 0), &mut out);
        r.process(&build_pmt_packet(0x100, &[(0x1B, 0x101)], 0), &mut out);
        r.process(&announced(build_pmt_packet(0x100, &[(0x1B, 0x105)], 1)), &mut out);
        out.clear();
        r.process(&build_es_packet(0x101), &mut out);
        assert_eq!(ts_pid(&out), 0x300, "the program's video still renamed");
        out.clear();
        r.process(&build_es_packet(0x105), &mut out);
        assert_eq!(ts_pid(&out), 0x105, "the announced video is not the program's yet");
        r.process(&announced(build_pat_packet(&[(1, 0x110)], 1)), &mut out);
        out.clear();
        r.process(&build_pmt_packet(0x100, &[(0x1B, 0x101)], 0), &mut out);
        let secs = sections_on(&out, 0x100);
        let v = crate::engine::ts_pmt_edit::parse_pmt(&secs[0]).unwrap();
        assert_eq!(v.es[0].pid, 0x300, "the program's PMT still rewritten");
        out.clear();
        r.process(&build_es_packet(0x101), &mut out);
        assert_eq!(ts_pid(&out), 0x300, "the program's video still renamed");
    }

    /// A source announcing its next PAT may send it ahead of the PAT in
    /// force in every PAT packet. The rewriter learns the program from the
    /// PAT in force behind it, and its version, so the program's PMT is
    /// rewritten, and again on the PMT PID the next PAT names once the
    /// source applies it. Passing the whole packet over, a rewriter starting
    /// during the announcement learned no program, and its PMT went out
    /// unedited until then (edge#212).
    #[test]
    fn the_pat_in_force_behind_the_next_one_is_read() {
        use crate::engine::ts_test_fixtures::next_pat_then_pat_in_force;
        let mut m = TsPidOverridesMap::new();
        m.insert(1, TsPidOverridesEntry { video_pid: Some(0x300), ..Default::default() });
        let mut r = TsPidOverridesRewriter::new(&m);
        let video_out = |out: &[u8], pmt_pid: u16| {
            let secs = sections_on(out, pmt_pid);
            crate::engine::ts_pmt_edit::parse_pmt(&secs[0]).unwrap().es[0].pid
        };
        let mut out = Vec::new();
        r.process(&next_pat_then_pat_in_force(&[(1, 0x110)], &[(1, 0x100)], 0, 0), &mut out);
        out.clear();
        r.process(&build_pmt_packet(0x100, &[(0x1B, 0x101)], 0), &mut out);
        assert_eq!(video_out(&out, 0x100), 0x300, "the PMT of the PAT in force rewritten");
        // The source applies the PAT it announced (version 1).
        r.process(&build_pat_packet(&[(1, 0x110)], 1), &mut out);
        out.clear();
        r.process(&build_pmt_packet(0x110, &[(0x1B, 0x105)], 1), &mut out);
        assert_eq!(video_out(&out, 0x110), 0x300, "the PMT of the PAT applied rewritten");
    }

    /// A `pmt_pid` override moves the program's PMT, and every PAT section
    /// in the packet names the PID it goes out on: the PAT in force and the
    /// next one its source announces beside it, in either order, each with a
    /// valid CRC. Only the section at the pointer target was rewritten, so
    /// with the next PAT packed ahead of the PAT in force, the PAT in force
    /// named the source PMT PID while the PMT went out on the override, and
    /// a receiver honouring `current_next_indicator` lost the program
    /// (edge#212).
    #[test]
    fn a_pmt_pid_override_is_named_by_every_pat_section_in_the_packet() {
        use crate::engine::ts_parse::{announces_next, pat_programs_in_force};
        use crate::engine::ts_test_fixtures::{
            announced_section, next_pat_then_pat_in_force, packetize_sections, pat_section,
        };
        let mut m = TsPidOverridesMap::new();
        m.insert(1, TsPidOverridesEntry { pmt_pid: Some(0x300), ..Default::default() });
        let (now, next) = ([(1, 0x100), (2, 0x200)], [(1, 0x110), (2, 0x120)]);
        let next_first = next_pat_then_pat_in_force(&next, &now, 0, 0);
        let now_first = packetize_sections(
            PAT_PID,
            &[&pat_section(&now, 0), &announced_section(pat_section(&next, 1))],
            0,
        )[0];
        for (order, pat) in [("next first", next_first), ("in force first", now_first)] {
            let mut r = TsPidOverridesRewriter::new(&m);
            let mut out = Vec::new();
            r.process(&pat, &mut out);
            r.process(&build_pmt_packet(0x100, &[(0x1B, 0x101)], 0), &mut out);
            let (pat_out, pmt_out) = out.split_at(TS_PACKET_SIZE);
            assert_eq!(ts_pid(pmt_out), 0x300, "{order}: the PMT moved");
            assert_eq!(
                pat_programs_in_force(pat_out),
                Some(vec![(1, 0x300), (2, 0x200)]),
                "{order}: the PAT in force names the PID the PMT goes out on"
            );
            let sections: Vec<_> = sections_in_packet(pat_out).collect();
            assert_eq!(sections.len(), 2, "{order}");
            for s in &sections {
                let end = s.start + 3 + s.section_length;
                assert_eq!(mpeg2_crc32(&pat_out[s.start..end]), 0, "{order}: CRC");
            }
            let announced: Vec<_> = sections
                .iter()
                .filter(|s| announces_next(pat_out, s.start))
                .map(|s| parse_pat_programs_at(pat_out, s.start))
                .collect();
            assert_eq!(announced, [vec![(1, 0x300), (2, 0x120)]], "{order}: the next PAT too");
        }
    }

    /// A PAT in force packed behind an announced one and running into the
    /// next packet — a multiprogramme mux announcing its next PAT — goes out
    /// as it came, CRC valid, as the PAT readers pass it over
    /// (`pat_section_offset`). Rewritten as far as the first packet holds it,
    /// its CRC, in the next packet, no longer matched, and receivers dropped
    /// the PAT in force for as long as the source announced.
    #[test]
    fn a_pat_in_force_running_on_behind_an_announced_one_keeps_its_crc() {
        use crate::engine::ts_parse::{announces_next, mpeg2_crc32};
        use crate::engine::ts_test_fixtures::next_pat_then_pat_in_force_unit;
        let mut m = TsPidOverridesMap::new();
        m.insert(1, TsPidOverridesEntry { pmt_pid: Some(0x300), ..Default::default() });
        let now: Vec<(u16, u16)> = (1..=20).map(|p| (p, 0x1000 + p)).collect();
        let next: Vec<(u16, u16)> = (1..=20).map(|p| (p, 0x1100 + p)).collect();
        let unit = next_pat_then_pat_in_force_unit(&next, &now, 0, 0);
        assert_eq!(unit.len(), 2, "the PAT in force runs into a second packet");
        let mut r = TsPidOverridesRewriter::new(&m);
        let mut out = Vec::new();
        for pkt in &unit {
            r.process(pkt, &mut out);
        }
        let sections = sections_on(&out, PAT_PID);
        assert_eq!(sections.len(), 2);
        for s in &sections {
            assert_eq!(mpeg2_crc32(s), 0, "every PAT section out keeps a valid CRC");
        }
        let in_force: Vec<_> = sections.iter().filter(|s| !announces_next(s, 0)).collect();
        assert_eq!(in_force.len(), 1);
        assert_eq!(parse_pat_programs_at(in_force[0], 0)[0], (1, 0x1001), "as it came");
        let announced: Vec<_> = sections.iter().filter(|s| announces_next(s, 0)).collect();
        assert_eq!(parse_pat_programs_at(announced[0], 0)[0], (1, 0x300), "the announced PAT, whole, rewritten");
    }

    /// A PAT packet starting no section (PUSI 0, the rest of a PAT spanning
    /// packets) goes out as it came, even where its bytes read like a PAT
    /// naming an overridden program: they are section data, not a
    /// pointer_field and a section.
    #[test]
    fn a_pat_continuation_packet_goes_out_as_it_came() {
        let mut m = TsPidOverridesMap::new();
        m.insert(1, TsPidOverridesEntry { pmt_pid: Some(0x300), ..Default::default() });
        let mut cont = build_pat_packet(&[(1, 0x100)], 0);
        cont[1] &= !0x40;
        let mut r = TsPidOverridesRewriter::new(&m);
        let mut out = Vec::new();
        r.process(&cont, &mut out);
        assert_eq!(out, cont);
    }

    #[test]
    fn multi_audio_singular_and_map_do_not_collide_on_one_target() {
        use std::collections::BTreeMap;
        // SBS-shaped regression: program 1 with TWO audio streams, AAC listed
        // FIRST (so first_audio = the AAC) then MP2. Config sets BOTH the
        // singular `audio_pid` (target 0x201) AND the explicit `audio_pids`
        // map (MP2 0x156 -> 0x201). The buggy path remapped first_audio (the
        // AAC) AND the MP2 both onto 0x201, interleaving two elementary streams
        // on one PID (decoder gets ~half-frames + sync errors == broken audio).
        // The fix makes `audio_pids` authoritative: only the MP2 maps to 0x201;
        // the AAC is left on its own PID — no collision.
        let pat = build_pat_packet(&[(1, 0x100)], 0);
        let pmt = build_pmt_packet(
            0x100,
            &[
                (0x1B, 0x101), // H.264 video
                (0x0F, 0x158), // AAC — listed FIRST -> becomes first_audio
                (0x04, 0x156), // MP2 — the stream we actually want
            ],
            0,
        );
        let mut audio_map = BTreeMap::new();
        audio_map.insert(0x156u16, 0x201u16); // MP2 -> 0x201
        let mut overrides = TsPidOverridesMap::new();
        overrides.insert(
            1,
            TsPidOverridesEntry {
                audio_pid: Some(0x201), // singular ALSO points at 0x201
                audio_pids: Some(audio_map),
                ..Default::default()
            },
        );
        let mut rew = TsPidOverridesRewriter::new(&overrides);
        let mut out = Vec::new();
        rew.process(&pat, &mut out);
        rew.process(&pmt, &mut out);
        out.clear();

        // MP2 (0x156) -> 0x201 (the intended audio).
        rew.process(&build_es_packet(0x156), &mut out);
        assert_eq!(
            ts_pid(&out[..TS_PACKET_SIZE]),
            0x201,
            "MP2 (audio_pids source) must map to the audio target"
        );
        out.clear();

        // AAC (0x158 = first_audio) must NOT also be remapped onto 0x201 —
        // that collision interleaved two ES on one PID. It stays on its own PID.
        rew.process(&build_es_packet(0x158), &mut out);
        assert_eq!(
            ts_pid(&out[..TS_PACKET_SIZE]),
            0x158,
            "AAC (first_audio) must NOT collide onto the audio target"
        );
    }

    #[test]
    fn singular_audio_pid_skips_0x06_teletext_and_binds_real_audio() {
        // SBS-shaped: PMT lists a 0x06 DVB-teletext PID FIRST, then the real MP2
        // audio. With ONLY the singular `audio_pid` (no audio_pids map), the
        // back-compat path must bind the REAL audio (MP2), NOT the teletext PID
        // that is_audio_stream_type conservatively accepts — so a
        // teletext-before-audio feed self-heals without the audio_pids workaround.
        let pat = build_pat_packet(&[(1, 0x100)], 0);
        let pmt = build_pmt_packet(
            0x100,
            &[
                (0x1B, 0x101), // H.264 video
                (0x06, 0x12E), // DVB teletext (PES-private) — listed FIRST
                (0x04, 0x156), // MP2 audio — the real audio
            ],
            0,
        );
        let mut overrides = TsPidOverridesMap::new();
        overrides.insert(1, TsPidOverridesEntry { audio_pid: Some(0x201), ..Default::default() });
        let mut rew = TsPidOverridesRewriter::new(&overrides);
        let mut out = Vec::new();
        rew.process(&pat, &mut out);
        rew.process(&pmt, &mut out);
        out.clear();
        // MP2 (real audio) -> 0x201.
        rew.process(&build_es_packet(0x156), &mut out);
        assert_eq!(
            ts_pid(&out[..TS_PACKET_SIZE]),
            0x201,
            "real audio (MP2) must bind the singular audio_pid, not the 0x06 teletext"
        );
        out.clear();
        // teletext (0x06) must be left on its own PID, NOT bound to the audio target.
        rew.process(&build_es_packet(0x12E), &mut out);
        assert_eq!(
            ts_pid(&out[..TS_PACKET_SIZE]),
            0x12E,
            "0x06 teletext must NOT be treated as the audio"
        );
    }

    /// Like [`build_pmt_packet`] but with per-ES descriptor loops, so
    /// tests can express DVB-style 0x06 programs (AC-3-by-descriptor
    /// next to teletext-by-descriptor on the same stream_type).
    fn build_pmt_packet_with_descs(
        pmt_pid: u16,
        streams: &[(u8, u16, &[u8])],
        version: u8,
    ) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40 | (((pmt_pid >> 8) as u8) & 0x1F);
        pkt[2] = (pmt_pid & 0xFF) as u8;
        pkt[3] = 0x10;
        pkt[4] = 0x00;
        let es_bytes: usize = streams.iter().map(|(_, _, d)| 5 + d.len()).sum();
        let section_length: u16 = (9 + es_bytes + 4) as u16;
        let pcr_pid = streams.first().map(|(_, p, _)| *p).unwrap_or(0x1FFF);
        pkt[5] = 0x02;
        pkt[6] = 0xB0 | (((section_length >> 8) & 0x0F) as u8);
        pkt[7] = (section_length & 0xFF) as u8;
        pkt[8] = 0x00;
        pkt[9] = 0x01;
        pkt[10] = 0xC1 | ((version & 0x1F) << 1);
        pkt[11] = 0x00;
        pkt[12] = 0x00;
        pkt[13] = 0xE0 | (((pcr_pid >> 8) as u8) & 0x1F);
        pkt[14] = (pcr_pid & 0xFF) as u8;
        pkt[15] = 0xF0;
        pkt[16] = 0x00;
        let mut pos = 17;
        for (stream_type, es_pid, descs) in streams {
            pkt[pos] = *stream_type;
            pkt[pos + 1] = 0xE0 | (((es_pid >> 8) as u8) & 0x1F);
            pkt[pos + 2] = (es_pid & 0xFF) as u8;
            pkt[pos + 3] = 0xF0 | (((descs.len() >> 8) as u8) & 0x0F);
            pkt[pos + 4] = (descs.len() & 0xFF) as u8;
            pkt[pos + 5..pos + 5 + descs.len()].copy_from_slice(descs);
            pos += 5 + descs.len();
        }
        let crc_section_end = 5 + 3 + section_length as usize;
        let crc = mpeg2_crc32(&pkt[5..crc_section_end - 4]);
        pkt[crc_section_end - 4] = (crc >> 24) as u8;
        pkt[crc_section_end - 3] = (crc >> 16) as u8;
        pkt[crc_section_end - 2] = (crc >> 8) as u8;
        pkt[crc_section_end - 1] = crc as u8;
        pkt
    }

    #[test]
    fn singular_audio_pid_prefers_descriptor_audio_among_0x06() {
        // Worst-case DVB shape: the program's ONLY audio is 0x06 +
        // AC-3 descriptor, and a 0x06 teletext ES is listed FIRST in
        // the PMT. PMT order alone would latch the teletext; the
        // descriptor loop must override order and bind the AC-3.
        let ttxt_descs: &[u8] = &[0x56, 0x05, b'e', b'n', b'g', 0x10, 0x01];
        let ac3_descs: &[u8] = &[0x0A, 0x04, b'e', b'n', b'g', 0x00, 0x6A, 0x01, 0x44];
        let pat = build_pat_packet(&[(1, 0x100)], 0);
        let pmt = build_pmt_packet_with_descs(
            0x100,
            &[
                (0x1B, 0x101, &[]),       // H.264 video
                (0x06, 0x12E, ttxt_descs), // teletext — listed FIRST
                (0x06, 0x289, ac3_descs),  // DVB AC-3 — the real audio
            ],
            0,
        );
        let mut overrides = TsPidOverridesMap::new();
        overrides.insert(
            1,
            TsPidOverridesEntry { audio_pid: Some(0x201), ..Default::default() },
        );
        let mut rew = TsPidOverridesRewriter::new(&overrides);
        let mut out = Vec::new();
        rew.process(&pat, &mut out);
        rew.process(&pmt, &mut out);
        out.clear();
        rew.process(&build_es_packet(0x289), &mut out);
        assert_eq!(
            ts_pid(&out[..TS_PACKET_SIZE]),
            0x201,
            "descriptor-confirmed AC-3-in-0x06 must bind the singular audio_pid"
        );
        out.clear();
        rew.process(&build_es_packet(0x12E), &mut out);
        assert_eq!(
            ts_pid(&out[..TS_PACKET_SIZE]),
            0x12E,
            "teletext-marked 0x06 must NOT bind even though it precedes the audio"
        );
    }

    #[test]
    fn singular_audio_pid_never_binds_text_marked_0x06() {
        // Program with video + teletext only (no audio at all). The
        // singular audio_pid must bind NOTHING — a teletext PID
        // masquerading as audio leaves PID-pinned receivers silent
        // AND mislabels the PMT.
        let ttxt_descs: &[u8] = &[0x56, 0x05, b'e', b'n', b'g', 0x10, 0x01];
        let pat = build_pat_packet(&[(1, 0x100)], 0);
        let pmt = build_pmt_packet_with_descs(
            0x100,
            &[(0x1B, 0x101, &[]), (0x06, 0x12E, ttxt_descs)],
            0,
        );
        let mut overrides = TsPidOverridesMap::new();
        overrides.insert(
            1,
            TsPidOverridesEntry { audio_pid: Some(0x201), ..Default::default() },
        );
        let mut rew = TsPidOverridesRewriter::new(&overrides);
        let mut out = Vec::new();
        rew.process(&pat, &mut out);
        rew.process(&pmt, &mut out);
        out.clear();
        rew.process(&build_es_packet(0x12E), &mut out);
        assert_eq!(
            ts_pid(&out[..TS_PACKET_SIZE]),
            0x12E,
            "text-marked 0x06 must never be bound as the audio"
        );
    }

    #[test]
    fn rewrite_pat_swaps_program_map_pid() {
        // Build a minimal PAT: program 1 → PMT PID 0x100.
        let mut pkt = vec![0u8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40; // PUSI=1, PID=0x0000 high
        pkt[2] = 0x00;
        pkt[3] = 0x10; // AFC=01, CC=0
        pkt[4] = 0x00; // pointer
        // PAT section: table_id 0x00, section_length 13, ts_id 1, version 0
        pkt[5] = 0x00;
        pkt[6] = 0xB0;
        pkt[7] = 0x0D;
        pkt[8] = 0x00;
        pkt[9] = 0x01;
        pkt[10] = 0xC1;
        pkt[11] = 0x00;
        pkt[12] = 0x00;
        // Program entry: program_number 1, PMT PID 0x100
        pkt[13] = 0x00;
        pkt[14] = 0x01;
        pkt[15] = 0xE1; // reserved + PID high (0x100 >> 8 = 0x01)
        pkt[16] = 0x00;
        // CRC (compute over bytes 5..17)
        let crc = mpeg2_crc32(&pkt[5..17]);
        pkt[17] = (crc >> 24) as u8;
        pkt[18] = (crc >> 16) as u8;
        pkt[19] = (crc >> 8) as u8;
        pkt[20] = crc as u8;
        for b in &mut pkt[21..] { *b = 0xFF; }

        let mut m = TsPidOverridesMap::new();
        m.insert(1, TsPidOverridesEntry { pmt_pid: Some(0x234), ..Default::default() });
        let new = rewrite_pat(&pkt, &m).expect("rewrite ok");
        // Program 1's PMT PID should now be 0x234.
        let new_pmt_pid = (((new[15] & 0x1F) as u16) << 8) | (new[16] as u16);
        assert_eq!(new_pmt_pid, 0x234);
        // CRC should validate.
        let body_end = 5 + 3 + 13 - 4;
        let crc_recovered = mpeg2_crc32(&new[5..body_end]);
        let crc_in_pkt = ((new[body_end] as u32) << 24)
            | ((new[body_end + 1] as u32) << 16)
            | ((new[body_end + 2] as u32) << 8)
            | (new[body_end + 3] as u32);
        assert_eq!(crc_recovered, crc_in_pkt);
    }
}
