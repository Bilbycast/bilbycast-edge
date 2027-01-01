// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! MPEG-TS program filter — down-selects an MPTS to a single-program SPTS.
//!
//! Used by every TS-native output (UDP / RTP / SRT / HLS) and by the
//! thumbnail generator. Reads the PAT to discover the target program's
//! PMT PID, parses that PMT (however many packets it takes) to derive the
//! set of allowed elementary stream PIDs (plus PCR PID), and rewrites the
//! PAT into a single-program form. All other TS packets are dropped
//! silently.
//!
//! The filter is byte-level: it consumes a stream of 188-byte TS packets
//! and emits another stream of 188-byte TS packets. It does not touch
//! continuity counters of pass-through PIDs (those PIDs are unique within
//! an MPTS so their CC sequence is naturally intact). The synthetic PAT
//! packets carry their own private CC counter so the receiver sees a
//! valid CC progression on PID 0.

use std::collections::HashSet;

use bytes::Bytes;

use super::packet::RtpPacket;
use super::ts_parse::*;

/// Minimum RTP header size used when stripping wrapped RTP packets.
const RTP_HEADER_MIN_SIZE: usize = 12;

/// Down-selects an MPTS to a single program by PID-level filtering.
///
/// Lifecycle: create one per output via [`TsProgramFilter::new`], then call
/// [`TsProgramFilter::filter_into`] for every received TS payload chunk.
/// State is preserved across calls so PAT/PMT version bumps and program
/// disappearance/reappearance are handled gracefully.
pub struct TsProgramFilter {
    /// Program number we're locking onto.
    target_program: u16,
    /// PMT PID for the target program (set after the first PAT seen).
    target_pmt_pid: Option<u16>,
    /// The PAT maps another program to the same PMT PID — only a PMT
    /// section with the target's program_number counts then.
    target_pmt_pid_shared: bool,
    /// Allowed pass-through PIDs (PMT PID + each ES PID + PCR PID).
    /// PID 0 (PAT) is handled specially and never appears in this set.
    allowed_pids: HashSet<u16>,
    /// Last PAT version we processed; used to skip rewriting on duplicates.
    last_pat_version: Option<u8>,
    /// Last PMT version we processed for the target program.
    last_pmt_version: Option<u8>,
    /// Collects the sections on the target PMT PID across packets: a
    /// broadcast PMT past ~180 bytes (a dozen ES with language, AC-3,
    /// teletext or subtitle descriptors) does not fit in one.
    pmt_asm: SectionAssembler,
    /// Continuity counter for our synthetic PAT packets (0..16).
    synthetic_pat_cc: u8,
    /// transport_stream_id carried into our synthetic PAT (taken from the
    /// observed PAT so receivers see a stable value).
    transport_stream_id: u16,
    /// Cached synthetic PAT packet (regenerated whenever the target's PMT
    /// PID changes; CC field is patched per emission).
    cached_pat: Option<[u8; TS_PACKET_SIZE]>,
}

impl TsProgramFilter {
    /// Create a new filter targeting `target_program`.
    pub fn new(target_program: u16) -> Self {
        Self {
            target_program,
            target_pmt_pid: None,
            target_pmt_pid_shared: false,
            allowed_pids: HashSet::new(),
            last_pat_version: None,
            last_pmt_version: None,
            pmt_asm: SectionAssembler::new(),
            synthetic_pat_cc: 0,
            transport_stream_id: 0x0001,
            cached_pat: None,
        }
    }

    /// Filter `ts_in` into `out`. Reads `ts_in` as a sequence of 188-byte
    /// TS packets; non-TS-aligned bytes are skipped silently. Each PAT
    /// packet is replaced with a freshly generated single-program PAT.
    /// Each PMT/ES/PCR packet belonging to the target program is appended
    /// untouched. Everything else is dropped.
    ///
    /// `out` is appended to (not cleared) so callers can reuse the buffer
    /// across calls. Callers should `out.clear()` first if they want a
    /// fresh result.
    pub fn filter_into(&mut self, ts_in: &[u8], out: &mut Vec<u8>) {
        let mut offset = 0;
        while offset + TS_PACKET_SIZE <= ts_in.len() {
            let pkt = &ts_in[offset..offset + TS_PACKET_SIZE];
            offset += TS_PACKET_SIZE;

            if pkt[0] != TS_SYNC_BYTE {
                continue;
            }

            let pid = ts_pid(pkt);

            if pid == PAT_PID {
                if ts_pusi(pkt) {
                    self.handle_pat(pkt);
                }
                if let Some(ref pat) = self.cached_pat {
                    let mut emitted = *pat;
                    // Patch CC field (lower nibble of byte 3) with our counter
                    emitted[3] = (emitted[3] & 0xF0) | (self.synthetic_pat_cc & 0x0F);
                    self.synthetic_pat_cc = self.synthetic_pat_cc.wrapping_add(1) & 0x0F;
                    out.extend_from_slice(&emitted);
                }
                continue;
            }

            // PMT for the target program — parse to update allowed_pids,
            // then pass through unchanged.
            if Some(pid) == self.target_pmt_pid {
                self.handle_pmt(pkt);
                out.extend_from_slice(pkt);
                continue;
            }

            // PMT for a different program (or any other PID we don't care
            // about) is dropped. PIDs in allowed_pids pass through.
            if self.allowed_pids.contains(&pid) {
                out.extend_from_slice(pkt);
            }
        }
    }

    /// Filter a whole [`RtpPacket`] in one shot, returning the resulting
    /// `Bytes` (or `None` if everything was dropped). Preserves the RTP
    /// header (first 12 bytes) when `packet.is_raw_ts == false` so the
    /// caller's downstream wrapping (RTP / SRT) keeps working unchanged.
    ///
    /// `scratch` is a reusable workspace owned by the caller — saves a
    /// per-packet allocation.
    pub fn filter_packet(
        &mut self,
        packet: &RtpPacket,
        scratch: &mut Vec<u8>,
    ) -> Option<Bytes> {
        scratch.clear();
        if packet.is_raw_ts {
            self.filter_into(&packet.data, scratch);
            if scratch.is_empty() {
                None
            } else {
                Some(Bytes::copy_from_slice(scratch))
            }
        } else {
            if packet.data.len() < RTP_HEADER_MIN_SIZE {
                return None;
            }
            // Preserve the variable-length RTP header up to (and including)
            // any CSRC list. We don't recompute extension headers — they're
            // pre-payload metadata and survive a payload shrink.
            let cc = (packet.data[0] & 0x0F) as usize;
            let header_len = RTP_HEADER_MIN_SIZE + cc * 4;
            if packet.data.len() <= header_len {
                return None;
            }
            self.filter_into(&packet.data[header_len..], scratch);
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

    // ── Internal helpers ────────────────────────────────────────────────

    fn handle_pat(&mut self, pkt: &[u8]) {
        // A PAT announcing the next one (`current_next_indicator` 0) is not
        // the PAT in force, nor is a PMT so announced the program's
        // (`handle_pmt` passes over it). Read as the PAT,
        // one leaving out the target program emptied the allowed PIDs, so
        // every ES packet was dropped until the next PAT and PMT in force,
        // at every repetition. The PAT in force may sit behind one in the
        // same packet (`pat_section_offset`).
        let Some(sec_off) = super::ts_parse::pat_section_offset(pkt) else {
            return;
        };
        if sec_off + 8 > TS_PACKET_SIZE {
            return;
        }
        let ts_id = ((pkt[sec_off + 3] as u16) << 8) | pkt[sec_off + 4] as u16;
        let version = (pkt[sec_off + 5] >> 1) & 0x1F;

        let programs = super::ts_parse::parse_pat_programs_at(pkt, sec_off);
        let pmt_pid = programs
            .iter()
            .find(|(num, _)| *num == self.target_program)
            .map(|(_, pid)| *pid);
        self.target_pmt_pid_shared = pmt_pid
            .is_some_and(|p| programs.iter().filter(|(_, pid)| *pid == p).count() > 1);

        // If the target disappeared from the PAT, drop the cached PAT
        // and clear allowed_pids so subsequent ES packets get filtered out
        // until the program reappears.
        let target_changed = match (self.target_pmt_pid, pmt_pid) {
            (Some(a), Some(b)) => a != b,
            (None, Some(_)) => true,
            (Some(_), None) => true,
            (None, None) => false,
        };

        if pmt_pid.is_none() {
            self.target_pmt_pid = None;
            self.allowed_pids.clear();
            self.cached_pat = None;
            self.last_pmt_version = None;
            self.pmt_asm.reset();
            self.last_pat_version = Some(version);
            self.transport_stream_id = ts_id;
            return;
        }

        // Skip regenerating if version is unchanged AND PMT PID hasn't moved.
        if !target_changed && self.last_pat_version == Some(version) {
            return;
        }

        if target_changed {
            // PMT PID changed — wipe ES set so the next PMT can repopulate.
            self.allowed_pids.clear();
            self.last_pmt_version = None;
            self.pmt_asm.reset();
        }

        self.target_pmt_pid = pmt_pid;
        self.transport_stream_id = ts_id;
        self.last_pat_version = Some(version);
        self.cached_pat = Some(self.build_synthetic_pat());
    }

    /// Take one packet of the target PMT PID and, when it completes the
    /// target program's PMT, allow the streams that PMT names.
    ///
    /// A PMT PID may carry other tables ahead of the PMT (ATSC / DigiCipher
    /// 0xC0 sections), other programs' PMTs and a PMT announcing the next
    /// one; which section is the program's is [`pmt_section_offset_for`]'s
    /// rule. Up to v0.119.0 only the PMT's first packet was read, so the
    /// streams listed past it were dropped while the PMT, passed through
    /// whole, still named them.
    fn handle_pmt(&mut self, pkt: &[u8]) {
        // The target's own PMT starts in this packet, whether or not it ends
        // in it: no other program's PMT stands in for it.
        let own_pmt_starts = ts_pusi(pkt) && pmt_section_offset(pkt, Some(self.target_program)).is_some();
        let any_program = !self.target_pmt_pid_shared && !own_pmt_starts;

        let mut own = None;
        let mut first = None;
        for (section, spanned) in self.pmt_asm.push_packet(pkt).with_span() {
            if section[0] != 0x02 || announces_next(section, 0) {
                continue;
            }
            // Pieced together from several packets, a section may hold
            // another's bytes behind a loss the CC did not show. One that
            // came whole in its packet is read as it always was.
            if spanned && mpeg2_crc32(section) != 0 {
                continue;
            }
            let Some(pmt) = PmtPids::parse(section) else {
                continue;
            };
            if pmt.program_number == self.target_program {
                own = Some(pmt);
                break;
            }
            first = first.or(Some(pmt));
        }
        let Some(pmt) = own.or(first.filter(|_| any_program)) else {
            return;
        };

        if self.last_pmt_version == Some(pmt.version) {
            return;
        }
        self.last_pmt_version = Some(pmt.version);
        self.allowed_pids.clear();
        self.allowed_pids.extend(self.target_pmt_pid);
        self.allowed_pids.extend(pmt.es_pids);
        if pmt.pcr_pid != 0x1FFF {
            self.allowed_pids.insert(pmt.pcr_pid);
        }
    }

    /// Build a fresh single-program PAT TS packet pointing at `target_pmt_pid`.
    /// CC bits are zeroed; the emitter patches them per packet.
    fn build_synthetic_pat(&self) -> [u8; TS_PACKET_SIZE] {
        let pmt_pid = self.target_pmt_pid.unwrap_or(0);
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];

        // TS header
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40; // PUSI = 1, TEI = 0, transport_priority = 0, PID hi = 0
        pkt[2] = 0x00; // PID lo = 0 (PAT_PID)
        pkt[3] = 0x10; // scrambling=00, AFC=01 (payload only), CC=0
        // pointer_field
        pkt[4] = 0x00;

        // PSI section starts at offset 5
        // PAT section: table_id(1) + len(2) + ts_id(2) + ver/cni(1) +
        //              section_no(1) + last_section(1) + 1 entry (4) + crc(4)
        // section_length covers from after the length field through CRC:
        //   ts_id(2) + ver/cni(1) + section_no(1) + last_section(1) +
        //   entry(4) + crc(4) = 13 bytes
        let section_length: u16 = 13;
        pkt[5] = 0x00; // table_id = PAT
        pkt[6] = 0xB0 | (((section_length >> 8) & 0x0F) as u8); // syntax=1, '0', reserved=11, len hi
        pkt[7] = (section_length & 0xFF) as u8;
        pkt[8] = (self.transport_stream_id >> 8) as u8;
        pkt[9] = (self.transport_stream_id & 0xFF) as u8;
        pkt[10] = 0xC1; // reserved=11, version=0, current_next=1
        pkt[11] = 0x00; // section_number
        pkt[12] = 0x00; // last_section_number

        // Single program entry
        pkt[13] = (self.target_program >> 8) as u8;
        pkt[14] = (self.target_program & 0xFF) as u8;
        pkt[15] = 0xE0 | (((pmt_pid >> 8) & 0x1F) as u8); // reserved=111, pid hi
        pkt[16] = (pmt_pid & 0xFF) as u8;

        // CRC32 covers the section from table_id (offset 5) up to but not
        // including the CRC bytes themselves. Section ends at:
        //   section_start + 3 + section_length
        // = 5 + 3 + 13 = 21
        // CRC bytes occupy 17..21.
        let crc = mpeg2_crc32(&pkt[5..17]);
        pkt[17] = (crc >> 24) as u8;
        pkt[18] = (crc >> 16) as u8;
        pkt[19] = (crc >> 8) as u8;
        pkt[20] = crc as u8;
        // The remaining bytes (21..188) are already 0xFF padding.

        pkt
    }
}

/// What the filter needs of a PMT section.
struct PmtPids {
    program_number: u16,
    version: u8,
    pcr_pid: u16,
    es_pids: Vec<u16>,
}

impl PmtPids {
    /// Read a complete PMT section (`table_id` .. CRC_32). `None` when it is
    /// too short to hold a PMT header. An ES entry running past the section
    /// ends the list, keeping those before it.
    fn parse(section: &[u8]) -> Option<Self> {
        if section.len() < 16 {
            return None;
        }
        let body_end = section.len() - 4;
        let program_info_length = (((section[10] & 0x0F) as usize) << 8) | section[11] as usize;
        let mut es_pids = Vec::new();
        let mut pos = 12 + program_info_length;
        while pos + 5 <= body_end {
            es_pids.push(((section[pos + 1] as u16 & 0x1F) << 8) | section[pos + 2] as u16);
            pos += 5 + ((((section[pos + 3] & 0x0F) as usize) << 8) | section[pos + 4] as usize);
        }
        Some(Self {
            program_number: u16::from_be_bytes([section[3], section[4]]),
            version: (section[5] >> 1) & 0x1F,
            pcr_pid: ((section[8] as u16 & 0x1F) << 8) | section[9] as u16,
            es_pids,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a synthetic PAT TS packet (same helper used by ts_parse tests).
    fn build_pat_packet(programs: &[(u16, u16)], with_nit: bool, version: u8) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40;
        pkt[2] = 0x00;
        pkt[3] = 0x10;
        pkt[4] = 0x00; // pointer_field
        let entries_count = programs.len() + if with_nit { 1 } else { 0 };
        let section_length = 5 + 4 * entries_count + 4;
        pkt[5] = 0x00; // table_id PAT
        pkt[6] = 0xB0 | (((section_length >> 8) as u8) & 0x0F);
        pkt[7] = (section_length & 0xFF) as u8;
        pkt[8] = 0x00; // ts_id hi
        pkt[9] = 0x01; // ts_id lo
        pkt[10] = 0xC1 | ((version & 0x1F) << 1); // version + current_next=1
        pkt[11] = 0x00;
        pkt[12] = 0x00;
        let mut pos = 13;
        if with_nit {
            pkt[pos] = 0x00;
            pkt[pos + 1] = 0x00;
            pkt[pos + 2] = 0xE0;
            pkt[pos + 3] = 0x10;
            pos += 4;
        }
        for (program_number, pmt_pid) in programs {
            pkt[pos] = (program_number >> 8) as u8;
            pkt[pos + 1] = (program_number & 0xFF) as u8;
            pkt[pos + 2] = 0xE0 | (((pmt_pid >> 8) as u8) & 0x1F);
            pkt[pos + 3] = (pmt_pid & 0xFF) as u8;
            pos += 4;
        }
        pkt
    }

    /// Build a synthetic PMT TS packet for `program_number` declaring the
    /// given (stream_type, es_pid) entries. PCR_PID is set to the first ES.
    fn build_pmt_packet(pmt_pid: u16, _program_number: u16, streams: &[(u8, u16)], version: u8) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40 | (((pmt_pid >> 8) as u8) & 0x1F);
        pkt[2] = (pmt_pid & 0xFF) as u8;
        pkt[3] = 0x10;
        pkt[4] = 0x00; // pointer_field
        // Section header: table_id + len(2) + program_number(2) + ver/cni(1)
        //   + section_no(1) + last_section(1) + reserved+pcr_pid(2) +
        //   reserved+program_info_length(2) = 12 bytes
        // Per-stream: stream_type(1) + reserved+pid(2) + reserved+es_info_len(2) = 5 bytes each
        // Trailer: CRC(4)
        let section_data_len = 9 + 5 * streams.len() + 4; // ts_id..end-of-loop + crc
        let section_length: u16 = section_data_len as u16;
        let pcr_pid = streams.first().map(|(_, p)| *p).unwrap_or(0x1FFF);

        pkt[5] = 0x02; // table_id = PMT
        pkt[6] = 0xB0 | (((section_length >> 8) & 0x0F) as u8);
        pkt[7] = (section_length & 0xFF) as u8;
        pkt[8] = 0x00; // program_number hi
        pkt[9] = 0x01; // program_number lo (placeholder; tests don't validate this)
        pkt[10] = 0xC1 | ((version & 0x1F) << 1);
        pkt[11] = 0x00;
        pkt[12] = 0x00;
        pkt[13] = 0xE0 | (((pcr_pid >> 8) as u8) & 0x1F);
        pkt[14] = (pcr_pid & 0xFF) as u8;
        pkt[15] = 0xF0; // reserved + program_info_length hi
        pkt[16] = 0x00; // program_info_length lo
        let mut pos = 17;
        for (stream_type, es_pid) in streams {
            pkt[pos] = *stream_type;
            pkt[pos + 1] = 0xE0 | (((es_pid >> 8) as u8) & 0x1F);
            pkt[pos + 2] = (es_pid & 0xFF) as u8;
            pkt[pos + 3] = 0xF0;
            pkt[pos + 4] = 0x00;
            pos += 5;
        }
        // CRC bytes — not validated by parse helper but fill in to be polite.
        let crc_section_end = 5 + 3 + section_length as usize;
        let crc = mpeg2_crc32(&pkt[5..crc_section_end - 4]);
        pkt[crc_section_end - 4] = (crc >> 24) as u8;
        pkt[crc_section_end - 3] = (crc >> 16) as u8;
        pkt[crc_section_end - 2] = (crc >> 8) as u8;
        pkt[crc_section_end - 1] = crc as u8;
        pkt
    }

    /// Build a 188-byte ES TS packet for `pid` carrying dummy payload.
    fn build_es_packet(pid: u16, cc: u8) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = ((pid >> 8) as u8) & 0x1F;
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x10 | (cc & 0x0F);
        pkt
    }

    fn make_mpts_2programs(pat_version: u8, pmt_version: u8) -> Vec<u8> {
        // PAT advertises programs 1 (PMT 0x1000) and 2 (PMT 0x1500).
        // Program 1: video PID 0x1100, audio PID 0x1101.
        // Program 2: video PID 0x1600, audio PID 0x1601.
        // (All PIDs stay within the 13-bit MPEG-TS PID range, max 0x1FFF.)
        let mut buf = Vec::new();
        buf.extend_from_slice(&build_pat_packet(&[(1, 0x1000), (2, 0x1500)], false, pat_version));
        buf.extend_from_slice(&build_pmt_packet(0x1000, 1, &[(0x1B, 0x1100), (0x0F, 0x1101)], pmt_version));
        buf.extend_from_slice(&build_pmt_packet(0x1500, 2, &[(0x1B, 0x1600), (0x0F, 0x1601)], pmt_version));
        buf.extend_from_slice(&build_es_packet(0x1100, 0));
        buf.extend_from_slice(&build_es_packet(0x1101, 0));
        buf.extend_from_slice(&build_es_packet(0x1600, 0));
        buf.extend_from_slice(&build_es_packet(0x1601, 0));
        // Throw in an unrelated PID that should be filtered away too.
        buf.extend_from_slice(&build_es_packet(0x1700, 0));
        buf
    }

    /// VH1.ts (ATSC / DigiCipher): the PMT sits behind a 0xC0 section on
    /// its PID. The filter used to read only the pointer-target table, so
    /// an MPTS → SPTS output of such a program carried PAT and PMT only.
    #[test]
    fn pmt_behind_a_private_section_allows_its_es() {
        use crate::engine::ts_test_fixtures::{vh1_pat_packet, vh1_pmt_packet};
        let mut filter = TsProgramFilter::new(2010);
        let mut input = vh1_pat_packet().to_vec();
        input.extend_from_slice(&vh1_pmt_packet());
        for pid in [0x0E0Fu16, 0x0E10, 0x0E11, 0x0999] {
            input.extend_from_slice(&build_es_packet(pid, 0));
        }
        let mut out = Vec::new();
        filter.filter_into(&input, &mut out);
        let pids: Vec<u16> = out.chunks(TS_PACKET_SIZE).map(ts_pid).collect();
        assert_eq!(pids, vec![0, 0x31, 0x0E0F, 0x0E10, 0x0E11]);
    }

    /// A PAT that leaves the target program out, and a PMT for it naming
    /// other streams, each announcing the next table
    /// (`current_next_indicator` 0), change nothing: the program's streams
    /// still pass, and the PAT the filter sends is the one in force. Read as
    /// the tables in force, the PAT emptied the allowed PIDs and the PMT
    /// swapped them, and every ES packet was dropped until the source sent
    /// the tables in force again.
    #[test]
    fn announced_tables_leave_the_programs_streams_passing() {
        use crate::engine::ts_test_fixtures::{announced, announced_section, packetize_sections, pmt_section};
        let mut filter = TsProgramFilter::new(2);
        let mut out = Vec::new();
        filter.filter_into(&make_mpts_2programs(0, 0), &mut out);
        let next_pmt = announced_section(pmt_section(2, 1, 0x1602, &[], &[(0x1B, 0x1602, &[])]));
        let mut input = announced(build_pat_packet(&[(1, 0x1000)], false, 1)).to_vec();
        input.extend_from_slice(&packetize_sections(0x1500, &[&next_pmt], 1)[0]);
        input.extend_from_slice(&build_es_packet(0x1600, 1));
        input.extend_from_slice(&build_es_packet(0x1602, 0));
        let mut out = Vec::new();
        filter.filter_into(&input, &mut out);
        let pids: Vec<u16> = out.chunks(TS_PACKET_SIZE).map(ts_pid).collect();
        assert_eq!(pids, vec![PAT_PID, 0x1500, 0x1600]);
        assert_eq!(parse_pat_programs(&out[..TS_PACKET_SIZE]), vec![(2, 0x1500)], "the PAT in force");
    }

    /// A source announcing its next PAT may send it ahead of the PAT in
    /// force in every PAT packet. A filter starting then reads the PAT in
    /// force behind it, and its version: passing the whole packet over, it
    /// never learned the program's PMT PID, so the output carried no PAT, no
    /// PMT and no ES until the source applied the next PAT (edge#212). When
    /// the source applies it, the program moves with it.
    #[test]
    fn a_pat_in_force_behind_the_next_one_is_read() {
        use crate::engine::ts_test_fixtures::next_pat_then_pat_in_force;
        let mut filter = TsProgramFilter::new(2);
        let both = next_pat_then_pat_in_force(&[(2, 0x1510)], &[(1, 0x1000), (2, 0x1500)], 0, 0);
        let mut input = both.to_vec();
        input.extend_from_slice(&build_pmt_packet(0x1500, 2, &[(0x1B, 0x1600)], 0));
        input.extend_from_slice(&build_es_packet(0x1600, 0));
        input.extend_from_slice(&build_es_packet(0x1100, 0));
        let mut out = Vec::new();
        filter.filter_into(&input, &mut out);
        let pids: Vec<u16> = out.chunks(TS_PACKET_SIZE).map(ts_pid).collect();
        assert_eq!(pids, vec![PAT_PID, 0x1500, 0x1600]);
        let pat_out = parse_pat_programs(&out[..TS_PACKET_SIZE]);
        assert_eq!(pat_out, vec![(2, 0x1500)], "the PAT in force");
        // The source applies the PAT it announced (version 1).
        let mut input = build_pat_packet(&[(2, 0x1510)], false, 1).to_vec();
        input.extend_from_slice(&build_pmt_packet(0x1510, 2, &[(0x1B, 0x1602)], 0));
        input.extend_from_slice(&build_es_packet(0x1602, 0));
        let mut out = Vec::new();
        filter.filter_into(&input, &mut out);
        let pids: Vec<u16> = out.chunks(TS_PACKET_SIZE).map(ts_pid).collect();
        assert_eq!(pids, vec![PAT_PID, 0x1510, 0x1602], "the PAT applied");
    }

    /// A PAT in force behind the next one that runs past the packet is
    /// passed over, so the filter keeps the whole PAT in force it read
    /// before the announcement. Read clipped to the packet, an MPTS of 24
    /// programs lost programs 16 to 24, and a filter for program 24 sent no
    /// PAT, no PMT and no ES for as long as the source announced its next
    /// PAT (edge#212).
    #[test]
    fn a_pat_in_force_running_past_the_packet_behind_the_next_one_keeps_the_program() {
        use crate::engine::ts_test_fixtures::{next_pat_then_pat_in_force_unit, pat_packet};
        let now: Vec<(u16, u16)> = (1..=24).map(|p| (p, 0x1000 + p)).collect();
        let next: Vec<(u16, u16)> = (1..=24).map(|p| (p, 0x1100 + p)).collect();
        let mut filter = TsProgramFilter::new(24);
        let pmt = build_pmt_packet(0x1018, 24, &[(0x1B, 0x200)], 0);
        let mut input = pat_packet(&now, 0, 0).to_vec();
        input.extend_from_slice(&pmt);
        input.extend_from_slice(&build_es_packet(0x200, 0));
        let mut out = Vec::new();
        filter.filter_into(&input, &mut out);
        let pids: Vec<u16> = out.chunks(TS_PACKET_SIZE).map(ts_pid).collect();
        assert_eq!(pids, vec![PAT_PID, 0x1018, 0x200], "before the announcement");
        // The source announces its next PAT, packed ahead of the PAT in force.
        let unit = next_pat_then_pat_in_force_unit(&next, &now, 0, 1);
        assert_eq!(unit.len(), 2, "the PAT in force runs into a second packet");
        let mut input = unit.concat();
        input.extend_from_slice(&pmt);
        input.extend_from_slice(&build_es_packet(0x200, 1));
        let mut out = Vec::new();
        filter.filter_into(&input, &mut out);
        let pids: Vec<u16> = out.chunks(TS_PACKET_SIZE).map(ts_pid).collect();
        assert_eq!(pids, vec![PAT_PID, PAT_PID, 0x1018, 0x200], "during it");
        assert_eq!(parse_pat_programs(&out[..TS_PACKET_SIZE]), vec![(24, 0x1018)]);
    }

    /// Two programs sharing one PMT PID: each program's filter follows its
    /// own PMT section, not whichever comes first in the packet.
    #[test]
    fn shared_pmt_pid_matches_on_program_number() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let p1 = pmt_section(1, 0, 0x101, &[], &[(0x1B, 0x101, &[])]);
        let p2 = pmt_section(2, 0, 0x201, &[], &[(0x1B, 0x201, &[])]);
        let mut input = pat_packet(&[(1, 0x40), (2, 0x40)], 0, 0).to_vec();
        input.extend_from_slice(&packetize_sections(0x40, &[&p1, &p2], 0)[0]);
        input.extend_from_slice(&build_es_packet(0x101, 0));
        input.extend_from_slice(&build_es_packet(0x201, 0));
        let mut filter = TsProgramFilter::new(2);
        let mut out = Vec::new();
        filter.filter_into(&input, &mut out);
        let pids: Vec<u16> = out.chunks(TS_PACKET_SIZE).map(ts_pid).collect();
        assert_eq!(pids, vec![0, 0x40, 0x201]);
    }

    /// A PMT of `program` over two packets: 15 streams with language
    /// descriptors, the last (the returned PID) named in the second.
    fn two_packet_pmt(program: u16, version: u8) -> (Vec<u8>, u16) {
        let lang = [0x0A, 0x04, b'f', b'r', b'a', 0x00, 0x52, 0x01, 0x01];
        let mut es: Vec<(u8, u16, &[u8])> = vec![(0x1B, 0x100, &[])];
        es.extend((0..15).map(|i| (0x06, 0x200 + i, lang.as_slice())));
        let pmt = crate::engine::ts_test_fixtures::pmt_section(program, version, 0x100, &[], &es);
        assert!((184..300).contains(&pmt.len()), "two packets");
        (pmt, 0x20E)
    }

    /// Filter `input` and return the PIDs that came out.
    fn pids_out(filter: &mut TsProgramFilter, input: &[u8]) -> Vec<u16> {
        let mut out = Vec::new();
        filter.filter_into(input, &mut out);
        out.chunks(TS_PACKET_SIZE).map(ts_pid).collect()
    }

    /// A broadcast PMT runs past one packet, and its last streams are named
    /// in the second. The filter read the first packet only, so an audio,
    /// subtitle or SCTE-35 stream listed late was dropped although the PMT
    /// it sent still named it (TNT Paris 2306 lost its DVB subtitles).
    #[test]
    fn streams_listed_past_the_pmts_first_packet_pass() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet};
        let (pmt, last_pid) = two_packet_pmt(7, 0);
        let mut input = pat_packet(&[(7, 0x40), (8, 0x50)], 0, 0).to_vec();
        input.extend_from_slice(&packetize_sections(0x40, &[&pmt], 0).concat());
        input.extend_from_slice(&build_es_packet(0x100, 0));
        input.extend_from_slice(&build_es_packet(last_pid, 0));
        input.extend_from_slice(&build_es_packet(0x300, 0));
        let mut filter = TsProgramFilter::new(7);
        assert_eq!(pids_out(&mut filter, &input), vec![0, 0x40, 0x40, 0x100, last_pid]);
    }

    /// The last ES entry of a PMT at every offset across the end of the
    /// first packet, whole or split by it: it passes wherever it falls.
    #[test]
    fn the_last_stream_passes_wherever_its_entry_falls() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let info = [0xFFu8; 190];
        for pad in 140..info.len() {
            // pointer_field and section header end at packet offset 17.
            let pmt = pmt_section(7, 0, 0x101, &info[..pad], &[(0x1B, 0x101, &[]), (0x06, 0x1BF, &[])]);
            let mut input = pat_packet(&[(7, 0x40)], 0, 0).to_vec();
            let pmt = packetize_sections(0x40, &[&pmt], 0);
            input.extend_from_slice(&pmt.concat());
            input.extend_from_slice(&build_es_packet(0x101, 0));
            input.extend_from_slice(&build_es_packet(0x1BF, 0));
            let mut expect = vec![0];
            expect.extend(pmt.iter().map(|_| 0x40));
            expect.extend([0x101, 0x1BF]);
            let mut filter = TsProgramFilter::new(7);
            assert_eq!(pids_out(&mut filter, &input), expect, "last ES entry at packet offset {}", 22 + pad);
        }
    }

    /// A two-packet PMT with its second packet lost, or replaced by another
    /// PMT's, changes nothing; the next whole one does.
    #[test]
    fn a_pmt_missing_a_packet_leaves_the_streams_as_they_were() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let small = pmt_section(7, 0, 0x100, &[], &[(0x1B, 0x100, &[])]);
        let (big, last_pid) = two_packet_pmt(7, 1);
        let mut input = pat_packet(&[(7, 0x40)], 0, 0).to_vec();
        input.extend_from_slice(&packetize_sections(0x40, &[&small], 0).concat());
        let mut filter = TsProgramFilter::new(7);
        pids_out(&mut filter, &input);

        // Its second packet is lost: the next payload is the PMT again.
        let es = [build_es_packet(0x100, 0), build_es_packet(last_pid, 0)].concat();
        let mut input = packetize_sections(0x40, &[&big], 1)[0].to_vec();
        input.extend_from_slice(&es);
        assert_eq!(pids_out(&mut filter, &input), vec![0x40, 0x100], "first packet only");
        // A second packet whose bytes are damaged fails the CRC.
        let mut pkts = packetize_sections(0x40, &[&big], 2);
        pkts[1][4] ^= 0x01;
        let mut input = pkts.concat();
        input.extend_from_slice(&es);
        assert_eq!(pids_out(&mut filter, &input), vec![0x40, 0x40, 0x100], "damaged");
        // A second packet with a gap in the CC before it.
        let mut pkts = packetize_sections(0x40, &[&big], 4);
        pkts[1][3] = 0x10 | 7;
        let mut input = pkts.concat();
        input.extend_from_slice(&es);
        assert_eq!(pids_out(&mut filter, &input), vec![0x40, 0x40, 0x100], "CC gap");
        // Whole.
        let mut input = packetize_sections(0x40, &[&big], 8).concat();
        input.extend_from_slice(&es);
        assert_eq!(pids_out(&mut filter, &input), vec![0x40, 0x40, 0x100, last_pid], "whole");
    }

    /// Another program's PMT ahead of the target's on a PMT PID the PAT
    /// gives to the target alone, the target's running into the next
    /// packet: the other one does not stand in for it.
    #[test]
    fn another_programs_pmt_does_not_stand_in_for_one_still_arriving() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let other = pmt_section(9, 0, 0x300, &[], &[(0x1B, 0x300, &[])]);
        let (own, last_pid) = two_packet_pmt(7, 0);
        let mut input = pat_packet(&[(7, 0x40)], 0, 0).to_vec();
        let pmts = packetize_sections(0x40, &[&other, &own], 0);
        assert_eq!(pmts.len(), 2);
        input.extend_from_slice(&pmts.concat());
        input.extend_from_slice(&build_es_packet(0x300, 0));
        input.extend_from_slice(&build_es_packet(last_pid, 0));
        let mut filter = TsProgramFilter::new(7);
        assert_eq!(pids_out(&mut filter, &input), vec![0, 0x40, 0x40, last_pid]);
    }

    /// A PMT whose program_number disagrees with the PAT is still the
    /// program's where the PAT gives its PID to no other, at two packets as
    /// at one.
    #[test]
    fn a_two_packet_pmt_numbered_otherwise_than_the_pat_is_taken() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet};
        let (pmt, last_pid) = two_packet_pmt(1, 0);
        let mut input = pat_packet(&[(7, 0x40)], 0, 0).to_vec();
        input.extend_from_slice(&packetize_sections(0x40, &[&pmt], 0).concat());
        input.extend_from_slice(&build_es_packet(last_pid, 0));
        let mut filter = TsProgramFilter::new(7);
        assert_eq!(pids_out(&mut filter, &input), vec![0, 0x40, 0x40, last_pid]);
    }

    /// A new PMT version dropping the late stream stops it.
    #[test]
    fn a_new_pmt_version_drops_the_stream_it_leaves_out() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let (big, last_pid) = two_packet_pmt(7, 0);
        let mut input = pat_packet(&[(7, 0x40)], 0, 0).to_vec();
        input.extend_from_slice(&packetize_sections(0x40, &[&big], 0).concat());
        let small = pmt_section(7, 1, 0x100, &[], &[(0x1B, 0x100, &[])]);
        input.extend_from_slice(&packetize_sections(0x40, &[&small], 2).concat());
        input.extend_from_slice(&build_es_packet(0x100, 0));
        input.extend_from_slice(&build_es_packet(last_pid, 0));
        let mut filter = TsProgramFilter::new(7);
        assert_eq!(pids_out(&mut filter, &input), vec![0, 0x40, 0x40, 0x40, 0x100]);
    }

    #[test]
    fn filter_keeps_only_selected_program_pids() {
        let mut filter = TsProgramFilter::new(2);
        let mpts = make_mpts_2programs(0, 0);
        let mut out = Vec::new();
        filter.filter_into(&mpts, &mut out);

        // Expected packets in `out`:
        //   * 1 synthetic PAT (replacing the original)
        //   * 1 PMT for program 2 (PID 0x1500)
        //   * 1 ES PID 0x1600
        //   * 1 ES PID 0x1601
        // = 4 × 188-byte packets. Program 1's PMT/ES and the unrelated 0x1700
        // PID must be dropped.
        assert_eq!(out.len(), 4 * TS_PACKET_SIZE);

        // Walk the output and check the PIDs we got.
        let mut pids: Vec<u16> = Vec::new();
        for chunk in out.chunks_exact(TS_PACKET_SIZE) {
            pids.push(ts_pid(chunk));
        }
        assert_eq!(pids, vec![PAT_PID, 0x1500, 0x1600, 0x1601]);
    }

    #[test]
    fn filter_drops_target_program_packets_when_program_absent() {
        let mut filter = TsProgramFilter::new(7); // not present in stream
        let mpts = make_mpts_2programs(0, 0);
        let mut out = Vec::new();
        filter.filter_into(&mpts, &mut out);
        // Nothing should pass through — no PAT, no PMTs, no ES.
        assert!(out.is_empty(), "expected empty output, got {} bytes", out.len());
    }

    #[test]
    fn synthetic_pat_round_trips_through_parse_pat_programs() {
        let mut filter = TsProgramFilter::new(2);
        let mpts = make_mpts_2programs(0, 0);
        let mut out = Vec::new();
        filter.filter_into(&mpts, &mut out);
        assert!(out.len() >= TS_PACKET_SIZE);

        // The first packet in the output is the synthetic PAT.
        let pat_pkt = &out[..TS_PACKET_SIZE];
        let programs = parse_pat_programs(pat_pkt);
        assert_eq!(programs, vec![(2, 0x1500)]);
    }

    /// Reproducer for the production bug: feed the real MPTS file into the
    /// filter in 1316-byte (7 × 188) chunks the way `output_udp.rs` delivers
    /// each broadcast packet, and verify both programs still emit data.
    #[test]
    fn filter_real_mpts_chunked_program_2_emits_data() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../testbed/quality/refs/ref_mpts_60s.ts"
        );
        let Ok(data) = std::fs::read(path) else {
            eprintln!("skipping, fixture missing at {path}");
            return;
        };
        const CHUNK: usize = 7 * TS_PACKET_SIZE; // 1316, matches UDP datagram

        for target in [1u16, 2u16] {
            let mut filter = TsProgramFilter::new(target);
            let mut total = Vec::new();
            for chunk in data.chunks(CHUNK) {
                let mut out = Vec::new();
                filter.filter_into(chunk, &mut out);
                total.extend_from_slice(&out);
            }
            assert!(
                !total.is_empty(),
                "chunked filter for program {target} produced 0 bytes from {} byte MPTS",
                data.len()
            );
        }
    }

    /// Real-fixture test: load the testbed reference MPTS file (2 programs)
    /// and run the filter targeting program 2. Reproduces the bug where the
    /// filter produces zero output for any program > 1 against real
    /// ffmpeg-emitted MPTS data.
    #[test]
    fn filter_real_mpts_program_2_emits_data() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../testbed/quality/refs/ref_mpts_60s.ts"
        );
        let Ok(data) = std::fs::read(path) else {
            // Fixture missing — skip rather than fail in environments without
            // the testbed checkout.
            eprintln!("skipping real-MPTS test, fixture not found at {path}");
            return;
        };
        // Verify the source PAT contains both programs first.
        // First PAT packet is at offset 188 in this file (after a leading
        // null packet) but a robust scan finds it.
        let mut pat_programs = None;
        for chunk in data.chunks_exact(TS_PACKET_SIZE).take(20) {
            if chunk[0] == TS_SYNC_BYTE && ts_pid(chunk) == PAT_PID && ts_pusi(chunk) {
                pat_programs = Some(parse_pat_programs(chunk));
                break;
            }
        }
        let programs = pat_programs.expect("no PAT in first 20 packets of fixture");
        assert!(
            programs.iter().any(|(n, _)| *n == 1),
            "fixture PAT missing program 1: {programs:?}"
        );
        assert!(
            programs.iter().any(|(n, _)| *n == 2),
            "fixture PAT missing program 2: {programs:?}"
        );

        // Run the filter on the entire file targeting program 2.
        let mut filter = TsProgramFilter::new(2);
        let mut out = Vec::new();
        filter.filter_into(&data, &mut out);
        assert!(
            !out.is_empty(),
            "filter for program 2 produced 0 bytes from a {}-byte real MPTS file containing program 2",
            data.len()
        );

        // Sanity: filter for program 1 also produces data.
        let mut filter1 = TsProgramFilter::new(1);
        let mut out1 = Vec::new();
        filter1.filter_into(&data, &mut out1);
        assert!(!out1.is_empty(), "filter for program 1 also produced 0 bytes");
    }

    #[test]
    fn filter_handles_pat_version_bump_dropping_target() {
        let mut filter = TsProgramFilter::new(2);

        // Round 1: programs {1,2}, target=2 → 4 packets emitted as before.
        let mpts_v0 = make_mpts_2programs(0, 0);
        let mut out = Vec::new();
        filter.filter_into(&mpts_v0, &mut out);
        assert_eq!(out.len(), 4 * TS_PACKET_SIZE);

        // Round 2: PAT bumps to v1 listing only programs {1, 3} — target 2 gone.
        // Build a fresh stream containing the new PAT and some ES of program 1.
        let mut mpts_v1 = Vec::new();
        mpts_v1.extend_from_slice(&build_pat_packet(&[(1, 0x1000), (3, 0x1A00)], false, 1));
        mpts_v1.extend_from_slice(&build_pmt_packet(0x1000, 1, &[(0x1B, 0x1100)], 0));
        mpts_v1.extend_from_slice(&build_es_packet(0x1100, 0));
        // Stale ES packets from program 2 still arriving — should be dropped.
        mpts_v1.extend_from_slice(&build_es_packet(0x1600, 0));
        mpts_v1.extend_from_slice(&build_es_packet(0x1601, 0));

        let mut out2 = Vec::new();
        filter.filter_into(&mpts_v1, &mut out2);
        assert!(out2.is_empty(), "after target program disappears, output must be empty (got {} bytes)", out2.len());
    }
}
