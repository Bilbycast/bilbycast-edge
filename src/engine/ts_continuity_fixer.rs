// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! TS continuity fixer for seamless input switching.
//!
//! When a flow switches between active inputs, external receivers can lose
//! lock due to continuity counter (CC) jumps, PCR discontinuities, and
//! delayed PAT/PMT. This module sits in the input forwarder path and:
//!
//! 1. **Outside a pending DI**: zero overhead — packets pass through
//!    unchanged (PSI observed for the switch cache).
//! 2. **On switch**: lets the new input's CCs through (one CC jump per
//!    PID) and injects the new input's cached PAT/PMTs for fast receiver
//!    re-acquisition, with their `version_number` rewritten from a
//!    per-fixer **monotonic counter**
//!    that advances on every switch (see [`TsContinuityFixer::on_switch`]
//!    for the motivation — the alternative `cached_version + 1` stamping
//!    was empirically broken for the `A → B → A` round-trip case). The
//!    new input's own CCs produce a natural CC jump on all PIDs, which
//!    receivers (VLC, ffplay, hardware decoders) detect as "packet loss"
//!    and handle via their standard recovery path (flush PES buffers,
//!    resync on next PUSI). The fixer also arms a one-shot
//!    `pending_di_on_pcr` flag — the next PCR-bearing TS packet from the
//!    new input has `discontinuity_indicator` (AF flags 0x80) set, as has
//!    the first PCR on every other PCR PID its cached PMTs name (each
//!    program of an MPTS has a clock of its own), so
//!    receivers see the spec-defined "next PCR is a fresh STC anchor"
//!    signal instead of treating the post-switch PCR-epoch jump as a
//!    clock fault. CC alone is empirically not enough for receivers that
//!    strictly track PCR continuity (broadcast-grade decoders, VLC,
//!    ffplay) when inputs A and B carry different PTS/PCR epochs — the
//!    common case for live-camera switching, test-pattern ↔ media-player,
//!    or any per-input transcoder pipeline.
//! 3. **After switch**: CC passes through untouched, so loss on the new
//!    input still shows downstream and in the flow's TR 101 290
//!    `cc_errors`. The fixer never rewrites a CC: the only bit it ever
//!    changes in a media packet is the DI on the PCR that takes a pending
//!    one, and the only PSI it changes is the version (and CRC) of the
//!    active input's own PAT / PMT after a switch. (It used to renumber every payload CC after the first switch or
//!    source PCR jump, for the rest of the flow, which erased every later
//!    gap — lost packets, legal duplicates, a source's own CC reset —
//!    edge#214.) The active input's own PAT / PMT go out stamped with the
//!    switch's version, so a switch is one version change downstream, not
//!    two (see [`TsContinuityFixer::process_packet`], edge#212).
//!
//! All packets — video, audio, data — are forwarded immediately after a
//! switch. There is no keyframe gating: decoders handle the transition via
//! the CC jump (PES buffer flush) and pick up the new stream at the next
//! PES start. This keeps the fixer codec-agnostic and works unchanged for
//! H.264, HEVC, JPEG XS, SMPTE 2110 uncompressed, or any future format.
//! A non-TS payload (ST 2110-30/-31/-40, `rtp_audio`, MXL audio without
//! `audio_encode`) never reaches it: the fixer task forwards such an
//! input's datagrams as they came (`flow::FixerCommand::OpaquePacket`).
//! Read in 188-byte strides, PCM or ANC bytes that happened to start 0x47
//! and parse as a PCR used to take a pending DI bit, and a cached "PAT" of
//! such noise could be injected at the next switch.
//!
//! The fixer is owned by the per-flow fixer task (`flow::ts_fixer_task`),
//! which every per-input forwarder of the flow feeds over a channel.
//! Packets of the active input go through [`process_packet`]; those of
//! passive inputs go to [`observe_passive`] to pre-warm the PSI cache. The
//! task also keeps the flow's broadcast in one TS framing — RTP-wrapped or
//! raw — whichever inputs it switches between ([`FlowFraming`]), and sends
//! a switch's PSI in the framing of the datagram it precedes
//! ([`frame_switch_psi`]).
//! Dead-input periods — when the operator has switched to an input whose
//! source isn't currently transmitting — are handled at the forwarder
//! level (see `spawn_input_forwarder` in `flow.rs`), which emits 250 ms-
//! interval NULL-PID padding so downstream UDP sockets don't time out.

use std::collections::{HashMap, HashSet};

use bytes::Bytes;

use super::packet::RtpPacket;
use super::ts_parse::*;

/// Result of [`TsContinuityFixer::process_packet`].
pub enum ProcessResult {
    /// Forward the packet unchanged: every packet except one that carries
    /// the PCR taking a pending DI, or, after a switch, the input's own PAT
    /// or PMT under another version than it goes out with.
    Unchanged,
    /// Forward this copy of the datagram instead: byte for byte the one
    /// received, with the DI bit set on the PCR that took a pending one, and
    /// each PAT / PMT section restamped with the version it goes out with
    /// (and its CRC_32 recomputed).
    Rewritten(Bytes),
}

#[cfg(test)]
impl ProcessResult {
    /// Unwrap a `Rewritten` variant, panicking otherwise.
    fn unwrap_rewritten(self) -> Bytes {
        match self {
            Self::Rewritten(b) => b,
            Self::Unchanged => panic!("expected Rewritten, got Unchanged"),
        }
    }

    /// The bytes the fixer task forwards for `pkt`.
    fn forwarded(self, pkt: &RtpPacket) -> Bytes {
        match self {
            Self::Rewritten(b) => b,
            Self::Unchanged => pkt.data.clone(),
        }
    }
}

/// Per-input PSI (PAT + PMTs) cache. Each input has its own cache so that
/// on switch we inject the *new* input's PSI, not whatever happened to be
/// cached last from any input.
struct InputPsiCache {
    /// Cached latest complete PAT unit (every packet of it — the PAT of a
    /// big MPTS spans packets) from this input, carrying a PAT in force
    /// with a valid CRC_32 ([`Self::observe_psi`]).
    cached_pat: Option<Vec<[u8; TS_PACKET_SIZE]>>,
    /// Unit being collected on the PAT PID (see [`PsiUnitCollector`]).
    pat_pending: PsiUnitCollector,
    /// Cached latest complete PMT-PID unit (every packet of it — a PMT may
    /// span packets) keyed by PMT PID from this input, carrying a PMT in
    /// force.
    cached_pmts: HashMap<u16, Vec<[u8; TS_PACKET_SIZE]>>,
    /// Unit being collected per PMT PID (see [`PsiUnitCollector`]).
    pmt_pending: HashMap<u16, PsiUnitCollector>,
    /// PMT PIDs named by the PAT in [`Self::cached_pat`].
    pmt_pids: HashSet<u16>,
    /// The `version_number` this input last sent for each of its PSI
    /// tables, keyed by PID and `table_id_extension` (the PAT's
    /// transport_stream_id, a PMT's program_number): whether the active
    /// input's own PAT / PMT is a change it made, or a repeat
    /// ([`TsContinuityFixer::process_packet`]).
    native_versions: HashMap<(u16, u16), u8>,
}

/// One PAT or PMT section that starts in a packet, as
/// [`InputPsiCache::note_versions`] reads it.
struct NativeSection {
    /// Offset of its `table_id` in the packet.
    start: usize,
    /// The PID and `table_id_extension` it is kept under.
    key: (u16, u16),
    /// Its `version_number` as the input sent it.
    version: u8,
    /// The version the input sent last for the same table, if any. `None`
    /// too for a section that continues into the next packet.
    previous: Option<u8>,
    /// Whether it ends in the packet (with a valid CRC_32), so its version
    /// can be rewritten in place.
    whole: bool,
    /// It announces the table the source will apply next
    /// (`current_next_indicator` 0): it goes out as it came, and its version
    /// is not recorded as the table's.
    next: bool,
}

impl InputPsiCache {
    fn new() -> Self {
        Self {
            cached_pat: None,
            pat_pending: PsiUnitCollector::pat(),
            cached_pmts: HashMap::new(),
            pmt_pending: HashMap::new(),
            pmt_pids: HashSet::new(),
            native_versions: HashMap::new(),
        }
    }

    /// The PAT and PMT sections that start in `pkt`, a PUSI packet on this
    /// input's PAT or one of its PMT PIDs. Each that ends in the packet comes
    /// with the version the input sent last for that table, and that table's
    /// version is now recorded. One that continues into the next packet is
    /// `whole: false`: its CRC cannot be rewritten in place, and it goes out
    /// as it came.
    ///
    /// One that ends in the packet with a CRC_32 that fails — a damaged
    /// packet from a satellite IRD, say — is left out altogether: nothing is
    /// recorded of it and it goes out as it came, still failing its CRC, so
    /// every receiver drops it as before. Restamped, it would have gone out
    /// with a CRC recomputed over the damaged bytes, and a receiver would
    /// have taken them, and its version read as the source's own change
    /// would have made a spurious one.
    ///
    /// One with `current_next_indicator` 0 — the table the source will apply
    /// next, which it may announce beside the one in force — comes back
    /// `next`, and goes out as it came; its version is not recorded as the
    /// table's. Read as one, the two alternated under one key, and after a
    /// switch every repetition of either was taken for a change and took a
    /// fresh version, so the table in force changed version downstream at
    /// every repetition.
    fn note_versions(&mut self, pkt: &[u8]) -> Vec<NativeSection> {
        let pid = ts_pid(pkt);
        let table_id = if pid == PAT_PID { 0x00 } else { 0x02 };
        let mut out = Vec::new();
        for s in sections_in_packet(pkt) {
            if !s.ssi || s.table_id != table_id || s.start + 6 > pkt.len() {
                continue;
            }
            if s.complete && !verify_psi_crc(pkt, s.start) {
                continue;
            }
            let key = (pid, u16::from_be_bytes([pkt[s.start + 3], pkt[s.start + 4]]));
            let version = (pkt[s.start + 5] >> 1) & 0x1F;
            let next = pkt[s.start + 5] & 0x01 == 0;
            let previous = if s.complete && !next { self.native_versions.insert(key, version) } else { None };
            out.push(NativeSection { start: s.start, key, version, previous, whole: s.complete, next });
        }
        out
    }

    /// Observe a single 188-byte TS packet for PSI (PAT/PMT) caching, and
    /// record the version of each PAT / PMT section it carries whole. True
    /// for a PUSI packet on this input's PAT or one of its PMT PIDs — the
    /// sections [`Self::note_versions`] reads.
    ///
    /// The PAT is cached as the PMTs are: the whole payload unit it came in,
    /// and only a unit in which a PAT in force with a valid CRC_32 completed
    /// and nothing aborted ([`PsiUnitCollector`]); the PMT PIDs are those of
    /// that PAT. A damaged PAT — a satellite IRD's bit error, a lost
    /// continuation — used to be cached and read as it came: the PMT PIDs it
    /// seemed to name replaced the input's own, so the input's real PMT
    /// dropped out of the cache and of the restamp, and the next switch to
    /// the input injected the damaged bytes with a CRC_32 recomputed over
    /// them, which every receiver then took for the PAT. A PAT spanning
    /// packets used to be cached as its first packet alone, which no
    /// receiver could complete, and read for the programs that packet held.
    ///
    /// Only the tables in force are cached. A PAT announcing the one its
    /// source will apply next (`current_next_indicator` 0) neither replaces
    /// the cached PAT nor names the PMT PIDs, and a PMT-PID unit carrying
    /// only a PMT so announced does not replace the cached unit. Cached, the
    /// announced table was what a switch injected about half the time on a
    /// source sending both, stamped as the switch's PMT though no receiver
    /// that honours the indicator — the edge's own TS demuxer among them —
    /// takes it for the table in force, so the switch reached them only at
    /// the input's own PMT; and an announced PAT naming other PMT PIDs moved
    /// the PIDs this cache restamps, so the input's own PMT went out at its
    /// source's version and back at the stamp at every repetition. A unit
    /// carrying an announced table beside the one in force is cached whole:
    /// the switch stamps the table in force and the announced one goes out
    /// as it came.
    fn observe_psi(&mut self, pkt: &[u8]) -> bool {
        let pid = ts_pid(pkt);
        let psi = ts_pusi(pkt) && (pid == PAT_PID || self.pmt_pids.contains(&pid));

        if pid == PAT_PID {
            if let Some(unit) = self.pat_pending.push_packet(pkt, |_| {}) {
                let pmt_pids: HashSet<u16> = tables_in_force(&unit, 0x00)
                    .iter()
                    .flat_map(|s| parse_pat_section_programs(s))
                    .map(|(_, pid)| pid)
                    .collect();
                // Remove stale PMT cache entries for PIDs no longer in the
                // PAT.
                self.cached_pmts.retain(|k, _| pmt_pids.contains(k));
                self.pmt_pending.retain(|k, _| pmt_pids.contains(k));
                self.pmt_pids = pmt_pids;
                self.cached_pat = Some(unit);
            }
        } else if self.pmt_pids.contains(&pid) {
            // Collect the whole unit: a PMT that spans packets is only
            // useful to inject complete. The unit replaces the cached one
            // only when a PMT in force with a valid CRC completed in it and
            // nothing aborted it (`PsiUnitCollector`).
            let pending = self.pmt_pending.entry(pid).or_insert_with(PsiUnitCollector::pmt);
            if let Some(unit) = pending.push_packet(pkt, |_| {}) {
                self.cached_pmts.insert(pid, unit);
            }
        }
        psi
    }
}

/// The sections of `table_id` in force — a valid CRC_32, and
/// `current_next_indicator` 1 — that complete in a payload unit (every
/// packet of it, as [`PsiUnitCollector`] hands it out).
fn tables_in_force(unit: &[[u8; TS_PACKET_SIZE]], table_id: u8) -> Vec<Vec<u8>> {
    let mut asm = SectionAssembler::new();
    let mut out = Vec::new();
    for pkt in unit {
        out.extend(
            asm.push_packet(pkt)
                .filter(|s| s.first() == Some(&table_id) && mpeg2_crc32(s) == 0)
                .filter(|s| !announces_next(s, 0))
                .map(<[u8]>::to_vec),
        );
    }
    out
}

/// Keeps per-input PSI caches and the pending discontinuity indicators that
/// make transitions seamless when the active input changes. CC is never
/// tracked or rewritten.
pub struct TsContinuityFixer {
    /// Per-input PSI cache, keyed by input ID.
    input_psi: HashMap<String, InputPsiCache>,
    /// Monotonic 5-bit PSI version counter used to stamp every phantom
    /// PAT/PMT emitted by [`on_switch`]. Each switch bumps this once so
    /// the version we hand to the receiver is **strictly different** from
    /// the one it saw last time — regardless of what version the cached
    /// packet originally carried. This fixes a bug where two different
    /// inputs' cached PSI (both with natural version=0) both bumped to
    /// version=1, so after `golf → reolink → golf` the second `version=1`
    /// phantom looked identical to the first and ffplay silently stopped
    /// re-parsing the PMT — leaving the audio decoder pointed at the
    /// previous input's format. Wrapping at 32 is safe because every
    /// consecutive switch still produces a *different* value (N vs N+1).
    /// A switch, and a change the active input makes to its own PSI after
    /// one, takes the next value no PAT / PMT last went out with
    /// ([`Self::fresh_version`]), so it skips any such value on the way.
    next_psi_version: u8,
    /// One-shot flag: set by [`on_switch`], cleared the next time
    /// [`process_packet`] sees a PCR-bearing TS packet, on any PID (the
    /// switch also arms every PCR PID the new input's cached PMTs name in
    /// `pending_di_pids`, so on an MPTS each program's first PCR after the
    /// cut takes one) — at which point
    /// the `discontinuity_indicator` bit (AF flags 0x80) is OR'd into
    /// that packet's adaptation field, the only change the fixer makes to
    /// a media packet (its CC goes out as the source sent it; after a
    /// switch it also restamps the input's own PAT / PMT, see
    /// [`process_packet`]). While it,
    /// or an entry of `pending_di_pids`, is armed, `process_packet` reads
    /// each packet's PCR; otherwise it reads nothing but PSI. Tells the
    /// receiver "the next PCR is a fresh STC anchor, throw away your old
    /// timestamp tracking" — without it, professional and prosumer
    /// decoders (VLC, ffplay, Appear-style hardware) treat the post-switch
    /// PCR jump (which happens whenever inputs A and B have different
    /// epochs — the common case for live-camera switching, test-pattern ↔
    /// media-player, or any per-input transcoder pipeline) as a clock
    /// fault and lock up. Set on every switch (including dead-input
    /// switches) so the next real packet picks it up regardless of which
    /// input finally produces data first.
    pending_di_on_pcr: bool,
    /// PCR PIDs whose next PCR must carry DI — a source discontinuity the
    /// watcher saw on that PID's own clock, or a switch to an input whose
    /// cached PMTs name that PID as a PCR_PID. On an MPTS each program has
    /// its own PCR, so the DI belongs on each program whose clock moved,
    /// not on whichever PCR happens to come next. Each carries the
    /// [`now_us`](crate::util::time::now_us) instant it lapses at, set by
    /// the first packet processed after it was armed
    /// ([`PENDING_DI_TIMEOUT_US`]); `None` until then.
    pending_di_pids: Vec<(u16, Option<u64>)>,
    /// The versions the active input's own PAT / PMT go out with since the
    /// last switch: `None` until the first switch, before which nothing is
    /// restamped (see [`Self::process_packet`]).
    stamp: Option<PsiStamp>,
    /// The version each PAT / PMT (PID and `table_id_extension`) last went
    /// out with — a switch's injected PSI, or an input's own, restamped or
    /// as it came — which every new version is chosen past
    /// ([`Self::fresh_version`]). At most [`MAX_EMITTED_TABLES`].
    emitted: HashMap<(u16, u16), u8>,
    /// The version each PAT / PMT last went out with in a section announcing
    /// the table its source will apply next (`current_next_indicator` 0),
    /// which goes out as it came: every new version is chosen past these too
    /// ([`Self::fresh_version`]). At most [`MAX_EMITTED_TABLES`].
    announced: HashMap<(u16, u16), u8>,
}

/// The most PAT / PMT tables [`TsContinuityFixer::emitted`] remembers. Past
/// it the record starts again: a version is then chosen past fewer tables
/// than went out, which only an MPTS of more programs than that, or a run of
/// switches between many of them, comes to.
const MAX_EMITTED_TABLES: usize = 64;

/// The PSI versions a switch gave the active input (see
/// [`TsContinuityFixer::process_packet`]).
struct PsiStamp {
    /// The version the switch stamped its injected PAT / PMT with, which
    /// the input's own go out with too.
    switch: u8,
    /// Per table (PID and `table_id_extension`), the fresh version a change
    /// the input made to it since the switch took.
    changed: HashMap<(u16, u16), u8>,
}

/// How long a PCR PID armed for a DI waits for its PCR, from the first
/// packet the fixer processes after arming it. A program's PCR comes at
/// least every 100 ms (ISO/IEC 13818-1), so a PID that has carried none for
/// ten times that carries no clock now — an off-air service an MPTS's PMT
/// still names, or a PCR_PID naming a PID that is not there — and is
/// dropped. Kept, it made the fixer read every packet's PCR for the rest of
/// the flow, and stamped a DI on that PID's first PCR whenever one came,
/// hours later and with nothing switched or jumped (which also excused a
/// real CC break on that packet from TR 101 290's `cc_errors`).
const PENDING_DI_TIMEOUT_US: u64 = 1_000_000;

impl TsContinuityFixer {
    pub fn new() -> Self {
        Self {
            input_psi: HashMap::new(),
            // Start at 0; the first `on_switch` bumps this to 1 before
            // stamping, matching the long-standing "bumped from cached
            // version 0 to 1" behaviour on the first switch.
            next_psi_version: 0,
            pending_di_on_pcr: false,
            pending_di_pids: Vec::new(),
            stamp: None,
            emitted: HashMap::new(),
            announced: HashMap::new(),
        }
    }

    /// Advance `counter` to a version no PAT / PMT in `emitted` last went
    /// out with — the nearest past it — and return it: one every receiver
    /// takes for a change, whichever table it holds. Each step comes after
    /// the last value handed out, so consecutive switches never share one.
    /// With every other value in use (an MPTS of 31 programs or more, each
    /// at its own) it steps once.
    ///
    /// Nor is it a version in `announced`, a next table's that went out as
    /// it came. Taking one put the table in force out at the version the
    /// source had announced for other contents, so downstream held one
    /// version of the table with two contents, and a receiver that keeps an
    /// announced table could take it for the one in force.
    ///
    /// A bare step used to be taken. The first switch then stamped 1
    /// whatever the active input's own PSI had gone out with, and since the
    /// input's own goes out with the switch's stamp, a first input at
    /// version 1 — an upstream edge that had switched once, for one — hid the
    /// switch altogether: no version change, so no TS demuxer, program
    /// filter or IRD downstream took the new input's PMT (edge#212). The same
    /// held at a later switch after a PMT spanning packets, which goes out
    /// at its source's version.
    fn fresh_version(
        counter: &mut u8,
        emitted: &HashMap<(u16, u16), u8>,
        announced: &HashMap<(u16, u16), u8>,
    ) -> u8 {
        let start = *counter;
        *counter = (1..32u8)
            .map(|k| (start + k) & 0x1F)
            .find(|v| !emitted.values().chain(announced.values()).any(|e| e == v))
            .unwrap_or((start + 1) & 0x1F);
        *counter
    }

    /// Record that `key` went out at `version`.
    fn note_emitted(emitted: &mut HashMap<(u16, u16), u8>, key: (u16, u16), version: u8) {
        if emitted.len() >= MAX_EMITTED_TABLES && !emitted.contains_key(&key) {
            emitted.clear();
        }
        emitted.insert(key, version);
    }

    /// Signal an upstream-source-side discontinuity (a PCR jump observed
    /// by `pcr_ingress_sampler::spawn_source_discontinuity_watch`). Arms
    /// the one-shot `discontinuity_indicator` for that PCR PID's next PCR
    /// through the fixer — DI=1, telling receivers "this PCR is a fresh STC
    /// anchor, flush old timestamp tracking". Without this, professional
    /// and prosumer decoders treat the backward jump as a clock fault and
    /// either silently slide A/V or stall. Only that PID's PCR takes it: on
    /// an MPTS each program has its own clock.
    ///
    /// Kept apart from the operator-input-switch flag, so a switch
    /// happening concurrently with a source discontinuity loses neither.
    ///
    /// It arms DI on that PID's next PCR and nothing else: CC goes out as
    /// the source sent it. It used to switch on the post-switch path,
    /// because only that path applied DI (c7014f8), and that renumbered CC
    /// for the rest of the flow, hiding every later loss (edge#214).
    pub fn signal_source_discontinuity(&mut self, pcr_pid: u16) {
        self.arm_pid(pcr_pid);
    }

    /// Arm a DI on `pid`'s next PCR, with a fresh timeout if it was armed
    /// already.
    fn arm_pid(&mut self, pid: u16) {
        match self.pending_di_pids.iter_mut().find(|(p, _)| *p == pid) {
            Some((_, lapses)) => *lapses = None,
            None => self.pending_di_pids.push((pid, None)),
        }
    }

    /// Whether a PCR-bearing packet on `pid` takes a pending DI, and
    /// consume it if so: the switch's one-shot `on_pcr`, or `pid`'s own
    /// entry in `pids`. An associated fn over the two fields, so
    /// [`Self::process_packet`] can call it while it holds the input's PSI
    /// cache.
    fn take_pending_di(on_pcr: &mut bool, pids: &mut Vec<(u16, Option<u64>)>, pid: u16) -> bool {
        let targeted = match pids.iter().position(|(p, _)| *p == pid) {
            Some(i) => {
                pids.swap_remove(i);
                true
            }
            None => false,
        };
        std::mem::take(on_pcr) || targeted
    }

    /// Forget the per-input PSI cache for `input_id`.
    ///
    /// Called when an input is hot-removed from a flow so that a later
    /// hot-add of an input under the same id doesn't carry stale PAT/PMT
    /// from a different source.
    ///
    /// Idempotent: dropping an unknown input id is a no-op.
    pub fn forget_input(&mut self, input_id: &str) {
        self.input_psi.remove(input_id);
    }

    /// Observe a packet from a passive (non-active) input to pre-warm the
    /// PAT/PMT cache. Called by passive forwarders so that when a switch
    /// occurs, the cached PSI is already available for injection.
    pub fn observe_passive(&mut self, input_id: &str, packet: &RtpPacket) {
        let psi = match self.input_psi.get_mut(input_id) {
            Some(psi) => psi,
            None => {
                self.input_psi.insert(input_id.to_string(), InputPsiCache::new());
                self.input_psi.get_mut(input_id).unwrap()
            }
        };
        let ts_data = strip_rtp_header(packet);
        let mut offset = 0;
        while offset + TS_PACKET_SIZE <= ts_data.len() {
            let pkt = &ts_data[offset..offset + TS_PACKET_SIZE];
            offset += TS_PACKET_SIZE;

            if pkt[0] != TS_SYNC_BYTE {
                continue;
            }
            if psi.observe_psi(pkt) {
                psi.note_versions(pkt);
            }
        }
    }

    /// Called when the active input changes. The new input's packets go
    /// out with their own CCs, so the cut shows as one CC jump per PID —
    /// a natural jump that signals receivers to flush and resync — and
    /// every later gap is real loss. Also returns cached PSI packets
    /// (PAT + PMTs) from the *new* input for fast receiver
    /// re-acquisition; they keep the CC they were cached with.
    ///
    /// Every phantom PAT/PMT packet returned here is stamped with a
    /// **monotonically advancing** `version_number` taken from
    /// `next_psi_version` — not simply `cached_version + 1`. This is
    /// essential for the common case of switching back and forth between
    /// two inputs whose cached PSI both carry `version_number = 0`: with
    /// `+1`, both switches produce `version = 1` and ffplay treats the
    /// second phantom as "already seen, nothing to re-parse" — keeping its
    /// audio decoder pointed at the previous input's format and silently
    /// dropping audio from the returning input.
    ///
    /// The CC jump between the old input's CCs and the new input's is the
    /// other half of the switch signal: receivers (VLC, ffplay, hardware
    /// decoders) detect it as "packet loss," flush PES buffers, and resync
    /// on the next PES start (PUSI=1). Nothing forces it: a PID whose new
    /// CC happens to follow (or repeat) the old one shows no jump, a 1 in
    /// 16 chance each.
    ///
    /// On top of the CC jump and the version-bumped phantom PSI, we also
    /// arm `pending_di_on_pcr` so the **first** PCR-bearing TS packet that
    /// flows from the new input has its `discontinuity_indicator` bit set,
    /// and arm every PCR_PID the input's cached PMTs name, so on an MPTS
    /// the first PCR of each program after the cut carries it too.
    /// CC alone is empirically not enough on the passthrough output path —
    /// receivers strictly tracking PCR continuity (the broadcast-grade
    /// case) interpret the post-switch PCR-epoch jump as a clock fault
    /// rather than a stream change and freeze. DI=1 is the spec-defined
    /// "next PCR is a fresh anchor" signal and unblocks recovery on every
    /// receiver we've tested. The flag is set on every switch (including
    /// dead-source switches) so the next real packet picks it up whenever
    /// the new input eventually produces data.
    pub fn on_switch(&mut self, new_input_id: &str) -> Vec<RtpPacket> {
        self.pending_di_on_pcr = true;

        // Advance the monotonic counter unconditionally — even if we end
        // up emitting nothing this switch. Otherwise switching through a
        // dead input (no PSI cache) would freeze the counter, and the
        // next "real" switch would reuse the previous stamp, triggering
        // the same "phantoms look identical" bug we're fixing for the
        // directly-consecutive case. It lands past every version a PAT /
        // PMT last went out with (`fresh_version`).
        let stamp = Self::fresh_version(&mut self.next_psi_version, &self.emitted, &self.announced);
        // The input's own PAT / PMT go out with it from here on.
        self.stamp = Some(PsiStamp { switch: stamp, changed: HashMap::new() });

        let mut injected = Vec::new();

        // Retrieve the PSI cache for the *incoming* input specifically.
        let (cached_pat, cached_pmts) = match self.input_psi.get(new_input_id) {
            Some(psi) => (
                psi.cached_pat.clone(),
                psi.cached_pmts.values().cloned().collect::<Vec<_>>(),
            ),
            None => {
                tracing::warn!(
                    "TsContinuityFixer::on_switch('{new_input_id}'): no PSI cached for this input — \
                     PAT/PMT will not be injected (receiver must wait for stream PSI); \
                     monotonic counter advanced to {stamp} so the next switch produces a distinct version"
                );
                return injected;
            }
        };

        tracing::info!(
            "TsContinuityFixer::on_switch('{new_input_id}'): injecting PAT={}, PMTs={}, \
             version={stamp} (monotonic)",
            if cached_pat.is_some() { "yes" } else { "no" },
            cached_pmts.len(),
        );

        // Every program's clock changes at the cut, not only the one whose
        // PCR comes first: on an MPTS each PCR PID's first PCR after it
        // takes a DI. With only the one-shot flag, the other programs'
        // first PCRs went out without one, and the source-discontinuity
        // watch then stamped theirs a PCR late.
        for pid in pcr_pids(&cached_pmts) {
            self.arm_pid(pid);
        }

        // Inject the new input's PAT, then its PMTs, from its cache: each
        // table in force in them with the monotonic version stamp.
        let units = (cached_pat.iter().map(|unit| (unit, 0x00)))
            .chain(cached_pmts.iter().map(|unit| (unit, 0x02)));
        let restamped = units
            .flat_map(|(unit, table)| super::ts_pmt_edit::restamp_psi_unit(unit, table, stamp));
        for pkt in restamped {
            injected.push(RtpPacket {
                data: Bytes::copy_from_slice(&pkt),
                sequence_number: 0,
                rtp_timestamp: 0,
                recv_time_us: 0,
                is_raw_ts: true,
                upstream_seq: None,
                upstream_leg_id: None,
                sender_timestamp_us: None,
            });
        }

        // What each table goes out with now: the stamp, wherever it took. A
        // next table's section sharing a packet with the one in force goes
        // out as it came, and is recorded apart.
        for pkt in &injected {
            let pid = ts_pid(&pkt.data);
            let table_id = if pid == PAT_PID { 0x00 } else { 0x02 };
            for s in sections_in_packet(&pkt.data) {
                if s.ssi && s.table_id == table_id && s.start + 6 <= pkt.data.len() {
                    let key = (pid, u16::from_be_bytes([pkt.data[s.start + 3], pkt.data[s.start + 4]]));
                    let record =
                        if announces_next(&pkt.data, s.start) { &mut self.announced } else { &mut self.emitted };
                    Self::note_emitted(record, key, (pkt.data[s.start + 5] >> 1) & 0x1F);
                }
            }
        }

        injected
    }

    /// Process a packet from the currently active input.
    ///
    /// Returns [`ProcessResult::Unchanged`] for every datagram except one
    /// holding the PCR that takes a pending DI (a switch's, or a source
    /// discontinuity's on that PCR's PID), or, after a switch, the input's
    /// own PAT or PMT; for those it returns [`ProcessResult::Rewritten`]: a
    /// copy of the datagram with that one bit set, or that section's
    /// `version_number` and CRC_32 rewritten. CC is never rewritten, so
    /// every gap in the source — lost packets, legal duplicates, the
    /// source's own CC reset — goes out as it came (edge#214). PSI is
    /// observed on every packet for the switch cache. A PCR PID armed for a
    /// DI that has carried no PCR [`PENDING_DI_TIMEOUT_US`] after the first
    /// packet processed since is dropped, so the fixer goes back to reading
    /// nothing but PSI.
    ///
    /// **One version change per switch** (edge#212). The switch's injected
    /// PAT / PMT carry its stamp; the input's own, a few milliseconds later,
    /// carry the version the source gave them. Passed as they came, they
    /// were a second version change downstream, and every TS demuxer took a
    /// second discontinuity from it: the CMAF output started its
    /// parameter-set table again and cut its PES assemblers again, the
    /// display and SDI outputs re-armed their wait for a keyframe (a GOP
    /// frozen when the native PMT came after the new source's first one),
    /// and an IRD parsed the PMT twice. So after a switch each PAT / PMT
    /// section the active input sends whole in one packet goes out with the
    /// switch's stamp. One whose version the input itself changes since —
    /// the source really changed its PSI — takes a fresh version, so
    /// downstream still sees that change; the next switch stamps past it. A
    /// section that continues into another packet (a PMT over 183 bytes)
    /// goes out as it came, and is still a second change. Before the first
    /// switch nothing is restamped: a flow that never switches sends its
    /// source's PSI byte for byte. Nor is a section that fails its CRC_32:
    /// it goes out as it came, for receivers to drop. Nor one with
    /// `current_next_indicator` 0, the table the source will apply next:
    /// its version is not the one in force, and it goes out as it came.
    /// Every version a switch or a change takes differs from the one each
    /// table last went out with, the input's own native ones included, so
    /// it is always a change downstream, and from every version a next
    /// table went out with, so downstream never holds one version of a
    /// table with two contents.
    pub fn process_packet(&mut self, input_id: &str, packet: &RtpPacket) -> ProcessResult {
        // The clock is read only while a PID is armed.
        let now = if self.pending_di_pids.is_empty() { 0 } else { crate::util::time::now_us() };
        self.process_packet_at(input_id, packet, now)
    }

    /// [`Self::process_packet`] at `now_us`.
    fn process_packet_at(&mut self, input_id: &str, packet: &RtpPacket, now_us: u64) -> ProcessResult {
        let Self { input_psi, pending_di_on_pcr, pending_di_pids, stamp, next_psi_version, emitted, announced } =
            self;
        if !pending_di_pids.is_empty() {
            for (_, lapses) in pending_di_pids.iter_mut() {
                lapses.get_or_insert(now_us + PENDING_DI_TIMEOUT_US);
            }
            pending_di_pids.retain(|(_, lapses)| lapses.is_none_or(|at| now_us < at));
        }
        let psi = match input_psi.get_mut(input_id) {
            Some(psi) => psi,
            None => {
                input_psi.insert(input_id.to_string(), InputPsiCache::new());
                input_psi.get_mut(input_id).unwrap()
            }
        };
        let ts_data = strip_rtp_header(packet);
        // The TS bytes are the datagram's tail.
        let ts_start = packet.data.len() - ts_data.len();
        let mut out: Option<Vec<u8>> = None;
        let mut offset = 0;
        while offset + TS_PACKET_SIZE <= ts_data.len() {
            let pkt = &ts_data[offset..offset + TS_PACKET_SIZE];
            let at = ts_start + offset;
            offset += TS_PACKET_SIZE;
            if pkt[0] != TS_SYNC_BYTE {
                continue;
            }
            if psi.observe_psi(pkt) {
                for section in psi.note_versions(pkt) {
                    if section.next {
                        // The table the source will apply next: as it came,
                        // and no stamp takes its version.
                        Self::note_emitted(announced, section.key, section.version);
                        continue;
                    }
                    let sent = match stamp.as_mut().filter(|_| section.whole) {
                        // Before the first switch, and a section spanning
                        // packets: as it came.
                        None => section.version,
                        Some(stamp) => {
                            if section.previous.is_some_and(|v| v != section.version) {
                                // The source changed this table: a fresh
                                // version.
                                let fresh = Self::fresh_version(next_psi_version, emitted, announced);
                                stamp.changed.insert(section.key, fresh);
                                tracing::debug!(
                                    "TsContinuityFixer: '{input_id}' changed its PSI on PID \
                                     0x{:04X} (version {} -> {}); sent as version {fresh}",
                                    section.key.0,
                                    section.previous.unwrap_or_default(),
                                    section.version,
                                );
                            }
                            let want = stamp.changed.get(&section.key).copied().unwrap_or(stamp.switch);
                            if section.version != want {
                                let buf = out.get_or_insert_with(|| packet.data.to_vec());
                                set_psi_version_at(&mut buf[at..at + TS_PACKET_SIZE], section.start, want);
                            }
                            want
                        }
                    };
                    Self::note_emitted(emitted, section.key, sent);
                }
            }
            // DI goes on the first PCR-bearing packet that takes a pending
            // one. PCR may ride either a payload-bearing PUSI packet or an
            // AF-only packet (common for software encoders that decouple
            // PCR cadence from ES boundaries). Only a PCR consumes the
            // flag, so a packet that cannot carry DI never burns it.
            let pid = ts_pid(pkt);
            if (*pending_di_on_pcr || !pending_di_pids.is_empty())
                && pid != NULL_PID
                && extract_pcr(pkt).is_some()
                && Self::take_pending_di(pending_di_on_pcr, pending_di_pids, pid)
            {
                // One copy of the datagram, written in place: the RTP
                // header and any trailing partial bytes stay byte-identical.
                let buf = out.get_or_insert_with(|| packet.data.to_vec());
                set_discontinuity_indicator(&mut buf[at..at + TS_PACKET_SIZE]);
            }
        }
        match out {
            Some(buf) => ProcessResult::Rewritten(Bytes::from(buf)),
            None => ProcessResult::Unchanged,
        }
    }
}

/// TS packets in an RTP datagram the edge builds to fit one SRT live
/// message: a switch's PSI on an RTP-framed input ([`frame_switch_psi`]),
/// and the datagrams an SRT output cuts an oversize RTP stream into
/// (`output_srt::KeepaliveGate::fit`). Six, not the seven of a raw-TS
/// datagram: the 12-byte RTP header and seven packets come to 1328 bytes,
/// past the 1316-byte live message an SRT output sends each item in. The
/// switch's PSI keeps to it so it never sets an SRT output re-numbering a
/// stream of six-packet datagrams it could relay as they came.
pub(crate) const EDGE_RTP_TS_PACKETS: usize = 6;

/// One RTP datagram of `ts` under the header fields given, as the flow
/// broadcast carries it, received with `template` and carrying
/// `sender_timestamp_us`. A sender timestamp is the sampler's per-datagram
/// clock sample, so only one datagram may carry each.
fn edge_rtp_datagram(
    ts: &[u8],
    payload_type: u8,
    seq: u16,
    timestamp: u32,
    ssrc: u32,
    template: &RtpPacket,
    sender_timestamp_us: Option<i64>,
) -> RtpPacket {
    let mut data = Vec::with_capacity(RTP_HEADER_MIN_SIZE + ts.len());
    data.extend_from_slice(&[0x80, payload_type & 0x7F]);
    data.extend_from_slice(&seq.to_be_bytes());
    data.extend_from_slice(&timestamp.to_be_bytes());
    data.extend_from_slice(&ssrc.to_be_bytes());
    data.extend_from_slice(ts);
    RtpPacket {
        data: Bytes::from(data),
        sequence_number: seq,
        rtp_timestamp: timestamp,
        recv_time_us: template.recv_time_us,
        is_raw_ts: false,
        upstream_seq: None,
        upstream_leg_id: None,
        sender_timestamp_us,
    }
}

/// Frame the PSI a switch injects ([`TsContinuityFixer::on_switch`], one
/// raw-TS item per packet) like `first`, the newly active input's first
/// datagram, which goes out right after it.
///
/// Raw TS when `first` is raw TS. When it is RTP, the PSI goes out as RTP
/// too — datagrams of up to [`EDGE_RTP_TS_PACKETS`] packets under `first`'s
/// SSRC, payload type and timestamp, numbered up to the one before
/// `first`'s, so a receiver sees them as the input's own stream running
/// into its first datagram. Those numbers are the input's datagrams just
/// before it, which never reached this flow's outputs while the input was
/// passive. Injected as raw TS, the PSI was the first datagram of the new
/// input on an RTP-framed flow, and an SRT output passes framing through:
/// a receiver that (re)connected then and settles its framing on the first
/// datagram it gets settled raw TS, and dropped every RTP datagram after.
///
/// An RTP `first` too short to hold a header injects nothing: raw PSI ahead
/// of RTP is the mix this exists to prevent, and the receiver takes the
/// PSI from the stream itself within a repetition interval.
pub fn frame_switch_psi(injected: Vec<RtpPacket>, first: &RtpPacket) -> Vec<RtpPacket> {
    if first.is_raw_ts || injected.is_empty() {
        return injected;
    }
    let header = &first.data;
    if header.len() < RTP_HEADER_MIN_SIZE || header[0] >> 6 != 2 {
        return Vec::new();
    }
    let payload_type = header[1] & 0x7F;
    let seq = u16::from_be_bytes([header[2], header[3]]);
    let timestamp = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    let ssrc = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
    let ts: Vec<u8> = injected.iter().flat_map(|p| p.data.iter().copied()).collect();
    let chunks: Vec<&[u8]> = ts.chunks(EDGE_RTP_TS_PACKETS * TS_PACKET_SIZE).collect();
    let n = chunks.len() as u16;
    chunks
        .into_iter()
        .zip(0u16..)
        .map(|(chunk, i)| {
            edge_rtp_datagram(chunk, payload_type, seq.wrapping_sub(n - i), timestamp, ssrc, first, None)
        })
        .collect()
}

/// The PSI a switch injects ([`TsContinuityFixer::on_switch`], one item per
/// packet) as raw-TS items of up to seven packets, under `first`'s
/// timestamp and receive time: for a flow whose framing `first`, the
/// datagram it goes out ahead of, is not in, where [`FlowFraming::conform`]
/// puts the PSI in the flow's framing with `first` — wrapped up to seven
/// packets to a datagram rather than one, or passed.
pub fn bundle_switch_psi(injected: Vec<RtpPacket>, first: &RtpPacket) -> Vec<RtpPacket> {
    super::packet::bundle_ts_packets(injected.into_iter().map(|p| p.data).collect())
        .into_iter()
        .map(|data| RtpPacket {
            data,
            sequence_number: 0,
            rtp_timestamp: first.rtp_timestamp,
            recv_time_us: first.recv_time_us,
            is_raw_ts: true,
            upstream_seq: None,
            upstream_leg_id: None,
            sender_timestamp_us: None,
        })
        .collect()
}

/// The one TS framing a flow's broadcast carries: the framing of the first
/// media datagram its fixer task forwards — RTP-wrapped or raw TS.
///
/// A multi-input flow may switch between an RTP-framed input and a raw-TS
/// one, and an output that passes framing through (SRT) would then carry
/// both on one connection; a receiver that settles its framing on the first
/// datagram it gets drops every datagram in the other. So a datagram in the
/// other framing is converted here, once, for every output: an RTP
/// datagram on a raw-TS flow loses its RTP header, and a raw-TS datagram on
/// an RTP-framed flow is wrapped in the flow's own RTP header — its own
/// SSRC and sequence numbers, one datagram for each raw-TS item of up to
/// [`TS_PACKETS_PER_ITEM`](super::packet::TS_PACKETS_PER_ITEM) (seven)
/// packets, the 1328-byte datagram an RTP output builds from raw TS. That
/// SSRC changes at the Take like any switch between two RTP inputs; it is
/// never interleaved with an input's. A flow whose inputs all share one
/// framing never converts anything.
///
/// The framing holds while any input of the flow carries it. An input's
/// removal that leaves none in it ([`Self::forget`]) — an RTP input
/// replaced by a raw-TS one in place, which adds the new input before it
/// removes the old, so the flow keeps running — lets the next media
/// datagram settle it again, so the flow goes out as its inputs now frame
/// it.
///
/// The idle keepalive (`flow::null_ts_packet`) is not conformed: it is raw
/// TS on every flow, which an SRT output holds back from an RTP-framed
/// stream (`output_srt::KeepaliveGate`) and an RTP output wraps itself.
pub struct FlowFraming {
    /// Whether the flow carries raw TS; `None` before its first media
    /// datagram.
    raw_ts: Option<bool>,
    /// Whether each input's last media datagram, active or passive, came
    /// raw TS: what an input's removal is told against.
    inputs: HashMap<String, bool>,
    /// The flow's own RTP header, for raw-TS datagrams on an RTP-framed
    /// flow.
    wrap: super::output_rtp::RtpWrapState,
}

impl FlowFraming {
    pub fn new() -> Self {
        Self { raw_ts: None, inputs: HashMap::new(), wrap: super::output_rtp::RtpWrapState::new() }
    }

    /// Note the framing of `input_id`'s datagram `pkt`, active or passive.
    /// NULL packets alone say nothing: a raw-TS datagram of them says
    /// nothing of how the input frames its media.
    pub fn note(&mut self, input_id: &str, pkt: &RtpPacket) {
        if !(pkt.is_raw_ts && is_null_ts_only(&pkt.data))
            && self.inputs.get(input_id) != Some(&pkt.is_raw_ts)
        {
            self.inputs.insert(input_id.to_string(), pkt.is_raw_ts);
        }
    }

    /// Note an active input's datagram, and take its framing for the
    /// flow's if the flow has none yet: `pkt`, and anything a switch
    /// injects ahead of it, is conformed. NULL packets alone settle
    /// nothing.
    pub fn observe(&mut self, input_id: &str, pkt: &RtpPacket) {
        self.note(input_id, pkt);
        if self.raw_ts.is_none() && !(pkt.is_raw_ts && is_null_ts_only(&pkt.data)) {
            self.raw_ts = Some(pkt.is_raw_ts);
        }
    }

    /// `input_id` has left the flow. When no input left carries the flow's
    /// framing, the next media datagram settles it again. Until 2026-10-31
    /// the framing held for the fixer task's life, which an in-place input
    /// replacement does not end: an RTP input replaced by a raw-TS SRT one
    /// went on going out wrapped in the flow's RTP header, which a raw-TS
    /// receiver set up for the new source cannot read.
    pub fn forget(&mut self, input_id: &str) {
        self.inputs.remove(input_id);
        if let Some(raw) = self.raw_ts
            && !self.inputs.values().any(|&r| r == raw)
        {
            self.raw_ts = None;
        }
    }

    /// Whether `pkt` goes out in the framing it came in.
    pub fn passes(&self, pkt: &RtpPacket) -> bool {
        self.raw_ts.is_none_or(|raw| raw == pkt.is_raw_ts)
    }

    /// Hand `pkt` to `emit` in the flow's framing: as it came when it is
    /// already in it (the only case on a flow whose inputs share one),
    /// otherwise stripped of its RTP header or wrapped in the flow's.
    pub fn conform(&mut self, pkt: RtpPacket, mut emit: impl FnMut(RtpPacket)) {
        match self.raw_ts {
            Some(true) if !pkt.is_raw_ts => {
                let start = pkt.data.len() - strip_rtp_header(&pkt).len();
                if start < pkt.data.len() {
                    emit(RtpPacket { data: pkt.data.slice(start..), is_raw_ts: true, ..pkt });
                }
            }
            Some(false) if pkt.is_raw_ts => {
                // One datagram for an item of up to seven packets, as an RTP
                // output wraps raw TS: every item an SRT input delivers
                // fits one, so its sender timestamp, the sampler's clock
                // sample for the whole item, stays with every PCR in it.
                // Cut six and one, the seventh packet's PCR went to the PLL
                // as a PCR sample beside the sender timestamps, and an RTP
                // output re-wrapping datagram for datagram sent the two
                // sizes alternately, which left its FEC groups unprotected.
                // A longer item (UDP can carry one) is cut into sevens; no
                // input gives such an item a sender timestamp.
                let mut sender_timestamp_us = pkt.sender_timestamp_us;
                let item = super::packet::TS_PACKETS_PER_ITEM * TS_PACKET_SIZE;
                for chunk in pkt.data.chunks(item) {
                    let header = self.wrap.build_header(pkt.rtp_timestamp);
                    let seq = u16::from_be_bytes([header[2], header[3]]);
                    let timestamp = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
                    let ssrc = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
                    emit(edge_rtp_datagram(
                        chunk,
                        header[1],
                        seq,
                        timestamp,
                        ssrc,
                        &pkt,
                        sender_timestamp_us.take(),
                    ));
                }
            }
            _ => emit(pkt),
        }
    }
}

/// The PCR_PID each valid PMT in force in `units` names (NULL PID — no PCR —
/// left out): the programs whose clock a switch to the input they were
/// cached from moves.
fn pcr_pids(units: &[Vec<[u8; TS_PACKET_SIZE]>]) -> Vec<u16> {
    let mut pids = Vec::new();
    for sec in units.iter().flat_map(|unit| tables_in_force(unit, 0x02)) {
        if sec.len() >= 16 {
            let pid = u16::from_be_bytes([sec[8], sec[9]]) & 0x1FFF;
            if pid != NULL_PID && !pids.contains(&pid) {
                pids.push(pid);
            }
        }
    }
    pids
}

/// Back-compat wrapper: bump the `version_number` by 1 modulo 32 and fix
/// the CRC. Retained for tests that want the historical
/// "increment-from-current" behaviour. The switch path stamps its PAT and
/// PMT units with `ts_pmt_edit::restamp_psi_unit` and the monotonic counter
/// instead.
#[cfg(test)]
fn bump_psi_version(pkt: &mut [u8; TS_PACKET_SIZE]) {
    if !ts_pusi(pkt) {
        return;
    }
    let pointer_field = pkt[4] as usize;
    let section_start = 5 + pointer_field;
    if section_start + 12 > TS_PACKET_SIZE {
        return;
    }
    let section_length =
        (((pkt[section_start + 1] & 0x0F) as usize) << 8) | (pkt[section_start + 2] as usize);
    let section_end = section_start + 3 + section_length;
    if section_end > TS_PACKET_SIZE || section_length < 9 {
        return;
    }
    let old_version = (pkt[section_start + 5] >> 1) & 0x1F;
    set_psi_version(pkt, (old_version + 1) & 0x1F);
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Test helpers ────────────────────────────────────────────────────

    /// Build a 188-byte TS packet with payload, given PID and CC.
    fn build_ts_packet(pid: u16, cc: u8) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = ((pid >> 8) as u8) & 0x1F;
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x10 | (cc & 0x0F); // AFC=01 (payload only), CC
        pkt
    }

    /// Build a synthetic PAT TS packet.
    fn build_pat(programs: &[(u16, u16)], cc: u8) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40; // PUSI=1, PID=0
        pkt[2] = 0x00;
        pkt[3] = 0x10 | (cc & 0x0F);
        pkt[4] = 0x00; // pointer_field
        let section_length = 5 + 4 * programs.len() + 4;
        pkt[5] = 0x00; // table_id = PAT
        pkt[6] = 0xB0 | (((section_length >> 8) as u8) & 0x0F);
        pkt[7] = (section_length & 0xFF) as u8;
        pkt[8] = 0x00;
        pkt[9] = 0x01;
        pkt[10] = 0xC1;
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
        let crc = mpeg2_crc32(&pkt[5..pos]);
        pkt[pos] = (crc >> 24) as u8;
        pkt[pos + 1] = (crc >> 16) as u8;
        pkt[pos + 2] = (crc >> 8) as u8;
        pkt[pos + 3] = crc as u8;
        pkt
    }

    /// Build a synthetic PMT TS packet.
    fn build_pmt(pmt_pid: u16, streams: &[(u8, u16)], cc: u8) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40 | (((pmt_pid >> 8) as u8) & 0x1F); // PUSI=1
        pkt[2] = (pmt_pid & 0xFF) as u8;
        pkt[3] = 0x10 | (cc & 0x0F);
        pkt[4] = 0x00; // pointer_field
        let pcr_pid = streams.first().map(|(_, p)| *p).unwrap_or(0x1FFF);
        let section_length = 9 + 5 * streams.len() + 4;
        pkt[5] = 0x02; // table_id = PMT
        pkt[6] = 0xB0 | (((section_length >> 8) & 0x0F) as u8);
        pkt[7] = (section_length & 0xFF) as u8;
        pkt[8] = 0x00;
        pkt[9] = 0x01;
        pkt[10] = 0xC1;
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
        // A real PMT carries a CRC_32; the switch cache only keeps PMTs
        // whose CRC verifies.
        let crc = mpeg2_crc32(&pkt[5..pos]);
        pkt[pos..pos + 4].copy_from_slice(&crc.to_be_bytes());
        pkt
    }

    fn make_rtp_packet(ts_data: &[u8]) -> RtpPacket {
        RtpPacket {
            data: Bytes::copy_from_slice(ts_data),
            sequence_number: 0,
            rtp_timestamp: 0,
            recv_time_us: 0,
            is_raw_ts: true,
            upstream_seq: None,
            upstream_leg_id: None,
            sender_timestamp_us: None,
        }
    }

    // ── Tests ───────────────────────────────────────────────────────────

    /// A PMT spanning two packets is cached as a whole unit and injected
    /// complete, with the monotonic version stamped into the section (whose
    /// CRC lives in the second packet) — it used to inject the first packet
    /// alone, which no receiver can use.
    #[test]
    fn on_switch_injects_a_two_packet_pmt_whole_and_stamped() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, two_packet_pmt};
        let (sec, _) = two_packet_pmt(1, 0);
        let pmt = packetize_sections(0x40, &[&sec], 0);
        let mut data = pat_packet(&[(1, 0x40)], 0, 0).to_vec();
        data.extend_from_slice(&pmt[0]);
        data.extend_from_slice(&pmt[1]);
        let mut fixer = TsContinuityFixer::new();
        fixer.observe_passive("b", &make_rtp_packet(&data));
        let injected = fixer.on_switch("b");
        assert_eq!(injected.len(), 3, "PAT + both PMT packets");
        let mut asm = SectionAssembler::new();
        let mut secs = Vec::new();
        for p in &injected[1..] {
            secs.extend(asm.push_packet(&p.data).map(|s| s.to_vec()));
        }
        assert_eq!(secs.len(), 1);
        assert_eq!((secs[0][5] >> 1) & 0x1F, 1, "stamped");
        assert_eq!(mpeg2_crc32(&secs[0]), 0, "valid CRC");
    }

    /// A CC gap that aborts a later unit mid-way must not replace the last
    /// good cached unit: the fixer used to cache [PUSI, gapped
    /// continuation] as soon as the assembler stopped being in flight, and
    /// the next switch injected that truncated, unstampable PMT.
    #[test]
    fn a_unit_aborted_by_a_cc_gap_does_not_replace_the_cached_pmt() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        // A PMT spanning three packets.
        let descs: Vec<Vec<u8>> =
            (0..30u8).map(|i| vec![0x0A, 0x04, b'e', b'n', b'a' + i % 26, 0, 0x52, 0x01, i]).collect();
        let es: Vec<(u8, u16, &[u8])> =
            descs.iter().enumerate().map(|(i, d)| (0x06, 0x200 + i as u16, d.as_slice())).collect();
        let sec = pmt_section(1, 0, 0x200, &[], &es);
        let good = packetize_sections(0x40, &[&sec], 0);
        assert_eq!(good.len(), 3);
        // The next repetition loses its middle packet: P1 (CC 3), P3 (CC 5).
        let later = packetize_sections(0x40, &[&sec], 3);
        let mut data = pat_packet(&[(1, 0x40)], 0, 0).to_vec();
        for p in [good[0], good[1], good[2], later[0], later[2]] {
            data.extend_from_slice(&p);
        }
        let mut fixer = TsContinuityFixer::new();
        fixer.observe_passive("b", &make_rtp_packet(&data));
        let injected = fixer.on_switch("b");
        assert_eq!(injected.len(), 4, "PAT + the good three-packet PMT");
        let mut asm = SectionAssembler::new();
        let mut secs = Vec::new();
        for p in &injected[1..] {
            secs.extend(asm.push_packet(&p.data).map(|s| s.to_vec()));
        }
        assert_eq!(secs.len(), 1, "the injected unit reassembles");
        assert_eq!(mpeg2_crc32(&secs[0]), 0, "valid CRC");
        assert_eq!((secs[0][5] >> 1) & 0x1F, 1, "and is stamped");
    }

    /// A unit whose PMT is complete in its first packet but whose next
    /// section (a long private table) loses a packet: the unit is aborted
    /// as a whole and the last good one stays cached. Committing it would
    /// have cached [PUSI, gapped continuation], which the switch then
    /// injected unstamped and unreassemblable.
    #[test]
    fn a_unit_aborted_after_its_pmt_completed_is_not_cached() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[]), (0x0F, 0x101, &[])]);
        // A long-form private section (table 0xC1) spanning into two more
        // packets.
        let len = 5 + 400 + 4;
        let mut private = vec![0xC1, 0xB0 | (len >> 8) as u8, len as u8, 0, 1, 0xC1, 0, 0];
        private.resize(3 + len - 4, 0x5A);
        let crc = mpeg2_crc32(&private);
        private.extend_from_slice(&crc.to_be_bytes());
        let good = packetize_sections(0x40, &[&pmt, &private], 0);
        assert_eq!(good.len(), 3);
        let later = packetize_sections(0x40, &[&pmt, &private], 3);
        let mut data = pat_packet(&[(1, 0x40)], 0, 0).to_vec();
        for p in [good[0], good[1], good[2], later[0], later[2]] {
            data.extend_from_slice(&p);
        }
        let mut fixer = TsContinuityFixer::new();
        fixer.observe_passive("b", &make_rtp_packet(&data));
        let injected = fixer.on_switch("b");
        assert_eq!(injected.len(), 4, "PAT + the good three-packet unit");
        let mut asm = SectionAssembler::new();
        let mut tables = Vec::new();
        for p in &injected[1..] {
            tables.extend(asm.push_packet(&p.data).map(|s| s[0]));
        }
        assert_eq!(tables, vec![0x02, 0xC1]);
    }

    /// A PMT that ends in the next unit's PUSI packet, before its
    /// pointer_field target, belongs to the unit it started in: both
    /// packets are cached as one unit (the rule `PsiUnitStage` applies).
    /// Clearing the unit at every PUSI kept only the second packet — the
    /// tail of the program's PMT, which the switch could not inject.
    #[test]
    fn a_pmt_finishing_in_the_next_pointer_tail_is_cached_whole() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let a = pmt_section(1, 0, 0x100, &[0u8; 170], &[(0x1B, 0x100, &[])]);
        let b = pmt_section(2, 0, 0x200, &[], &[(0x0F, 0x201, &[])]);
        let pkts = packetize_sections(0x31, &[&a, &b], 0);
        assert_eq!(pkts.len(), 2);
        assert!(ts_pusi(&pkts[1]) && pkts[1][4] > 0, "tail before the pointer");
        let mut data = pat_packet(&[(1, 0x31)], 0, 0).to_vec();
        data.extend_from_slice(&pkts[0]);
        data.extend_from_slice(&pkts[1]);
        let mut fixer = TsContinuityFixer::new();
        fixer.observe_passive("b", &make_rtp_packet(&data));
        let injected = fixer.on_switch("b");
        assert_eq!(injected.len(), 3, "PAT + both packets of the unit");
        let mut asm = SectionAssembler::new();
        let mut programs = Vec::new();
        for p in &injected[1..] {
            for sec in asm.push_packet(&p.data) {
                assert_eq!(mpeg2_crc32(sec), 0);
                programs.push(u16::from_be_bytes([sec[3], sec[4]]));
            }
        }
        assert_eq!(programs, vec![1, 2]);
    }

    /// A PMT whose CRC does not verify must not replace the cached one
    /// either: the switch re-stamps the cached PMT's version, which
    /// recomputes its CRC, so a damaged PMT would go out looking valid.
    #[test]
    fn a_pmt_failing_its_crc_does_not_replace_the_cached_pmt() {
        let good = build_pmt(0x1000, &[(0x1B, 0x100), (0x0F, 0x101)], 0);
        let mut bad = build_pmt(0x1000, &[(0x1B, 0x100), (0x0F, 0x101)], 1);
        bad[22] = 0x03; // the audio stream_type, CRC left as it was
        let mut data = build_pat(&[(1, 0x1000)], 0).to_vec();
        data.extend_from_slice(&good);
        data.extend_from_slice(&bad);
        let mut fixer = TsContinuityFixer::new();
        fixer.observe_passive("b", &make_rtp_packet(&data));
        let injected = fixer.on_switch("b");
        assert_eq!(injected.len(), 2);
        let pmt = &injected[1].data;
        assert_eq!(pmt[22], 0x0F, "the last good PMT is injected");
        assert!(verify_psi_crc(pmt, 5));
    }

    /// VH1.ts: the pointer target on the PMT PID is a short-form 0xC0
    /// section; the PMT sits at offset 29. The phantom PMT injected on a
    /// switch used to be "stamped" at the pointer target — a data byte and
    /// the last four bytes of the 0xC0 table overwritten, the real PMT's
    /// version never bumped, defeating the re-parse the fixer exists for.
    #[test]
    fn on_switch_stamps_the_pmt_behind_a_private_section() {
        use crate::engine::ts_test_fixtures::{vh1_pat_packet, vh1_pmt_packet, VH1_PMT_OFFSET};
        let mut fixer = TsContinuityFixer::new();
        let pmt = vh1_pmt_packet();
        let mut data = vh1_pat_packet().to_vec();
        data.extend_from_slice(&pmt);
        fixer.observe_passive("b", &make_rtp_packet(&data));
        let injected = fixer.on_switch("b");
        assert_eq!(injected.len(), 2);
        let out = &injected[1].data;
        assert_eq!(&out[..VH1_PMT_OFFSET], &pmt[..VH1_PMT_OFFSET], "0xC0 section untouched");
        let old_v = (pmt[VH1_PMT_OFFSET + 5] >> 1) & 0x1F;
        let new_v = (out[VH1_PMT_OFFSET + 5] >> 1) & 0x1F;
        assert_eq!(new_v, 1, "monotonic stamp (was {old_v})");
        assert!(verify_psi_crc(out, VH1_PMT_OFFSET), "PMT CRC valid");
    }

    #[test]
    fn no_switch_returns_none() {
        let mut fixer = TsContinuityFixer::new();
        let ts = build_ts_packet(0x100, 0);
        let pkt = make_rtp_packet(&ts);
        assert!(matches!(fixer.process_packet("a", &pkt), ProcessResult::Unchanged));
    }

    #[test]
    fn cc_passes_through_after_switch() {
        let mut fixer = TsContinuityFixer::new();

        // Simulate input A: PID 0x100, CC=5,6,7
        for cc in 5..=7u8 {
            let ts = build_ts_packet(0x100, cc);
            fixer.process_packet("a", &make_rtp_packet(&ts));
        }

        // Switch to input B.
        let _ = fixer.on_switch("b");

        // Input B sends PID 0x100 with CC=0 (its own sequence). It passes
        // through with its original CC, creating a CC jump (7 → 0) that
        // the receiver detects as packet loss and handles by
        // flushing/resyncing.
        let pkt = make_rtp_packet(&build_ts_packet(0x100, 0));
        let result = fixer.process_packet("b", &pkt).forwarded(&pkt);
        assert_eq!(ts_cc(&result[0..TS_PACKET_SIZE]), 0);

        // Second packet maintains continuity within B's sequence.
        let pkt = make_rtp_packet(&build_ts_packet(0x100, 1));
        let result = fixer.process_packet("b", &pkt).forwarded(&pkt);
        assert_eq!(ts_cc(&result[0..TS_PACKET_SIZE]), 1);
    }

    #[test]
    fn cc_continuity_within_input_after_switch() {
        let mut fixer = TsContinuityFixer::new();

        let ts = build_ts_packet(0x100, 14);
        fixer.process_packet("a", &make_rtp_packet(&ts));

        let _ = fixer.on_switch("b");

        // Input B: CC wraps around within its own sequence.
        let pkt1 = make_rtp_packet(&build_ts_packet(0x100, 14));
        let result1 = fixer.process_packet("b", &pkt1).forwarded(&pkt1);
        assert_eq!(ts_cc(&result1[..TS_PACKET_SIZE]), 14);

        let pkt2 = make_rtp_packet(&build_ts_packet(0x100, 15));
        let result2 = fixer.process_packet("b", &pkt2).forwarded(&pkt2);
        assert_eq!(ts_cc(&result2[..TS_PACKET_SIZE]), 15);

        let pkt3 = make_rtp_packet(&build_ts_packet(0x100, 0));
        let result3 = fixer.process_packet("b", &pkt3).forwarded(&pkt3);
        assert_eq!(ts_cc(&result3[..TS_PACKET_SIZE]), 0); // wraps
    }

    /// A switch shows as one CC jump on every PID the two inputs share: the
    /// new input's first packet on each goes out with its own CC.
    #[test]
    fn a_switch_shows_as_one_cc_jump_per_pid() {
        let mut fixer = TsContinuityFixer::new();

        // Input A: two PIDs.
        fixer.process_packet("a", &make_rtp_packet(&build_ts_packet(0x100, 5)));
        fixer.process_packet("a", &make_rtp_packet(&build_ts_packet(0x200, 10)));

        let _ = fixer.on_switch("b");

        // Input B starts both PIDs at 0: 5 → 0 and 10 → 0.
        for pid in [0x100, 0x200] {
            let pkt = make_rtp_packet(&build_ts_packet(pid, 0));
            let out = fixer.process_packet("b", &pkt).forwarded(&pkt);
            assert_eq!(ts_cc(&out[..TS_PACKET_SIZE]), 0, "PID {pid:#x}");
        }
    }

    #[test]
    fn pat_pmt_cached_from_passive_input() {
        let mut fixer = TsContinuityFixer::new();

        // Active input sends some data first.
        let ts = build_ts_packet(0x100, 0);
        fixer.process_packet("a", &make_rtp_packet(&ts));

        // Passive input sends PAT + PMT.
        let pat = build_pat(&[(1, 0x1000)], 0);
        let pmt = build_pmt(0x1000, &[(0x1B, 0x100)], 0);

        let mut passive_data = Vec::new();
        passive_data.extend_from_slice(&pat);
        passive_data.extend_from_slice(&pmt);
        fixer.observe_passive("b", &make_rtp_packet(&passive_data));

        let psi = fixer.input_psi.get("b").unwrap();
        assert!(psi.cached_pat.is_some());
        assert!(psi.cached_pmts.contains_key(&0x1000));
    }

    #[test]
    fn on_switch_injects_pat_and_pmts() {
        let mut fixer = TsContinuityFixer::new();

        // Feed PAT + PMT through passive input B.
        let pat = build_pat(&[(1, 0x1000)], 0);
        let pmt = build_pmt(0x1000, &[(0x1B, 0x100)], 0);
        let mut psi_data = Vec::new();
        psi_data.extend_from_slice(&pat);
        psi_data.extend_from_slice(&pmt);
        fixer.observe_passive("b", &make_rtp_packet(&psi_data));

        // Feed some data through active input A.
        fixer.process_packet("a", &make_rtp_packet(&build_ts_packet(0x100, 0)));

        // Switch to B.
        let injected = fixer.on_switch("b");

        // Should get PAT + PMT from input B (with original CC, no rewrite).
        assert_eq!(injected.len(), 2, "expected PAT + PMT injection");
        assert_eq!(ts_pid(&injected[0].data), PAT_PID);
        assert_eq!(ts_pid(&injected[1].data), 0x1000);
    }

    #[test]
    fn pat_injected_from_new_input_not_old() {
        let mut fixer = TsContinuityFixer::new();

        // Input A uses PMT PID 0x1000.
        let pat_a = build_pat(&[(1, 0x1000)], 0);
        fixer.process_packet("a", &make_rtp_packet(&pat_a));

        // Input B uses PMT PID 0x1100 (different PID structure).
        let pat_b = build_pat(&[(1, 0x1100)], 0);
        fixer.observe_passive("b", &make_rtp_packet(&pat_b));

        // Switch to B — should inject B's PAT (with PMT PID 0x1100).
        let injected = fixer.on_switch("b");
        assert!(!injected.is_empty(), "should inject at least PAT");

        let pmt_pids = parse_pat_pmt_pids(&injected[0].data);
        assert_eq!(pmt_pids, vec![0x1100], "injected PAT should reference new input's PMT PID");
    }

    #[test]
    fn switch_with_no_cached_psi() {
        let mut fixer = TsContinuityFixer::new();

        let ts = build_ts_packet(0x100, 0);
        fixer.process_packet("a", &make_rtp_packet(&ts));

        // Switch to B — no PSI cached.
        let injected = fixer.on_switch("b");
        assert!(injected.is_empty(), "should inject nothing when no PSI cached for new input");
    }

    #[test]
    fn multiple_pmts_injected_on_switch() {
        let mut fixer = TsContinuityFixer::new();

        let pat = build_pat(&[(1, 0x1000), (2, 0x1001)], 0);
        let pmt1 = build_pmt(0x1000, &[(0x1B, 0x100)], 0);
        let pmt2 = build_pmt(0x1001, &[(0x0F, 0x200)], 0);

        let mut psi_data = Vec::new();
        psi_data.extend_from_slice(&pat);
        psi_data.extend_from_slice(&pmt1);
        psi_data.extend_from_slice(&pmt2);
        fixer.observe_passive("b", &make_rtp_packet(&psi_data));

        fixer.process_packet("a", &make_rtp_packet(&build_ts_packet(0x100, 0)));

        let injected = fixer.on_switch("b");
        assert_eq!(injected.len(), 3, "expected PAT + 2 PMTs");
        assert_eq!(ts_pid(&injected[0].data), PAT_PID);
        let mut pmt_pids: Vec<u16> = injected[1..].iter().map(|p| ts_pid(&p.data)).collect();
        pmt_pids.sort();
        assert_eq!(pmt_pids, vec![0x1000, 0x1001]);
    }

    #[test]
    fn multiple_switches_pass_each_inputs_cc_through() {
        let mut fixer = TsContinuityFixer::new();

        // Input A: PID 0x100, CC=0..4
        for cc in 0..=4u8 {
            fixer.process_packet("a", &make_rtp_packet(&build_ts_packet(0x100, cc)));
        }

        // Switch to B — B's CC passes through.
        let _ = fixer.on_switch("b");
        let pkt = make_rtp_packet(&build_ts_packet(0x100, 10));
        let result = fixer.process_packet("b", &pkt).forwarded(&pkt);
        assert_eq!(ts_cc(&result[..TS_PACKET_SIZE]), 10);

        let pkt = make_rtp_packet(&build_ts_packet(0x100, 11));
        let result = fixer.process_packet("b", &pkt).forwarded(&pkt);
        assert_eq!(ts_cc(&result[..TS_PACKET_SIZE]), 11);

        // Switch back to A — A's CC passes through.
        let _ = fixer.on_switch("a");
        let pkt = make_rtp_packet(&build_ts_packet(0x100, 0));
        let result = fixer.process_packet("a", &pkt).forwarded(&pkt);
        assert_eq!(ts_cc(&result[..TS_PACKET_SIZE]), 0);
    }

    #[test]
    fn multi_packet_datagram() {
        let mut fixer = TsContinuityFixer::new();

        // Input A: 3 packets for PID 0x100, CC=10,11,12
        let mut data = Vec::new();
        for cc in 10..=12u8 {
            data.extend_from_slice(&build_ts_packet(0x100, cc));
        }
        fixer.process_packet("a", &make_rtp_packet(&data));

        let _ = fixer.on_switch("b");

        // Input B: 3 packets in one datagram. CC passes through.
        let mut data_b = Vec::new();
        for cc in 0..=2u8 {
            data_b.extend_from_slice(&build_ts_packet(0x100, cc));
        }
        let pkt_b = make_rtp_packet(&data_b);
        let result = fixer.process_packet("b", &pkt_b).forwarded(&pkt_b);

        for (i, expected_cc) in [0u8, 1, 2].iter().enumerate() {
            let pkt = &result[i * TS_PACKET_SIZE..(i + 1) * TS_PACKET_SIZE];
            assert_eq!(ts_cc(pkt), *expected_cc, "packet {i} CC mismatch");
        }
    }

    #[test]
    fn rtp_wrapped_packet_preserved() {
        let mut fixer = TsContinuityFixer::new();

        // Build an RTP-wrapped TS packet.
        let mut rtp_data = vec![0u8; RTP_HEADER_MIN_SIZE];
        rtp_data[0] = 0x80;
        rtp_data[1] = 33;
        let ts = build_ts_packet(0x100, 5);
        rtp_data.extend_from_slice(&ts);

        let pkt = RtpPacket {
            data: Bytes::from(rtp_data.clone()),
            sequence_number: 42,
            rtp_timestamp: 1000,
            recv_time_us: 500,
            is_raw_ts: false,
            upstream_seq: None,
            upstream_leg_id: None,
            sender_timestamp_us: None,
        };

        assert!(matches!(fixer.process_packet("a", &pkt), ProcessResult::Unchanged));

        let _ = fixer.on_switch("b");

        // New packet from input B, RTP-wrapped, carrying the PCR that takes
        // the switch's DI: the bit is written at the RTP header's length
        // plus the TS packet's offset.
        let mut rtp_data2 = vec![0u8; RTP_HEADER_MIN_SIZE];
        rtp_data2[0] = 0x80;
        rtp_data2[1] = 33;
        rtp_data2[2..12].copy_from_slice(&[0x12, 0x34, 0, 0, 0x07, 0xD0, 0xDE, 0xAD, 0xBE, 0xEF]);
        let ts2 = build_pcr_packet(0x100, 0, 27_000_000);
        rtp_data2.extend_from_slice(&ts2);

        let pkt2 = RtpPacket {
            data: Bytes::from(rtp_data2),
            sequence_number: 100,
            rtp_timestamp: 2000,
            recv_time_us: 600,
            is_raw_ts: false,
            upstream_seq: None,
            upstream_leg_id: None,
            sender_timestamp_us: None,
        };

        let result = fixer.process_packet("b", &pkt2).unwrap_rewritten();
        // RTP header should be preserved byte for byte.
        assert_eq!(&result[..RTP_HEADER_MIN_SIZE], &pkt2.data[..RTP_HEADER_MIN_SIZE]);
        let ts_start = RTP_HEADER_MIN_SIZE;
        let ts_out = &result[ts_start..ts_start + TS_PACKET_SIZE];
        assert!(ts_discontinuity_indicator(ts_out), "DI on the PCR");
        // CC passes through from the new input.
        assert_eq!(ts_cc(ts_out), 0);
        // Nothing but the DI bit changed.
        let mut expected = pkt2.data.to_vec();
        expected[ts_start + 5] |= 0x80;
        assert_eq!(&result[..], &expected[..]);
    }

    #[test]
    fn new_pid_after_switch_gets_natural_cc() {
        let mut fixer = TsContinuityFixer::new();

        let ts = build_ts_packet(0x100, 3);
        fixer.process_packet("a", &make_rtp_packet(&ts));

        let _ = fixer.on_switch("b");

        // Input B has PID 0x200. CC passes through.
        let pkt = make_rtp_packet(&build_ts_packet(0x200, 7));
        let result = fixer.process_packet("b", &pkt).forwarded(&pkt);
        assert_eq!(ts_cc(&result[..TS_PACKET_SIZE]), 7);
    }

    #[test]
    fn all_pids_forwarded_immediately_after_switch() {
        let mut fixer = TsContinuityFixer::new();

        // Feed PAT + PMT declaring video PID 0x100 and audio PID 0x101.
        let pat = build_pat(&[(1, 0x1000)], 0);
        fixer.process_packet("a", &make_rtp_packet(&pat));
        let pmt = build_pmt(0x1000, &[(0x1B, 0x100), (0x0F, 0x101)], 0);
        fixer.process_packet("a", &make_rtp_packet(&pmt));

        for cc in 0..3u8 {
            fixer.process_packet("a", &make_rtp_packet(&build_ts_packet(0x100, cc)));
            fixer.process_packet("a", &make_rtp_packet(&build_ts_packet(0x101, cc)));
        }

        let _ = fixer.on_switch("b");

        // Video packet passes through immediately — no keyframe wait.
        let v = make_rtp_packet(&build_ts_packet(0x100, 0));
        let result = fixer.process_packet("b", &v).forwarded(&v);
        assert_eq!(ts_pid(&result[..TS_PACKET_SIZE]), 0x100);

        // Audio packet also passes through immediately.
        let a = make_rtp_packet(&build_ts_packet(0x101, 0));
        let result = fixer.process_packet("b", &a).forwarded(&a);
        assert_eq!(ts_pid(&result[..TS_PACKET_SIZE]), 0x101);
    }

    // ── PSI version bump tests ─────────────────────────────────────────

    #[test]
    fn bump_psi_version_increments_and_fixes_crc() {
        let mut pat = build_pat(&[(1, 0x1000)], 0);
        // Original version is 0 (set in build_pat: byte 10 = 0xC1 → version 0).
        let orig_version = (pat[10] >> 1) & 0x1F;
        assert_eq!(orig_version, 0);

        bump_psi_version(&mut pat);

        let new_version = (pat[10] >> 1) & 0x1F;
        assert_eq!(new_version, 1, "version should be bumped to 1");

        // CRC should be valid (mpeg2_crc32 over full section = 0).
        let section_length = (((pat[6] & 0x0F) as usize) << 8) | (pat[7] as usize);
        let section_end = 5 + 3 + section_length; // pointer_field(1) + table_id(1) + 2 + section_length
        let crc_check = mpeg2_crc32(&pat[5..section_end]);
        assert_eq!(crc_check, 0, "CRC should be valid after version bump");
    }

    #[test]
    fn injected_psi_has_bumped_version() {
        let mut fixer = TsContinuityFixer::new();

        // Input B has PAT + PMT with version 0.
        let pat = build_pat(&[(1, 0x1000)], 0);
        let pmt = build_pmt(0x1000, &[(0x1B, 0x100)], 0);
        let mut psi_data = Vec::new();
        psi_data.extend_from_slice(&pat);
        psi_data.extend_from_slice(&pmt);
        fixer.observe_passive("b", &make_rtp_packet(&psi_data));

        fixer.process_packet("a", &make_rtp_packet(&build_ts_packet(0x100, 0)));

        let injected = fixer.on_switch("b");
        assert_eq!(injected.len(), 2);

        // PAT version should be bumped from 0 to 1.
        let pat_version = (injected[0].data[10] >> 1) & 0x1F;
        assert_eq!(pat_version, 1, "injected PAT should have bumped version");

        // PMT version should also be bumped from 0 to 1.
        // PMT has PUSI=1, pointer_field=0, so version is also at byte 10.
        let pmt_version = (injected[1].data[10] >> 1) & 0x1F;
        assert_eq!(pmt_version, 1, "injected PMT should have bumped version");
    }

    #[test]
    fn version_bump_wraps_at_31() {
        // Build PAT with version 31 (max 5-bit value).
        let mut pat = build_pat(&[(1, 0x1000)], 0);
        pat[10] = (pat[10] & 0xC1) | (31 << 1); // set version to 31
        // Fix CRC after manual version change.
        let section_length = (((pat[6] & 0x0F) as usize) << 8) | (pat[7] as usize);
        let section_end = 5 + 3 + section_length;
        let crc = mpeg2_crc32(&pat[5..section_end - 4]);
        pat[section_end - 4] = (crc >> 24) as u8;
        pat[section_end - 3] = (crc >> 16) as u8;
        pat[section_end - 2] = (crc >> 8) as u8;
        pat[section_end - 1] = crc as u8;

        bump_psi_version(&mut pat);
        let new_version = (pat[10] >> 1) & 0x1F;
        assert_eq!(new_version, 0, "version should wrap from 31 to 0");
    }

    /// Regression: two different inputs' cached PSI that both carry the
    /// same natural `version_number` (both 0, which is the case for every
    /// ffmpeg/srt-live-transmit-generated stream we test against) used to
    /// both bump to `version = 1`. After a `A → B → A` round-trip, the
    /// second phantom looked identical to the first and ffplay silently
    /// kept using B's PMT for A's stream — losing audio permanently.
    ///
    /// With the monotonic counter, consecutive switches always produce
    /// distinct version numbers even when the cached starting values
    /// collide.
    #[test]
    fn monotonic_version_differs_across_consecutive_switches() {
        let mut fixer = TsContinuityFixer::new();

        // Both inputs observe a PAT with natural version=0.
        let pat = build_pat(&[(1, 0x1000)], 0);
        let pmt = build_pmt(0x1000, &[(0x1B, 0x100)], 0);
        let mut psi_data = Vec::new();
        psi_data.extend_from_slice(&pat);
        psi_data.extend_from_slice(&pmt);
        fixer.observe_passive("a", &make_rtp_packet(&psi_data));
        fixer.observe_passive("b", &make_rtp_packet(&psi_data));

        // Drive a packet through the active input first.
        fixer.process_packet("a", &make_rtp_packet(&build_ts_packet(0x100, 0)));

        // First switch: a → b. Phantom PAT should carry version=1.
        let injected = fixer.on_switch("b");
        assert!(!injected.is_empty(), "first switch should inject PSI");
        let v1 = (injected[0].data[10] >> 1) & 0x1F;
        assert_eq!(v1, 1, "first phantom PAT version");

        // Second switch: b → a. Under the old +1 scheme both phantoms
        // would be version=1 — receivers ignored the second one. With the
        // monotonic counter, the second switch must produce a DIFFERENT
        // version so receivers always re-parse.
        let injected = fixer.on_switch("a");
        assert!(!injected.is_empty(), "second switch should inject PSI");
        let v2 = (injected[0].data[10] >> 1) & 0x1F;
        assert_ne!(
            v2, v1,
            "consecutive-switch phantom PATs must carry different version_numbers"
        );
        assert_eq!(v2, 2, "monotonic counter advances by 1 per switch");

        // Third switch back to b. Still distinct from the prior two.
        let injected = fixer.on_switch("b");
        let v3 = (injected[0].data[10] >> 1) & 0x1F;
        assert_ne!(v3, v2);
        assert_ne!(v3, v1);
        assert_eq!(v3, 3);

        // Every PMT emitted in a given switch shares the same monotonic
        // stamp as the PAT — one coherent version per switch event.
        assert_eq!(
            (injected[1].data[10] >> 1) & 0x1F,
            v3,
            "PMT must carry the same monotonic version as the PAT from the same switch",
        );
    }

    /// Switching through an input that has no cached PSI (a "dead"
    /// source with nothing feeding it) must still advance the monotonic
    /// counter. Otherwise `live → dead → live` would emit two phantoms
    /// with the same version stamp — exactly the collision this fix
    /// exists to prevent.
    #[test]
    fn dead_input_still_advances_monotonic_counter() {
        let mut fixer = TsContinuityFixer::new();

        // Only input "a" ever observes PSI. Inputs "dead1" and "dead2"
        // are never cached.
        let pat = build_pat(&[(1, 0x1000)], 0);
        let pmt = build_pmt(0x1000, &[(0x1B, 0x100)], 0);
        let mut psi_data = Vec::new();
        psi_data.extend_from_slice(&pat);
        psi_data.extend_from_slice(&pmt);
        fixer.observe_passive("a", &make_rtp_packet(&psi_data));

        // Trigger first switch.
        fixer.process_packet("a", &make_rtp_packet(&build_ts_packet(0x100, 0)));

        // a → dead1: no phantom (no cache) but counter should bump.
        let injected = fixer.on_switch("dead1");
        assert!(injected.is_empty(), "no cached PSI → no phantom");

        // dead1 → a: phantom stamped with the NEXT version, not a stale
        // reuse of the previous "a" session's stamp.
        let injected = fixer.on_switch("a");
        assert!(!injected.is_empty());
        let v1 = (injected[0].data[10] >> 1) & 0x1F;
        assert_eq!(v1, 2, "counter advanced twice: once for dead1, once for a");

        // a → dead2: again, counter bumps even with empty phantom.
        let injected = fixer.on_switch("dead2");
        assert!(injected.is_empty());

        // dead2 → a: fourth bump, distinct from v1.
        let injected = fixer.on_switch("a");
        let v2 = (injected[0].data[10] >> 1) & 0x1F;
        assert_ne!(v2, v1, "returning to 'a' after a dead detour must use a fresh version");
        assert_eq!(v2, 4);
    }

    /// The monotonic counter wraps at 32 without going stale: after 32
    /// bumps we're back at 0 but the next switch still produces a value
    /// different from the *immediately previous* switch, which is what
    /// receivers care about.
    #[test]
    fn monotonic_version_wraps_cleanly_and_stays_distinct() {
        let mut fixer = TsContinuityFixer::new();
        let pat = build_pat(&[(1, 0x1000)], 0);
        let pmt = build_pmt(0x1000, &[(0x1B, 0x100)], 0);
        let mut psi_data = Vec::new();
        psi_data.extend_from_slice(&pat);
        psi_data.extend_from_slice(&pmt);
        fixer.observe_passive("x", &make_rtp_packet(&psi_data));

        let mut prev: Option<u8> = None;
        for i in 1..=33u32 {
            let injected = fixer.on_switch("x");
            assert!(!injected.is_empty());
            let v = (injected[0].data[10] >> 1) & 0x1F;
            if let Some(p) = prev {
                assert_ne!(v, p, "switch #{i}: version must differ from previous");
            }
            prev = Some(v);
        }
        // After 33 switches the counter has wrapped (started at 0, bumped
        // to 1..=32 mod 32 = 0 on the 32nd bump, then to 1 on the 33rd).
        assert_eq!(prev, Some(1));
    }

    // ── The active input's own PSI after a switch (edge#212) ─────────────

    /// The version and CRC check of the one section starting at the pointer
    /// target of a forwarded PSI packet.
    fn psi_version_of(pkt: &[u8]) -> (u8, bool) {
        let at = 5 + pkt[4] as usize;
        ((pkt[at + 5] >> 1) & 0x1F, verify_psi_crc(pkt, at))
    }

    /// `pkt` restamped with `version`, its CRC recomputed: a source's own PSI
    /// at a version of its own.
    fn at_version(mut pkt: [u8; TS_PACKET_SIZE], version: u8) -> [u8; TS_PACKET_SIZE] {
        set_psi_version(&mut pkt, version);
        pkt
    }

    /// Two inputs whose PAT / PMT both carry version 0: A active, B passive.
    fn two_inputs() -> (TsContinuityFixer, [u8; TS_PACKET_SIZE], [u8; TS_PACKET_SIZE]) {
        let mut fixer = TsContinuityFixer::new();
        let pat = build_pat(&[(1, 0x1000)], 0);
        let pmt = build_pmt(0x1000, &[(0x1B, 0x100)], 0);
        for input in ["a", "b"] {
            let mut psi = pat.to_vec();
            psi.extend_from_slice(&pmt);
            if input == "a" {
                fixer.process_packet("a", &make_rtp_packet(&psi));
            } else {
                fixer.observe_passive("b", &make_rtp_packet(&psi));
            }
        }
        (fixer, pat, pmt)
    }

    /// After a switch the new input's own PAT and PMT go out with the
    /// switch's stamp, CRC recomputed, every time it sends them: the PSI the
    /// switch injected and the input's own are one version downstream. They
    /// used to go out at the source's version 0, a second change a few
    /// milliseconds after the first.
    #[test]
    fn the_active_inputs_own_psi_carries_the_switch_stamp() {
        let (mut fixer, pat, pmt) = two_inputs();
        let injected = fixer.on_switch("b");
        assert_eq!(psi_version_of(&injected[0].data), (1, true), "the injected PAT");
        for _ in 0..3 {
            for own in [pat, pmt] {
                let pkt = make_rtp_packet(&own);
                let out = fixer.process_packet("b", &pkt).unwrap_rewritten();
                assert_eq!(psi_version_of(&out), (1, true));
                // Nothing but the version and the CRC changed.
                let at = 5 + own[4] as usize;
                let len = 3 + ((((own[at + 1] & 0x0F) as usize) << 8) | own[at + 2] as usize);
                for (i, (a, b)) in own.iter().zip(out.iter()).enumerate() {
                    if i != at + 5 && !(at + len - 4..at + len).contains(&i) {
                        assert_eq!(a, b, "byte {i}");
                    }
                }
            }
        }
        // Its media goes out as it came.
        let media = make_rtp_packet(&build_ts_packet(0x100, 4));
        assert!(matches!(fixer.process_packet("b", &media), ProcessResult::Unchanged));
    }

    /// A captured broadcast PMT packet (VH1), whose PMT section sits behind
    /// a private 0xC0 section: after a switch the PMT section alone takes
    /// the stamp, its CRC recomputed, and the private section goes out as it
    /// came.
    #[test]
    fn a_real_pmt_behind_a_private_section_takes_the_stamp_in_place() {
        use crate::engine::ts_test_fixtures::{vh1_pat_packet, vh1_pmt_packet, VH1_PMT_OFFSET};
        let mut fixer = TsContinuityFixer::new();
        let (pat, pmt) = (vh1_pat_packet(), vh1_pmt_packet());
        fixer.observe_passive("b", &make_rtp_packet(&[pat, pmt].concat()));
        let _ = fixer.on_switch("b");
        let own = make_rtp_packet(&pmt);
        let out = fixer.process_packet("b", &own).unwrap_rewritten();
        assert_eq!(&out[..VH1_PMT_OFFSET], &pmt[..VH1_PMT_OFFSET], "the 0xC0 section untouched");
        assert_eq!((out[VH1_PMT_OFFSET + 5] >> 1) & 0x1F, 1, "the switch's stamp");
        assert!(verify_psi_crc(&out, VH1_PMT_OFFSET), "PMT CRC valid");
        let own_pat = make_rtp_packet(&pat);
        let out = fixer.process_packet("b", &own_pat).forwarded(&own_pat);
        assert_eq!(psi_version_of(&out), (1, true), "the PAT too");
    }

    /// A change the input makes to its own PMT after the switch still
    /// reaches downstream: it takes a fresh version, past the switch's, and
    /// keeps it; the table it did not change keeps the switch's. The next
    /// switch stamps past both.
    #[test]
    fn a_native_psi_change_after_a_switch_takes_a_fresh_stamp() {
        let (mut fixer, pat, pmt) = two_inputs();
        let _ = fixer.on_switch("b");
        let send = |fixer: &mut TsContinuityFixer, pkt: [u8; TS_PACKET_SIZE]| {
            let pkt = make_rtp_packet(&pkt);
            psi_version_of(&fixer.process_packet("b", &pkt).forwarded(&pkt))
        };
        assert_eq!(send(&mut fixer, pmt), (1, true));
        // The source adds an audio stream and bumps its PMT to version 1.
        let changed = at_version(build_pmt(0x1000, &[(0x1B, 0x100), (0x0F, 0x101)], 0), 1);
        assert_eq!(send(&mut fixer, changed), (2, true), "a fresh version");
        assert_eq!(send(&mut fixer, changed), (2, true), "kept");
        assert_eq!(send(&mut fixer, pat), (1, true), "the PAT did not change");
        let injected = fixer.on_switch("a");
        assert_eq!(psi_version_of(&injected[0].data).0, 3, "the next switch stamps past both");
        let own = make_rtp_packet(&pmt);
        assert_eq!(psi_version_of(&fixer.process_packet("a", &own).forwarded(&own)), (3, true));
    }

    /// A flow that never switches sends its source's PSI byte for byte.
    #[test]
    fn nothing_is_restamped_before_the_first_switch() {
        let mut fixer = TsContinuityFixer::new();
        for v in [5, 5, 6] {
            let pat = at_version(build_pat(&[(1, 0x1000)], 0), v);
            let pmt = at_version(build_pmt(0x1000, &[(0x1B, 0x100)], 0), v);
            for pkt in [pat, pmt] {
                let pkt = make_rtp_packet(&pkt);
                assert!(matches!(fixer.process_packet("a", &pkt), ProcessResult::Unchanged));
            }
        }
    }

    /// What a TS demuxer downstream makes of a switch from A to B and back:
    /// one discontinuity per switch. With the inputs' own PSI at version 0
    /// it took four, each new input's own PMT a second change after the
    /// injected one.
    #[test]
    fn one_discontinuity_per_switch() {
        use crate::engine::ts_demux::{DemuxedFrame, TsDemuxer};
        let (mut fixer, pat, pmt) = two_inputs();
        let mut demux = TsDemuxer::new(None);
        let mut discontinuities = 0;
        let mut forward = |demux: &mut TsDemuxer, data: &[u8]| {
            discontinuities += demux
                .demux(data)
                .iter()
                .filter(|f| matches!(f, DemuxedFrame::Discontinuity))
                .count();
        };
        let mut own = pat.to_vec();
        own.extend_from_slice(&pmt);
        forward(&mut demux, &own);
        for input in ["b", "a"] {
            for injected in fixer.on_switch(input) {
                forward(&mut demux, &injected.data);
            }
            for _ in 0..3 {
                let pkt = make_rtp_packet(&own);
                let out = fixer.process_packet(input, &pkt).forwarded(&pkt);
                forward(&mut demux, &out);
            }
        }
        assert_eq!(discontinuities, 2);
    }

    /// The first switch of a flow whose first input's own PSI goes out at
    /// version 1 — an upstream edge that has switched once, say — stamps
    /// past it. Stamped 1, as every first switch was, neither the injected
    /// PSI nor the new input's own (stamped with it) was a change: no TS
    /// demuxer downstream took the switch or the new input's PMT, nor did a
    /// program filter or an IRD that re-reads a PMT only on a new version.
    #[test]
    fn the_first_switch_stamps_past_the_active_inputs_own_version() {
        use crate::engine::ts_demux::{DemuxedFrame, TsDemuxer};
        for (va, vb) in [(1u8, 0u8), (1, 3), (0, 0)] {
            let psi = |v: u8, video: u16| {
                let mut psi = at_version(build_pat(&[(1, 0x1000)], 0), v).to_vec();
                psi.extend_from_slice(&at_version(build_pmt(0x1000, &[(0x1B, video)], 0), v));
                psi
            };
            let (a, b) = (psi(va, 0x100), psi(vb, 0x200));
            let mut fixer = TsContinuityFixer::new();
            let mut demux = TsDemuxer::new(None);
            let mut discontinuities = 0;
            let mut forward = |demux: &mut TsDemuxer, data: &[u8]| {
                discontinuities += demux
                    .demux(data)
                    .iter()
                    .filter(|f| matches!(f, DemuxedFrame::Discontinuity))
                    .count();
            };
            for _ in 0..3 {
                let pkt = make_rtp_packet(&a);
                let out = fixer.process_packet("a", &pkt).forwarded(&pkt);
                assert_eq!(out, pkt.data, "nothing restamped before the first switch");
                forward(&mut demux, &out);
            }
            fixer.observe_passive("b", &make_rtp_packet(&b));
            let injected = fixer.on_switch("b");
            let stamp = psi_version_of(&injected[0].data).0;
            assert_ne!(stamp, va, "A at v{va}, B at v{vb}: the stamp differs from A's");
            for pkt in &injected {
                forward(&mut demux, &pkt.data);
            }
            for _ in 0..3 {
                let pkt = make_rtp_packet(&b);
                let out = fixer.process_packet("b", &pkt).forwarded(&pkt);
                assert_eq!(psi_version_of(&out[..TS_PACKET_SIZE]), (stamp, true));
                forward(&mut demux, &out);
            }
            assert_eq!(discontinuities, 1, "A at v{va}, B at v{vb}");
            assert_eq!(demux.video_pid(), Some(0x200), "A at v{va}, B at v{vb}: B's PMT taken");
        }
    }

    /// A PMT spanning two packets goes out at its source's version, and no
    /// later switch stamps with that version: an input switched to after
    /// it, whose PMT is on the same PID, is a change downstream.
    #[test]
    fn a_switch_stamps_past_a_pmt_that_went_out_as_it_came() {
        use crate::engine::ts_test_fixtures::{packetize_sections, two_packet_pmt};
        let pat = build_pat(&[(1, 0x1000)], 0);
        let mut fixer = TsContinuityFixer::new();
        let (long, _) = two_packet_pmt(1, 2);
        let long = packetize_sections(0x1000, &[&long], 0);
        let mut b = pat.to_vec();
        b.extend(long.iter().flatten());
        fixer.observe_passive("b", &make_rtp_packet(&b));
        let mut c = pat.to_vec();
        c.extend_from_slice(&build_pmt(0x1000, &[(0x1B, 0x100)], 0));
        fixer.observe_passive("c", &make_rtp_packet(&c));

        let injected = fixer.on_switch("b");
        assert_eq!(psi_version_of(&injected[0].data).0, 1);
        for pkt in &long {
            let pkt = make_rtp_packet(pkt);
            assert!(matches!(fixer.process_packet("b", &pkt), ProcessResult::Unchanged), "as it came, v2");
        }
        let injected = fixer.on_switch("c");
        assert_eq!(psi_version_of(&injected[0].data), (3, true), "the PAT: past 1 and 2");
        assert_eq!(psi_version_of(&injected[1].data), (3, true), "the PMT: not B's 2");
    }

    /// A PAT / PMT section of the active input that fails its CRC_32 — a
    /// damaged packet off a satellite feed — goes out as it came, for every
    /// receiver to drop: not restamped under a CRC recomputed over the
    /// damage, which receivers would take (a flipped ES PID moved a
    /// demuxer's video PID), and, damaged in its version, not taken for the
    /// source changing its PSI, which made a spurious change downstream. The
    /// next good ones take the switch's stamp as before.
    #[test]
    fn a_damaged_psi_section_goes_out_as_it_came() {
        let (mut fixer, pat, pmt) = two_inputs();
        let _ = fixer.on_switch("b");
        let at = 5 + pmt[4] as usize;
        let mut es_pid = pmt;
        es_pid[at + 14] ^= 0x80;
        let mut version = pmt;
        version[at + 5] ^= 0x04;
        let mut pmt_pid = pat;
        pmt_pid[at + 11] ^= 0x01;
        for damaged in [es_pid, version, pmt_pid] {
            let pkt = make_rtp_packet(&damaged);
            assert!(!verify_psi_crc(&damaged, at));
            assert!(matches!(fixer.process_packet("b", &pkt), ProcessResult::Unchanged));
        }
        for own in [pat, pmt] {
            let pkt = make_rtp_packet(&own);
            let out = fixer.process_packet("b", &pkt).forwarded(&pkt);
            assert_eq!(psi_version_of(&out), (1, true), "the switch's stamp, no fresh version");
        }
    }

    /// A source announcing its next PMT — a section with
    /// `current_next_indicator` 0 at version 1 beside the one in force at
    /// version 0 — keeps one version downstream after a switch: the table in
    /// force goes out with the switch's stamp at every repetition, and the
    /// announced one as it came. When the source applies it, that is one
    /// fresh version. Read as the table's, the two versions alternated, and
    /// every repetition of either took a fresh one: the table in force
    /// changed version downstream at every repetition, and every IRD and TS
    /// demuxer downstream re-read it each time.
    #[test]
    fn an_announced_next_table_goes_out_as_it_came() {
        let (mut fixer, _pat, pmt) = two_inputs();
        let _ = fixer.on_switch("b");
        let next_content = build_pmt(0x1000, &[(0x1B, 0x100), (0x0F, 0x101)], 0);
        let mut next = next_content;
        next[5 + next[4] as usize + 5] &= !0x01;
        let next = at_version(next, 1);
        for _ in 0..3 {
            let own = make_rtp_packet(&pmt);
            let out = fixer.process_packet("b", &own).forwarded(&own);
            assert_eq!(psi_version_of(&out), (1, true), "the table in force: the switch's stamp");
            let announced = make_rtp_packet(&next);
            assert!(
                matches!(fixer.process_packet("b", &announced), ProcessResult::Unchanged),
                "the announced table as it came"
            );
        }
        // The source applies it.
        let applied = at_version(next_content, 1);
        for _ in 0..3 {
            let pkt = make_rtp_packet(&applied);
            assert_eq!(psi_version_of(&fixer.process_packet("b", &pkt).forwarded(&pkt)), (2, true));
        }
    }

    /// Two inputs whose sources both announce their next PMT beside the one
    /// in force reach the edge's own TS demuxer as one discontinuity per
    /// switch, at the switch's PSI, and none in between. A switch injects
    /// the table in force though the announced one came last on the passive
    /// input: injected, it went out stamped as the switch's PMT with
    /// `current_next_indicator` 0, which no receiver honouring the indicator
    /// takes for the table in force, so the switch reached the demuxer only
    /// at the input's own PMT, after the new source's first packets. Nor does
    /// a stamp take a version an announced table went out with: the first
    /// switch stamped 1, the version the source had announced, and
    /// downstream held version 1 of the PMT with two contents.
    #[test]
    fn announced_tables_stay_out_of_a_switch() {
        use crate::engine::ts_demux::{DemuxedFrame, TsDemuxer};
        let pat = build_pat(&[(1, 0x1000)], 0);
        let pmt = build_pmt(0x1000, &[(0x1B, 0x100)], 0);
        let mut next = build_pmt(0x1000, &[(0x1B, 0x100), (0x0F, 0x101)], 0);
        next[5 + 5] &= !0x01;
        let next = at_version(next, 1);
        let mut psi = pat.to_vec();
        psi.extend_from_slice(&pmt);
        psi.extend_from_slice(&next);
        let psi = make_rtp_packet(&psi);

        let mut fixer = TsContinuityFixer::new();
        let mut demux = TsDemuxer::new(None);
        // Every PMT section that goes out: (version, in force).
        let mut pmts_out: Vec<(u8, bool)> = Vec::new();
        let mut send = |data: &[u8], pmts_out: &mut Vec<(u8, bool)>| {
            for pkt in data.chunks_exact(TS_PACKET_SIZE).filter(|p| ts_pid(p) == 0x1000) {
                let at = 5 + pkt[4] as usize;
                pmts_out.push(((pkt[at + 5] >> 1) & 0x1F, pkt[at + 5] & 0x01 == 1));
            }
            demux.demux(data).iter().filter(|f| matches!(f, DemuxedFrame::Discontinuity)).count()
        };
        let mut cuts = 0;
        for _ in 0..3 {
            cuts += send(&fixer.process_packet("a", &psi).forwarded(&psi), &mut pmts_out);
            fixer.observe_passive("b", &psi);
        }
        assert_eq!(cuts, 0, "no switch, no discontinuity");
        for input in ["b", "a", "b"] {
            let injected = fixer.on_switch(input);
            let pmt_out = injected.iter().find(|p| ts_pid(&p.data) == 0x1000).expect("the switch's PMT");
            let at = 5 + pmt_out.data[4] as usize;
            assert_eq!(pmt_out.data[at + 5] & 0x01, 1, "the switch injects the table in force");
            let cut: usize = injected.iter().map(|p| send(&p.data, &mut pmts_out)).sum();
            assert_eq!(cut, 1, "the switch's PSI is the discontinuity");
            let mut after = 0;
            for _ in 0..3 {
                after += send(&fixer.process_packet(input, &psi).forwarded(&psi), &mut pmts_out);
            }
            assert_eq!(after, 0, "the input's own PSI is no second one");
        }
        let announced: HashSet<u8> = pmts_out.iter().filter(|(_, now)| !now).map(|(v, _)| *v).collect();
        assert_eq!(announced, HashSet::from([1]), "the announced table goes out as it came");
        assert!(
            pmts_out.iter().all(|(v, now)| !now || !announced.contains(v)),
            "the table in force never takes an announced version: {pmts_out:?}"
        );
    }

    /// A PAT announcing the next one (`current_next_indicator` 0), naming
    /// another PMT PID, moves nothing: after a switch the input's own PMT on
    /// the PID in force still goes out with the switch's stamp, and a later
    /// switch to the input injects the PAT in force. Taken as the PAT, it
    /// moved the PMT PIDs the fixer restamps, so the input's own PMT went
    /// out at its source's version after each announcement and back at the
    /// stamp after each PAT in force — a version change downstream at every
    /// repetition — and the next switch could inject it.
    #[test]
    fn an_announced_pat_moves_no_pmt_pid() {
        let (mut fixer, pat, pmt) = two_inputs();
        let mut next_pat = build_pat(&[(1, 0x1001)], 0);
        next_pat[5 + 5] &= !0x01;
        let next_pat = at_version(next_pat, 1);
        let _ = fixer.on_switch("b");
        for _ in 0..3 {
            for own in [pat, next_pat, pmt] {
                let pkt = make_rtp_packet(&own);
                let out = fixer.process_packet("b", &pkt).forwarded(&pkt);
                if own == next_pat {
                    assert_eq!(out, pkt.data, "the announced PAT as it came");
                } else {
                    assert_eq!(psi_version_of(&out), (1, true), "the switch's stamp");
                }
            }
        }
        let _ = fixer.on_switch("a");
        let injected = fixer.on_switch("b");
        let pat_out = &injected[0].data;
        assert_eq!(ts_pid(pat_out), PAT_PID);
        assert_eq!(parse_pat_pmt_pids(pat_out), [0x1000], "the PAT in force");
        assert_eq!(pat_out[5 + 5] & 0x01, 1);
    }

    /// A PAT whose CRC_32 fails — here a bit error in the PMT PID it names —
    /// is neither cached nor read. It used to be both: the PMT PID it seemed
    /// to name replaced the input's own, so the input's real PMT dropped out
    /// of the cache, and the next switch injected the damaged PAT with a
    /// CRC_32 recomputed over it, pointing every receiver at a PID that
    /// carries no PMT.
    #[test]
    fn a_damaged_pat_is_neither_cached_nor_read() {
        let mut fixer = TsContinuityFixer::new();
        let pat = build_pat(&[(1, 0x1100)], 0);
        let pmt = build_pmt(0x1100, &[(0x1B, 0x200)], 0);
        let mut psi = pat.to_vec();
        psi.extend_from_slice(&pmt);
        fixer.observe_passive("b", &make_rtp_packet(&psi));
        let mut damaged = build_pat(&[(1, 0x1100)], 1);
        damaged[16] ^= 0x01; // seems to name 0x1101
        assert!(!verify_psi_crc(&damaged, 5));
        fixer.observe_passive("b", &make_rtp_packet(&damaged));
        let injected = fixer.on_switch("b");
        let pids: Vec<u16> = injected.iter().map(|p| ts_pid(&p.data)).collect();
        assert_eq!(pids, [PAT_PID, 0x1100], "the PAT and the PMT it names");
        assert_eq!(parse_pat_pmt_pids(&injected[0].data), [0x1100]);
        assert!(verify_psi_crc(&injected[0].data, 5));
    }

    /// A PAT spanning two packets — a big MPTS — is cached whole, and every
    /// program's PMT with it, so the switch injects the whole PAT, stamped,
    /// and the PMTs of programs named in its second packet. It used to cache
    /// the PAT's first packet alone, which no receiver could complete, and
    /// to read only the programs that packet held.
    #[test]
    fn a_pat_spanning_packets_is_injected_whole() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_section};
        let programs: Vec<(u16, u16)> = (1..=50).map(|n| (n, 0x1000 + n)).collect();
        let pat = packetize_sections(PAT_PID, &[&pat_section(&programs, 0)], 0);
        assert_eq!(pat.len(), 2, "the PAT spans two packets");
        let mut psi: Vec<u8> = pat.concat();
        psi.extend_from_slice(&build_pmt(0x1000 + 50, &[(0x1B, 0x200)], 0));
        let mut fixer = TsContinuityFixer::new();
        fixer.observe_passive("b", &make_rtp_packet(&psi));
        let injected = fixer.on_switch("b");
        let pids: Vec<u16> = injected.iter().map(|p| ts_pid(&p.data)).collect();
        assert_eq!(pids, [PAT_PID, PAT_PID, 0x1000 + 50], "the whole PAT, and the last program's PMT");
        let mut asm = SectionAssembler::new();
        let sections: Vec<Vec<u8>> = injected[..2]
            .iter()
            .flat_map(|p| asm.push_packet(&p.data).map(<[u8]>::to_vec).collect::<Vec<_>>())
            .collect();
        assert_eq!(sections.len(), 1);
        assert_eq!(mpeg2_crc32(&sections[0]), 0);
        assert_eq!(parse_pat_section_programs(&sections[0]), programs);
        let stamp = psi_version_of(&injected[2].data).0;
        assert_eq!((sections[0][5] >> 1) & 0x1F, stamp, "the PAT takes the switch's stamp");
    }

    /// A PMT unit carrying the next PMT beside the one in force is cached,
    /// and the switch stamps only the PMT in force: the announced one goes
    /// out as it came, and the PCR PID it names takes no DI. Stamped, it
    /// went out at the switch's version, one version of the table with two
    /// contents.
    #[test]
    fn a_unit_with_the_next_pmt_beside_has_only_the_pmt_in_force_stamped() {
        use crate::engine::ts_test_fixtures::{announced_section, packetize_sections, pmt_section};
        let now = pmt_section(1, 0, 0x200, &[], &[(0x1B, 0x200, &[])]);
        let next = announced_section(pmt_section(1, 20, 0x201, &[], &[(0x1B, 0x201, &[])]));
        let unit = packetize_sections(0x1000, &[&now, &next], 0);
        let mut psi = build_pat(&[(1, 0x1000)], 0).to_vec();
        psi.extend_from_slice(&unit[0]);
        let mut fixer = TsContinuityFixer::new();
        fixer.observe_passive("b", &make_rtp_packet(&psi));
        let injected = fixer.on_switch("b");
        let pmt_out = injected.iter().find(|p| ts_pid(&p.data) == 0x1000).expect("the PMT unit");
        let mut asm = SectionAssembler::new();
        let sections: Vec<Vec<u8>> = asm.push_packet(&pmt_out.data).map(<[u8]>::to_vec).collect();
        assert_eq!(sections.len(), 2);
        assert_eq!(mpeg2_crc32(&sections[0]), 0);
        assert_eq!(sections[0][5] & 0x01, 1);
        assert_eq!((sections[0][5] >> 1) & 0x1F, psi_version_of(&injected[0].data).0, "stamped");
        assert_eq!(sections[1], next, "the next PMT as it came");
        let armed: Vec<u16> = fixer.pending_di_pids.iter().map(|(p, _)| *p).collect();
        assert_eq!(armed, [0x200], "only the PCR PID of the PMT in force");
    }

    // ── DI-on-PCR after switch ────────────────────────────────────────────

    /// Build a payload-bearing PUSI=1 packet on `pid` carrying a PCR field
    /// in the adaptation field. AF layout: length(1) + flags(1, PCR_flag=1)
    /// + PCR(6) = 8 bytes. Remaining 176 bytes are payload (0xFF stuffing).
    fn build_pcr_packet(pid: u16, cc: u8, pcr_27mhz: u64) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40 | (((pid >> 8) as u8) & 0x1F); // PUSI=1
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x30 | (cc & 0x0F); // AFC=11 (AF + payload)
        pkt[4] = 7; // af_length (flags + PCR)
        pkt[5] = 0x10; // PCR_flag=1, DI=0
        let base = (pcr_27mhz / 300) & 0x1_FFFF_FFFF;
        let ext = (pcr_27mhz % 300) as u32;
        pkt[6] = ((base >> 25) & 0xFF) as u8;
        pkt[7] = ((base >> 17) & 0xFF) as u8;
        pkt[8] = ((base >> 9) & 0xFF) as u8;
        pkt[9] = ((base >> 1) & 0xFF) as u8;
        pkt[10] = (((base & 1) << 7) as u8) | 0x7E | (((ext >> 8) & 0x01) as u8);
        pkt[11] = (ext & 0xFF) as u8;
        pkt
    }

    /// AF-only PCR packet (no payload) — encoders often emit these to keep
    /// PCR cadence independent of ES/PES boundaries.
    fn build_pcr_only_packet(pid: u16, cc: u8, pcr_27mhz: u64) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = build_pcr_packet(pid, cc, pcr_27mhz);
        pkt[3] = 0x20 | (cc & 0x0F); // AFC=10 (AF only, no payload)
        // af_length must cover the rest of the packet (188 - 4 - 1 = 183).
        pkt[4] = 183;
        pkt
    }

    /// On the very first PCR-bearing TS packet after `on_switch`, the
    /// continuity fixer must light DI=1 in the adaptation field. Without
    /// this, professional / prosumer receivers see the post-switch PCR
    /// epoch jump as a clock fault and freeze.
    #[test]
    fn first_pcr_after_switch_carries_discontinuity_indicator() {
        let mut fixer = TsContinuityFixer::new();

        // Pre-switch: input "a" emits a PCR packet. No DI is pending, so
        // it passes unchanged.
        let pre = build_pcr_packet(0x100, 0, 27_000_000);
        let result = fixer.process_packet("a", &make_rtp_packet(&pre));
        assert!(matches!(result, ProcessResult::Unchanged));

        // Switch to "b". Arms pending_di_on_pcr.
        let _ = fixer.on_switch("b");

        // Input "b" sends its first PCR packet. DI must be set.
        let post = build_pcr_packet(0x100, 0, 99_999_999);
        let bytes = fixer
            .process_packet("b", &make_rtp_packet(&post))
            .unwrap_rewritten();
        assert!(
            ts_discontinuity_indicator(&bytes[..TS_PACKET_SIZE]),
            "first PCR-bearing packet from new input must carry DI=1"
        );

        // Subsequent PCR packets from the same input do NOT keep setting DI
        // — the flag is one-shot per switch.
        let next = make_rtp_packet(&build_pcr_packet(0x100, 1, 100_009_000));
        let bytes = fixer.process_packet("b", &next).forwarded(&next);
        assert!(
            !ts_discontinuity_indicator(&bytes[..TS_PACKET_SIZE]),
            "subsequent PCR packets within the same input must not carry DI"
        );
    }

    /// PCR riding an AF-only packet (no payload bit set) is the common case
    /// for software encoders that decouple PCR cadence from ES boundaries.
    /// The fixer must still set DI on these.
    #[test]
    fn first_pcr_after_switch_handles_af_only_carrier() {
        let mut fixer = TsContinuityFixer::new();

        fixer.process_packet("a", &make_rtp_packet(&build_ts_packet(0x100, 0)));
        let _ = fixer.on_switch("b");

        let af_only = build_pcr_only_packet(0x100, 0, 27_000_000);
        let bytes = fixer
            .process_packet("b", &make_rtp_packet(&af_only))
            .unwrap_rewritten();
        assert!(
            ts_discontinuity_indicator(&bytes[..TS_PACKET_SIZE]),
            "DI must be set on AF-only PCR packets too"
        );
    }

    /// Non-PCR packets that arrive between the switch and the first PCR
    /// must NOT consume the one-shot — DI must still land on the next real
    /// PCR packet. Otherwise an audio PES PUSI arriving before the next
    /// video PCR would silently absorb the flag (audio PES has no AF, so
    /// DI can't be set on it anyway, and the first PCR would land without
    /// DI — exactly the bug we're fixing).
    #[test]
    fn non_pcr_packets_after_switch_do_not_consume_flag() {
        let mut fixer = TsContinuityFixer::new();

        fixer.process_packet("a", &make_rtp_packet(&build_ts_packet(0x100, 0)));
        let _ = fixer.on_switch("b");

        // Several payload-only packets without PCR.
        for cc in 0..3u8 {
            let plain = build_ts_packet(0x101, cc);
            let _ = fixer.process_packet("b", &make_rtp_packet(&plain));
        }

        // Then a PCR packet — must still receive DI=1.
        let pcr = build_pcr_packet(0x100, 0, 27_000_000);
        let bytes = fixer
            .process_packet("b", &make_rtp_packet(&pcr))
            .unwrap_rewritten();
        assert!(
            ts_discontinuity_indicator(&bytes[..TS_PACKET_SIZE]),
            "DI flag survives across non-PCR packets after a switch"
        );
    }

    /// A source discontinuity the watcher saw on one PCR PID puts DI on that
    /// PID's next PCR — not on another program's PCR that happens to come
    /// first (an MPTS carries one clock per program).
    #[test]
    fn a_pcr_jump_signal_lands_on_its_own_pid() {
        let mut fixer = TsContinuityFixer::new();
        fixer.process_packet("a", &make_rtp_packet(&build_ts_packet(0x100, 0)));
        fixer.signal_source_discontinuity(0x200);
        let other = make_rtp_packet(&build_pcr_packet(0x100, 1, 27_000_000));
        let bytes = fixer.process_packet("a", &other).forwarded(&other);
        assert!(!ts_discontinuity_indicator(&bytes[..TS_PACKET_SIZE]), "not another program's PCR");
        let own = build_pcr_packet(0x200, 0, 99_000_000);
        let bytes = fixer.process_packet("a", &make_rtp_packet(&own)).unwrap_rewritten();
        assert!(ts_discontinuity_indicator(&bytes[..TS_PACKET_SIZE]), "the jumped PID's next PCR");
        let again = make_rtp_packet(&build_pcr_packet(0x200, 1, 99_810_000));
        let bytes = fixer.process_packet("a", &again).forwarded(&again);
        assert!(!ts_discontinuity_indicator(&bytes[..TS_PACKET_SIZE]), "one-shot");
    }

    /// Each new switch re-arms the flag, so back-and-forth A↔B always
    /// flags the first PCR after every switch.
    #[test]
    fn each_switch_rearms_di_one_shot() {
        let mut fixer = TsContinuityFixer::new();

        fixer.process_packet("a", &make_rtp_packet(&build_ts_packet(0x100, 0)));

        for (target, pcr) in [
            ("b", 1_000_000u64),
            ("a", 50_000_000u64),
            ("b", 80_000_000u64),
            ("a", 120_000_000u64),
        ] {
            let _ = fixer.on_switch(target);
            let pkt = build_pcr_packet(0x100, 0, pcr);
            let bytes = fixer
                .process_packet(target, &make_rtp_packet(&pkt))
                .unwrap_rewritten();
            assert!(
                ts_discontinuity_indicator(&bytes[..TS_PACKET_SIZE]),
                "switch to '{target}' must carry DI on its first PCR"
            );

            // The very next PCR within the same input must NOT carry DI.
            let pkt2 = make_rtp_packet(&build_pcr_packet(0x100, 1, pcr.wrapping_add(40_000)));
            let bytes2 = fixer.process_packet(target, &pkt2).forwarded(&pkt2);
            assert!(
                !ts_discontinuity_indicator(&bytes2[..TS_PACKET_SIZE]),
                "subsequent PCR after switch to '{target}' must not carry DI"
            );
        }
    }

    // ── edge#214: CC passes through ─────────────────────────────────────

    /// The CCs the fixer forwards for `pkts` (one TS packet per datagram)
    /// from `input`.
    fn forwarded_ccs(fixer: &mut TsContinuityFixer, input: &str, pkts: &[[u8; TS_PACKET_SIZE]]) -> Vec<u8> {
        pkts.iter()
            .map(|ts| {
                let pkt = make_rtp_packet(ts);
                ts_cc(&fixer.process_packet(input, &pkt).forwarded(&pkt)[..TS_PACKET_SIZE])
            })
            .collect()
    }

    /// Loss on the new input after a switch still shows downstream as a CC
    /// gap. The fixer used to renumber every payload CC after the first
    /// switch, so B's lost CC 3 and 4 went out as a continuous 0..4.
    #[test]
    fn upstream_loss_after_a_switch_still_shows_as_a_cc_gap() {
        let mut fixer = TsContinuityFixer::new();
        let a: Vec<_> = (5..=7u8).map(|cc| build_ts_packet(0x100, cc)).collect();
        forwarded_ccs(&mut fixer, "a", &a);
        let _ = fixer.on_switch("b");
        let b: Vec<_> = [0u8, 1, 2, 5, 6].iter().map(|&cc| build_ts_packet(0x100, cc)).collect();
        assert_eq!(forwarded_ccs(&mut fixer, "b", &b), vec![0, 1, 2, 5, 6]);
    }

    /// A source PCR jump arms a DI on that PID's next PCR and touches no
    /// CC: the PCR goes out with DI and its own CC, and the packets after
    /// it go out unchanged. The signal used to switch on CC renumbering
    /// for the rest of the flow (CC 2 then 3, where the source sent 6).
    #[test]
    fn a_source_pcr_jump_arms_di_without_renumbering_cc() {
        let mut fixer = TsContinuityFixer::new();
        let pcr = make_rtp_packet(&build_pcr_packet(0x100, 0, 27_000_000));
        assert!(matches!(fixer.process_packet("a", &pcr), ProcessResult::Unchanged));
        let payload = make_rtp_packet(&build_ts_packet(0x100, 1));
        assert!(matches!(fixer.process_packet("a", &payload), ProcessResult::Unchanged));
        fixer.signal_source_discontinuity(0x100);

        let jumped = make_rtp_packet(&build_pcr_packet(0x100, 2, 990_000_000));
        let out = fixer.process_packet("a", &jumped).unwrap_rewritten();
        assert!(ts_discontinuity_indicator(&out[..TS_PACKET_SIZE]), "DI on the jumped PCR");
        assert_eq!(ts_cc(&out[..TS_PACKET_SIZE]), 2, "its own CC");

        let after_loss = make_rtp_packet(&build_ts_packet(0x100, 6));
        assert!(
            matches!(fixer.process_packet("a", &after_loss), ProcessResult::Unchanged),
            "a later packet goes out as the source sent it, gap and all",
        );
    }

    /// A legal duplicate (the same CC twice) after a switch goes out as a
    /// duplicate. Renumbered, it became CC + 1 and pushed every later
    /// packet one on.
    #[test]
    fn a_duplicate_packet_after_a_switch_keeps_its_cc() {
        let mut fixer = TsContinuityFixer::new();
        forwarded_ccs(&mut fixer, "a", &[build_ts_packet(0x100, 9)]);
        let _ = fixer.on_switch("b");
        let b: Vec<_> = [3u8, 3, 4].iter().map(|&cc| build_ts_packet(0x100, cc)).collect();
        assert_eq!(forwarded_ccs(&mut fixer, "b", &b), vec![3, 3, 4]);
    }

    /// An AF-only PCR packet after a loss carries the source's CC, which is
    /// also the CC of the last payload packet emitted on its PID. The fixer
    /// used to renumber the payload (4 → 2) and pin the AF-only packet to
    /// the renumbered value.
    #[test]
    fn a_pcr_only_packet_after_a_loss_carries_the_source_cc() {
        let mut fixer = TsContinuityFixer::new();
        forwarded_ccs(&mut fixer, "a", &[build_ts_packet(0x100, 12)]);
        let _ = fixer.on_switch("b");
        let b: Vec<_> = [0u8, 1, 4].iter().map(|&cc| build_ts_packet(0x100, cc)).collect();
        assert_eq!(forwarded_ccs(&mut fixer, "b", &b), vec![0, 1, 4]);
        let af_only = make_rtp_packet(&build_pcr_only_packet(0x100, 4, 27_000_000));
        let out = fixer.process_packet("b", &af_only).unwrap_rewritten();
        assert_eq!(ts_cc(&out[..TS_PACKET_SIZE]), 4, "the source's CC");
        assert!(ts_discontinuity_indicator(&out[..TS_PACKET_SIZE]), "and the switch's DI");
    }

    /// Once the switch's DI has landed, the fixer is back to zero
    /// overhead: every later datagram, PCR-bearing or not, comes back
    /// `Unchanged`. It used to rewrite every datagram after the first
    /// switch, for the life of the flow.
    #[test]
    fn packets_after_the_switch_di_go_out_unchanged() {
        let mut fixer = TsContinuityFixer::new();
        forwarded_ccs(&mut fixer, "a", &[build_ts_packet(0x100, 3)]);
        let _ = fixer.on_switch("b");
        let first = make_rtp_packet(&build_pcr_packet(0x100, 0, 27_000_000));
        let out = fixer.process_packet("b", &first).unwrap_rewritten();
        assert!(ts_discontinuity_indicator(&out[..TS_PACKET_SIZE]));
        let payload = make_rtp_packet(&build_ts_packet(0x100, 1));
        assert!(matches!(fixer.process_packet("b", &payload), ProcessResult::Unchanged));
        let pcr = make_rtp_packet(&build_pcr_packet(0x100, 2, 27_540_000));
        assert!(matches!(fixer.process_packet("b", &pcr), ProcessResult::Unchanged));
    }

    /// A → B → A: each input's CCs pass through, and a gap on A after the
    /// return passes through with them.
    #[test]
    fn a_b_a_round_trip_passes_each_inputs_own_cc() {
        let mut fixer = TsContinuityFixer::new();
        let a1: Vec<_> = (0..=3u8).map(|cc| build_ts_packet(0x100, cc)).collect();
        assert_eq!(forwarded_ccs(&mut fixer, "a", &a1), vec![0, 1, 2, 3]);
        let _ = fixer.on_switch("b");
        let b: Vec<_> = (10..=12u8).map(|cc| build_ts_packet(0x100, cc)).collect();
        assert_eq!(forwarded_ccs(&mut fixer, "b", &b), vec![10, 11, 12]);
        let _ = fixer.on_switch("a");
        let a2: Vec<_> = [7u8, 8, 11, 12].iter().map(|&cc| build_ts_packet(0x100, cc)).collect();
        assert_eq!(forwarded_ccs(&mut fixer, "a", &a2), vec![7, 8, 11, 12]);
    }

    /// A pending DI for a PID the input never carries keeps the PCR check
    /// engaged but rewrites nothing: no PCR takes it, so every datagram
    /// comes back `Unchanged`. The signal used to switch on renumbering,
    /// so every datagram came back rewritten.
    #[test]
    fn a_stale_pending_di_does_not_rewrite_anything() {
        let mut fixer = TsContinuityFixer::new();
        fixer.signal_source_discontinuity(0x300);
        for cc in 0..4u8 {
            let plain = make_rtp_packet(&build_ts_packet(0x100, cc));
            assert!(matches!(fixer.process_packet("a", &plain), ProcessResult::Unchanged));
            let pcr = make_rtp_packet(&build_pcr_packet(0x100, cc, 27_000_000 + cc as u64 * 1_080_000));
            assert!(matches!(fixer.process_packet("a", &pcr), ProcessResult::Unchanged));
        }
        assert_eq!(
            fixer.pending_di_pids.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
            vec![0x300],
            "still pending for its own PID"
        );
    }

    /// A switch to an MPTS gives every program's first PCR after the cut a
    /// DI, not only the first PCR of any program: each program's clock
    /// moves. Before, the second program's first PCR went out without one,
    /// and the source-discontinuity watch stamped its DI a PCR late.
    #[test]
    fn a_switch_to_an_mpts_marks_every_programs_first_pcr() {
        let mut fixer = TsContinuityFixer::new();
        let psi = [
            build_pat(&[(1, 0x1000), (2, 0x1100)], 0),
            build_pmt(0x1000, &[(0x1B, 0x100)], 0),
            build_pmt(0x1100, &[(0x1B, 0x200)], 0),
        ];
        for pkt in &psi {
            fixer.observe_passive("b", &make_rtp_packet(pkt));
        }
        let _ = fixer.on_switch("b");
        let di = |fixer: &mut TsContinuityFixer, pid: u16, cc: u8| {
            let pkt = make_rtp_packet(&build_pcr_packet(pid, cc, 27_000_000 + cc as u64 * 1_080_000));
            ts_discontinuity_indicator(&fixer.process_packet("b", &pkt).forwarded(&pkt)[..TS_PACKET_SIZE])
        };
        assert!(di(&mut fixer, 0x100, 0), "program 1's first PCR");
        assert!(di(&mut fixer, 0x200, 0), "program 2's first PCR");
        assert!(!di(&mut fixer, 0x100, 1), "one DI per program");
        assert!(!di(&mut fixer, 0x200, 1));
        assert!(fixer.pending_di_pids.is_empty() && !fixer.pending_di_on_pcr, "nothing left pending");
    }

    /// A PCR PID a switch arms that carries no PCR (an off-air service the
    /// MPTS's PMT still names) is dropped a second after the new input's
    /// first packet: the fixer stops reading PCRs, and a PCR on that PID
    /// long after, with nothing switched or jumped, takes no DI. It used to
    /// stay armed for the flow's life. A PCR within the second still takes
    /// its DI, and a PID armed again gets a fresh second.
    #[test]
    fn a_pcr_pid_that_carries_no_pcr_is_not_armed_for_ever() {
        let mpts = || {
            let mut fixer = TsContinuityFixer::new();
            let psi = [
                build_pat(&[(1, 0x1000), (2, 0x1100)], 0),
                build_pmt(0x1000, &[(0x1B, 0x100)], 0),
                build_pmt(0x1100, &[(0x1B, 0x200)], 0),
            ];
            for pkt in &psi {
                fixer.observe_passive("b", &make_rtp_packet(pkt));
            }
            let _ = fixer.on_switch("b");
            fixer
        };
        let di = |fixer: &mut TsContinuityFixer, pid: u16, cc: u8, now: u64| {
            let pkt = make_rtp_packet(&build_pcr_packet(pid, cc, 27_000_000 + cc as u64 * 1_080_000));
            let out = fixer.process_packet_at("b", &pkt, now).forwarded(&pkt);
            ts_discontinuity_indicator(&out[..TS_PACKET_SIZE])
        };
        let pending = |fixer: &TsContinuityFixer| -> Vec<u16> {
            fixer.pending_di_pids.iter().map(|(p, _)| *p).collect()
        };
        let t0 = 5_000_000u64;

        let mut fixer = mpts();
        assert!(di(&mut fixer, 0x100, 0, t0), "program 1's first PCR");
        assert!(!di(&mut fixer, 0x100, 1, t0 + 999_999));
        assert_eq!(pending(&fixer), vec![0x200], "program 2 still pending within the second");
        assert!(!di(&mut fixer, 0x100, 2, t0 + 1_000_000));
        assert!(pending(&fixer).is_empty(), "dropped a second after the first packet");
        assert!(!di(&mut fixer, 0x200, 0, t0 + 3_600_000_000), "an hour later: no DI");

        let mut fixer = mpts();
        assert!(di(&mut fixer, 0x100, 0, t0));
        assert!(di(&mut fixer, 0x200, 0, t0 + 900_000), "program 2's first PCR within the second");

        let mut fixer = mpts();
        assert!(di(&mut fixer, 0x100, 0, t0));
        fixer.signal_source_discontinuity(0x200);
        assert!(!di(&mut fixer, 0x100, 1, t0 + 999_999));
        assert!(di(&mut fixer, 0x200, 0, t0 + 1_500_000), "armed again: a fresh second");
    }

    /// An RTP datagram under `ssrc` numbered `seq` carrying `ts`, with a CSRC
    /// word in its header so a 12-byte strip would be wrong.
    fn rtp_with_csrc(ssrc: u32, seq: u16, ts: &[u8]) -> RtpPacket {
        let mut data = vec![0x81, 0x80 | 33];
        data.extend_from_slice(&seq.to_be_bytes());
        data.extend_from_slice(&3_000u32.to_be_bytes());
        data.extend_from_slice(&ssrc.to_be_bytes());
        data.extend_from_slice(&[0xC5; 4]);
        data.extend_from_slice(ts);
        RtpPacket { data: Bytes::from(data), is_raw_ts: false, sequence_number: seq, ..make_rtp_packet(&[]) }
    }

    fn header_fields(p: &RtpPacket) -> (u8, u8, u16, u32, u32) {
        let d = &p.data;
        (
            d[0],
            d[1],
            u16::from_be_bytes([d[2], d[3]]),
            u32::from_be_bytes([d[4], d[5], d[6], d[7]]),
            u32::from_be_bytes([d[8], d[9], d[10], d[11]]),
        )
    }

    /// A switch's PSI ahead of an RTP datagram goes out as RTP datagrams of
    /// up to six packets in that datagram's stream — its SSRC, payload type
    /// and timestamp, numbered up to the one before it — with no marker,
    /// CSRC or extension of its own. Ahead of raw TS it is left as it was,
    /// and ahead of an RTP datagram too short to hold a header nothing is
    /// injected rather than raw TS.
    #[test]
    fn switch_psi_takes_the_framing_of_the_datagram_it_precedes() {
        let raw_psi: Vec<RtpPacket> =
            (0..8u8).map(|cc| make_rtp_packet(&build_pat(&[(1, 0x1000)], cc))).collect();
        let first = rtp_with_csrc(0xFEED, 2, &build_ts_packet(0x100, 0));
        let framed = frame_switch_psi(raw_psi.clone(), &first);
        assert_eq!(framed.len(), 2, "eight packets: six, then two");
        for (p, (seq, len)) in framed.iter().zip([(0u16, 6usize), (1, 2)]) {
            assert!(!p.is_raw_ts);
            assert_eq!(header_fields(p), (0x80, 33, seq, 3_000, 0xFEED));
            assert_eq!(p.sequence_number, seq);
            assert_eq!(p.data.len(), RTP_HEADER_MIN_SIZE + len * TS_PACKET_SIZE);
        }
        let ts: Vec<u8> = framed.iter().flat_map(|p| p.data[RTP_HEADER_MIN_SIZE..].to_vec()).collect();
        let want: Vec<u8> = raw_psi.iter().flat_map(|p| p.data.to_vec()).collect();
        assert_eq!(ts, want, "the PSI bytes in order");

        // Numbered back across the wrap.
        let framed = frame_switch_psi(raw_psi.clone(), &rtp_with_csrc(1, 0, &[]));
        assert_eq!(framed.iter().map(|p| header_fields(p).2).collect::<Vec<_>>(), [0xFFFE, 0xFFFF]);

        let raw_first = make_rtp_packet(&build_ts_packet(0x100, 0));
        assert_eq!(frame_switch_psi(raw_psi.clone(), &raw_first).len(), 8, "raw ahead of raw");
        let short = RtpPacket { data: Bytes::from_static(&[0x80, 33, 0, 1]), is_raw_ts: false, ..raw_first };
        assert!(frame_switch_psi(raw_psi, &short).is_empty(), "nothing rather than raw TS");
    }

    fn conformed(framing: &mut FlowFraming, pkt: RtpPacket) -> Vec<RtpPacket> {
        let mut out = Vec::new();
        framing.conform(pkt, |p| out.push(p));
        out
    }

    /// The flow's framing is its first media datagram's; NULL packets alone
    /// settle nothing. On an RTP-framed flow raw TS is wrapped in the flow's
    /// own header — one SSRC, consecutive numbers, the item's timestamp,
    /// receive time and sender timestamp kept — one datagram for an item of
    /// up to seven packets, the 1328-byte datagram an RTP output builds from
    /// raw TS, and sevens for a longer one, its sender timestamp on the
    /// first only; RTP passes as it came. On a raw-TS flow RTP loses its
    /// header, CSRCs included. A seven-packet item used to go out as six
    /// packets and one, the second datagram without the item's sender
    /// timestamp, and an RTP output re-wrapping datagram for datagram sent
    /// the two sizes alternately.
    #[test]
    fn a_flow_keeps_its_first_datagrams_framing() {
        let seven: Vec<u8> = (0..7u8).flat_map(|cc| build_ts_packet(0x100, cc)).collect();
        let null7: Vec<u8> = (0..7).flat_map(|_| build_ts_packet(NULL_PID, 0)).collect();

        let mut rtp_flow = FlowFraming::new();
        rtp_flow.observe("a", &make_rtp_packet(&null7));
        assert!(rtp_flow.passes(&make_rtp_packet(&seven)), "NULL packets settled nothing");
        let first = rtp_with_csrc(0xA, 9, &build_ts_packet(0x100, 0));
        rtp_flow.observe("a", &first);
        assert_eq!(conformed(&mut rtp_flow, first.clone())[0].data, first.data, "as it came");
        let mut raw_item = make_rtp_packet(&seven);
        raw_item.rtp_timestamp = 777;
        raw_item.recv_time_us = 42;
        raw_item.sender_timestamp_us = Some(5);
        assert!(!rtp_flow.passes(&raw_item));
        let wrapped = conformed(&mut rtp_flow, raw_item.clone());
        assert_eq!(wrapped.len(), 1, "one datagram for the item");
        let (_, pt, seq0, ts, ssrc) = header_fields(&wrapped[0]);
        assert_eq!((pt, ts), (33, 777));
        assert_ne!(ssrc, 0xA);
        assert!(!wrapped[0].is_raw_ts);
        assert_eq!(wrapped[0].data.len(), 1328);
        assert_eq!(&wrapped[0].data[RTP_HEADER_MIN_SIZE..], &seven[..]);
        assert_eq!((wrapped[0].recv_time_us, wrapped[0].sender_timestamp_us), (42, Some(5)));
        let next = conformed(&mut rtp_flow, raw_item.clone());
        assert_eq!(header_fields(&next[0]).2, seq0.wrapping_add(1), "the numbers carry on");

        let ten: Vec<u8> = (0..10u8).flat_map(|cc| build_ts_packet(0x100, cc)).collect();
        let long_item = RtpPacket { data: Bytes::from(ten.clone()), ..raw_item };
        let wrapped = conformed(&mut rtp_flow, long_item);
        assert_eq!(wrapped.len(), 2, "a longer item in sevens");
        for (i, p) in wrapped.iter().enumerate() {
            assert_eq!(header_fields(p).4, ssrc, "one SSRC");
            assert_eq!(header_fields(p).2, seq0.wrapping_add(2 + i as u16), "numbered on");
            let sender_timestamp = if i == 0 { Some(5) } else { None };
            assert_eq!((p.recv_time_us, p.sender_timestamp_us), (42, sender_timestamp), "one sample");
        }
        assert_eq!(&wrapped[0].data[RTP_HEADER_MIN_SIZE..], &ten[..7 * TS_PACKET_SIZE]);
        assert_eq!(&wrapped[1].data[RTP_HEADER_MIN_SIZE..], &ten[7 * TS_PACKET_SIZE..]);

        let mut raw_flow = FlowFraming::new();
        raw_flow.observe("a", &make_rtp_packet(&seven));
        let stripped = conformed(&mut raw_flow, rtp_with_csrc(0xA, 9, &build_ts_packet(0x100, 3)));
        assert_eq!(stripped.len(), 1);
        assert!(stripped[0].is_raw_ts);
        assert_eq!(&stripped[0].data[..], &build_ts_packet(0x100, 3)[..]);
        assert!(conformed(&mut raw_flow, rtp_with_csrc(0xA, 10, &[])).is_empty(), "a header alone");
    }

    /// An input's removal that leaves no input in the flow's framing lets
    /// the next media datagram settle it again: an RTP input replaced in
    /// place by a raw-TS one (the new input added and switched to, then the
    /// RTP input removed) goes out raw TS from then on. While an input in
    /// the framing remains, passive included, the framing holds; NULL
    /// packets alone mark no input as carrying one. The framing used to
    /// hold for the flow's life, so the replacement went on out wrapped in
    /// the flow's RTP header.
    #[test]
    fn a_flow_settles_its_framing_again_when_no_input_carries_it() {
        let seven: Vec<u8> = (0..7u8).flat_map(|cc| build_ts_packet(0x100, cc)).collect();
        let null7: Vec<u8> = (0..7).flat_map(|_| build_ts_packet(NULL_PID, 0)).collect();
        let raw = make_rtp_packet(&seven);
        let rtp = rtp_with_csrc(0xA, 9, &build_ts_packet(0x100, 0));

        let mut framing = FlowFraming::new();
        framing.observe("rtp", &rtp);
        framing.note("standby", &rtp);
        framing.note("idle", &make_rtp_packet(&null7));
        framing.observe("raw", &raw);
        assert!(!conformed(&mut framing, raw.clone())[0].is_raw_ts, "wrapped on the RTP flow");
        framing.forget("rtp");
        framing.forget("idle");
        assert!(!framing.passes(&raw), "the standby input still carries RTP");
        framing.forget("standby");
        assert!(framing.passes(&raw), "no input carries RTP any more");
        assert_eq!(conformed(&mut framing, raw.clone())[0].data, raw.data, "raw TS as it came");
        framing.observe("raw", &raw);
        let stripped = conformed(&mut framing, rtp.clone());
        assert!(stripped[0].is_raw_ts, "settled raw TS: an RTP input added now is stripped");
        framing.forget("gone");
        assert!(stripped[0].is_raw_ts && !framing.passes(&rtp), "the raw input still carries raw TS");
    }
}
