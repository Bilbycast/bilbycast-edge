// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Every parameter set a passthrough source uses, by id — what its CMAF init
//! has to carry.
//!
//! A decoder keeps parameter sets by id, and a slice names the PPS it decodes
//! against (`pic_parameter_set_id` in H.264, `slice_pic_parameter_set_id` in
//! HEVC), which names its SPS, which in HEVC names its VPS. An `avc1` / `hvc1`
//! sample entry carries them out of band only — the samples are stripped of
//! theirs (`nalu::filter_frame_nalus_h264` / `_h265`) — so every id a slice
//! can name has to be in the init's `avcC` / `hvcC`.
//!
//! The track used to be built from the demuxer's cache, which holds one set of
//! each kind, the last one seen. A source whose random-access points carry
//! more than one PPS — the 770_H capture sends VPS0, SPS0, PPS0, PPS1, PPS2 at
//! every IRAP and its slices name PPS0 and PPS1 — ended every IRAP with PPS2
//! in the cache, so the init carried PPS2 alone and every frame failed to
//! decode with "PPS id out of range" (bilbycast-edge#204). The cache was also
//! read after the whole datagram had been demuxed, so the sets it held could
//! belong to a frame later in the batch than the one being handled.
//!
//! [`ParamSetCollector`] keeps a table per kind, by id, fed one access unit
//! at a time in decode order. Its rule, the **sequence epoch**:
//!
//! - (a) Every access unit, random-access or not, merges its sets in by id,
//!   the last of an id winning — a set replaced under its id with new bytes
//!   always wins, and a random-access point's own sets, the latest in decode
//!   order, override what was sent before it.
//! - (b) An access unit bringing an SPS or VPS the table does not hold with
//!   exactly those bytes — a new id, or other bytes under a held one —
//!   starts a new coded sequence where it is a random-access point, or where
//!   it replaces, with other bytes, a set the table holds under that id: the
//!   SPS or VPS itself, or a PPS beside it. From that access unit on the
//!   collector records which ids of each kind arrive. One bringing only new
//!   ids between random-access points, replacing nothing, starts nothing —
//!   its sets are merged in like a PPS sent there — so a source that adds an
//!   SPS id mid-stream, or sends two each riding pictures in turn, keeps
//!   every one; it used to start a sequence there, and the next
//!   random-access point carrying no sets cut the table down to that one SPS,
//!   generation after generation. While a sequence waits for its
//!   random-access point, another access unit that would start one starts it
//!   again only if it replaces, with other bytes, a set — of any kind — that
//!   the sequence sent; otherwise it joins it. So a random-access point
//!   bringing a new SPS or VPS with no sequence open leaves each kind it
//!   carries at exactly its own sets, as every random-access point carrying
//!   a kind did before edge#212, and a source whose new sets come ahead of
//!   its IDR, set by set, is one sequence, the IDR adding its own.
//! - (c) At the first random-access point at or after a sequence start, each
//!   kind that has recorded ids is cut down to exactly those ids, and the
//!   recording ends. Kinds with nothing recorded are left as they were. When
//!   the new SPS rides the random-access point itself — the normal case —
//!   that kind holds exactly the sets the access unit carried. The cut is
//!   made before that access unit's own sets go in: they are among the ids
//!   recorded, so it never drops them, and the room it frees in a full
//!   `avcC` list is theirs.
//! - (d) A reset (a new collector: an output's start, a stream
//!   discontinuity; or a change of codec) empties the table.
//!
//! So an id leaves the table only at a new sequence or a reset — or, in an
//! H.264 list as full as an `avcC` can describe (31 SPS, 255 PPS), when a
//! new id takes the place of the one sent longest ago, so the newest set
//! always goes in. A decoder
//! keeps every set it was sent until it is replaced, so a random-access point
//! that leaves an id out is no evidence it is dead, and neither is an id that
//! goes unused: an id first sent between random-access points — `BTS204.ts`
//! sends PPS1 only so, while its IDRs carry SPS0 and PPS0 — stays in the
//! table across the next random-access point, where the passthrough output's
//! rotation puts it into a new init generation, and stays there. A new SPS or
//! VPS is where an encoder changed, and the old PPSs may no longer parse
//! against it, so that is where its predecessor's extra ids are dropped —
//! whether its sets ride its first random-access point or come in an access
//! unit ahead of it replacing a set the table holds, as an encoder numbering
//! its sets as its predecessor did (from 0) does. The table always holds the
//! last set seen of every kind (unless one access unit carries more of a kind
//! than an `avcC` can hold: it keeps the first that fit), a superset of what
//! the single-slot cache held, and a source that sends the same sets at every
//! random-access point holds one stable table. It used to
//! be that a random-access point defined each kind it carried, which dropped
//! an id sent only between random-access points at the next one, before the
//! rotation check ever saw it (edge#212).
//!
//! What the table cannot tell apart it settles as the rule before edge#212
//! did. New sets sent ahead of a random-access point under ids none of the
//! held sets have, replacing nothing, stay beside the old sets, as when a
//! random-access point carrying no sets cut nothing: nothing tells them from
//! a source adding an id, so an encoder changed underneath that renumbers
//! its ids keeps the old ones too. And a random-access point bringing a new
//! SPS or VPS id defines each kind it carries, so a source sending SPS0 and
//! PPS0 in an access unit of their own ahead of an IDR that carries SPS1 and
//! PPS1 loses SPS0 and PPS0 at the first IDR after the table starts again
//! (an output's start, a discontinuity, an export window): its pictures
//! naming PPS0 in that GOP decode against an init without it, and its next
//! lead-in brings them back in one more generation. Nothing here tells that
//! lead-in from an encoder changing underneath with no discontinuity, its
//! new SPS id on its random-access point, whose old sets that point has to
//! drop: kept, the old SPS — the lowest id — would drive the `avcC` profile,
//! level and dimensions. A switch the output sees no discontinuity for is
//! that shape too. At a switch it does see, the table starts again, and the
//! demuxer's clean cut keeps the old source's sets out of it (see
//! `cmaf::handle_frame`).
//!
//! RTMP passthrough feeds the same table, one access unit at a time, for the
//! `avcC` / `hvcC` its FLV sequence header carries
//! (`output_rtmp::PassthroughVideo`, edge#211).
//!
//! A parameter set is stored under the id it names. One that names none — cut
//! short (a PES truncated by loss can end on a one-byte NAL), an id out of the
//! codec's range, or an HEVC set for a layer other than the base layer — is
//! ignored, never stored: it cannot be matched to what a slice names, and in
//! an init it is a record a strict decoder may refuse whole. So is one longer
//! than a configuration record's 16-bit length can describe: real ones are a
//! few hundred bytes at most, and with nothing else bounding an entry the
//! table could hold hundreds of them as long as a PES.
//!
//! Every read of source bytes here is bounds-checked: these NALs come off the
//! wire, and a panic would take the output's task down with it.

use super::codecs::{BitReader, read_profile_tier_level};
use super::fmp4::VideoCodec;
use super::nalu::{
    H264_NAL_PPS, H264_NAL_SPS, H265_NAL_PPS, H265_NAL_SPS, H265_NAL_VPS, h264_nal_type,
    h265_nal_type,
};

/// `numOfSequenceParameterSets` in an `avcC` is five bits.
const AVCC_MAX_SPS: usize = 31;
/// `numOfPictureParameterSets` in an `avcC` is eight bits.
const AVCC_MAX_PPS: usize = 255;

/// The shortest NAL taken for a parameter set. The smallest well-formed one of
/// any kind in either codec is an H.264 PPS: a one-byte header, 17 bits of
/// mandatory syntax and the stop bit — four bytes. Anything shorter is a
/// fragment of one.
const MIN_PARAM_SET_LEN: usize = 4;

/// The longest NAL taken for a parameter set: each `avcC` / `hvcC` entry
/// carries its length in sixteen bits, so a longer one cannot be written
/// into an init — it would go in under a truncated length, a malformed
/// record. A real parameter set is nowhere near it; one this long is corrupt.
const MAX_PARAM_SET_LEN: usize = u16::MAX as usize;

/// One parameter set: its id, and the NAL (no start code, no length prefix).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamSet {
    pub id: u32,
    pub nal: Vec<u8>,
}

/// The parameter sets a track carries, each list sorted by id with no id
/// twice. `vps` is empty for H.264.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParamSets {
    pub vps: Vec<ParamSet>,
    pub sps: Vec<ParamSet>,
    pub pps: Vec<ParamSet>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Vps,
    Sps,
    Pps,
}

impl ParamSets {
    /// One parameter set of each kind, as an encoder hands them over — the
    /// re-encoder's output and the tests. Each is kept whatever its bytes: the
    /// list has one entry, so nothing has to be found by its id, and the init
    /// it writes is the one a single-set track has always written. The id is
    /// read where it can be, and 0 otherwise.
    pub fn single(codec: VideoCodec, vps: Vec<u8>, sps: Vec<u8>, pps: Vec<u8>) -> Self {
        let entry = |kind: Kind, nal: Vec<u8>| {
            vec![ParamSet { id: read_id(codec, kind, &nal).unwrap_or(0), nal }]
        };
        Self {
            vps: match codec {
                VideoCodec::H264 => Vec::new(),
                VideoCodec::H265 => entry(Kind::Vps, vps),
            },
            sps: entry(Kind::Sps, sps),
            pps: entry(Kind::Pps, pps),
        }
    }

    /// Whether these are enough to describe a `codec` track: an SPS and a PPS,
    /// and for HEVC a VPS.
    pub fn is_complete(&self, codec: VideoCodec) -> bool {
        !self.sps.is_empty()
            && !self.pps.is_empty()
            && (codec == VideoCodec::H264 || !self.vps.is_empty())
    }

    /// Whether every set in `other` is here, under the same id with the same
    /// bytes. Extra sets here do not matter: a random-access point that leaves
    /// out an id the track carries is not a change, and rotating on it would
    /// churn generations on an encoder that re-sends a varying subset. No
    /// allocation — it runs on every IDR.
    pub fn contains_all(&self, other: &ParamSets) -> bool {
        fn covers(have: &[ParamSet], want: &[ParamSet]) -> bool {
            want.iter().all(|w| {
                have.binary_search_by_key(&w.id, |e| e.id).is_ok_and(|i| have[i].nal == w.nal)
            })
        }
        covers(&self.vps, &other.vps) && covers(&self.sps, &other.sps) && covers(&self.pps, &other.pps)
    }

    /// Whether every set in `other` has an entry here under its id, whatever
    /// its bytes. No allocation — RTMP passthrough asks it of every access
    /// unit, renewing its sequence header between key pictures only for a new
    /// id.
    pub fn has_every_id(&self, other: &ParamSets) -> bool {
        fn has(have: &[ParamSet], want: &[ParamSet]) -> bool {
            want.iter().all(|w| have.binary_search_by_key(&w.id, |e| e.id).is_ok())
        }
        has(&self.vps, &other.vps) && has(&self.sps, &other.sps) && has(&self.pps, &other.pps)
    }

    fn list(&self, kind: Kind) -> &[ParamSet] {
        match kind {
            Kind::Vps => &self.vps,
            Kind::Sps => &self.sps,
            Kind::Pps => &self.pps,
        }
    }

    fn list_mut(&mut self, kind: Kind) -> &mut Vec<ParamSet> {
        match kind {
            Kind::Vps => &mut self.vps,
            Kind::Sps => &mut self.sps,
            Kind::Pps => &mut self.pps,
        }
    }
}

/// One bit per id, per kind (indexed by `Kind as usize`): the ids a coded
/// sequence has sent since it started. 256 bits a kind covers H.264's PPS ids
/// 0..=255, the widest range; [`classify`] bounds every id below it, and an id
/// past it would be ignored rather than panic.
#[derive(Debug, Default, Clone, Copy)]
struct IdMarks([[u64; 4]; 3]);

impl IdMarks {
    fn mark(&mut self, kind: Kind, id: u32) {
        if let Some(word) = self.0[kind as usize].get_mut(id as usize / 64) {
            *word |= 1u64 << (id % 64);
        }
    }

    fn has(&self, kind: Kind, id: u32) -> bool {
        let word = self.0[kind as usize].get(id as usize / 64);
        word.is_some_and(|w| w & (1u64 << (id % 64)) != 0)
    }

    fn any(&self, kind: Kind) -> bool {
        self.0[kind as usize] != [0; 4]
    }

    fn merge(&mut self, other: &IdMarks) {
        for (mine, theirs) in self.0.iter_mut().zip(&other.0) {
            for (m, t) in mine.iter_mut().zip(theirs) {
                *m |= t;
            }
        }
    }
}

/// When each id was last sent, per kind (indexed by `Kind as usize`), on the
/// collector's own count of access units carrying parameter sets: which set
/// gives way when an `avcC` list is full. Boxed, so the collector stays small
/// where it is held by value.
#[derive(Debug)]
struct LastSent(Box<[[u64; 256]; 3]>);

impl Default for LastSent {
    fn default() -> Self {
        Self(Box::new([[0; 256]; 3]))
    }
}

/// The parameter sets a passthrough source has sent, by id, under the
/// sequence-epoch rule in the module docs. Fed every access unit, in decode
/// order, before the track is built from it or checked against it.
#[derive(Debug, Default)]
pub struct ParamSetCollector {
    /// The codec the table holds sets for. A change of codec starts the
    /// table again: an H.264 SPS read as HEVC is nonsense.
    codec: Option<VideoCodec>,
    sets: ParamSets,
    /// The ids of each kind sent since a new or changed SPS or VPS started a
    /// coded sequence, until the first random-access point at or after its
    /// start cuts each kind it sent down to them. `None` outside that span.
    sequence: Option<IdMarks>,
    /// When each id held was last sent, for a full `avcC` list.
    last_sent: LastSent,
    /// Access units carrying parameter sets taken in so far: the clock
    /// `last_sent` reads.
    clock: u64,
}

impl ParamSetCollector {
    /// Take in one access unit. `is_rap` is the access unit's random-access
    /// flag: the demuxer's keyframe flag (an IDR for H.264, any IRAP for
    /// HEVC), which on RTMP passthrough also includes H.264 recovery points
    /// of any count (`nalu::h264_is_sei_recovery_point`, edge#211) and on
    /// CMAF passthrough those of count 0 (`nalu::h264_recovery_frame_cnt`,
    /// edge#212).
    ///
    /// The access unit's sets are merged in by id (rule (a)). One bringing an
    /// SPS or VPS the table does not hold byte for byte starts a new coded
    /// sequence where it is a random-access point or replaces, with other
    /// bytes, a set of any kind the table holds — judged against the table
    /// before this access unit's own sets go in — and joins one already open
    /// unless the set it replaces is one that sequence sent (rule (b)). The
    /// first random-access point at or after that start cuts each kind the
    /// sequence has sent down to the ids it sent, before its own sets go in
    /// (rule (c)) — see the module docs for why an id leaves only there.
    ///
    /// On an access unit that carries no parameter set — almost all of them —
    /// this is one length check and one header byte per NAL, and on a
    /// random-access point one look at whether a sequence is open. An access
    /// unit carrying more ids of a kind than an `avcC` list holds has the ids
    /// past the first that fit left out, as if never sent, so every id it is
    /// taken for finds room. Taking in the same access unit twice leaves the
    /// table as once does: the second time every set taken from it is held,
    /// so it starts nothing, cuts nothing and makes no room — unless it
    /// carries one SPS or VPS id twice with different bytes, a broken stream,
    /// whose first copy is not held after either time.
    pub fn observe(&mut self, codec: VideoCodec, nalus: &[Vec<u8>], is_rap: bool) {
        if self.codec != Some(codec) {
            self.codec = Some(codec);
            self.sets = ParamSets::default();
            self.sequence = None;
        }
        // The ids taken from this access unit; whether it brings an SPS or
        // VPS the table does not hold byte for byte; whether a set of it, of
        // any kind, replaces with other bytes one the table holds; and
        // whether that set is one the open sequence sent.
        let mut carried: Option<IdMarks> = None;
        let mut taken = [0usize; 3];
        let mut new_sps_or_vps = false;
        let mut replaces = false;
        let mut replaces_sent = false;
        for nal in nalus {
            let Some((kind, id)) = classify(codec, nal) else {
                continue;
            };
            let marks = carried.get_or_insert_default();
            if !marks.has(kind, id) {
                if taken[kind as usize] == cap(codec, kind) {
                    continue;
                }
                taken[kind as usize] += 1;
                marks.mark(kind, id);
            }
            let list = self.sets.list(kind);
            match list.binary_search_by_key(&id, |e| e.id) {
                Ok(i) if list[i].nal == *nal => {}
                held => {
                    new_sps_or_vps |= kind != Kind::Pps;
                    if held.is_ok() {
                        replaces = true;
                        replaces_sent |= self.sequence.as_ref().is_some_and(|sent| sent.has(kind, id));
                    }
                }
            }
        }
        if let Some(carried) = &carried {
            let starts = new_sps_or_vps && (is_rap || replaces);
            if starts && (replaces_sent || self.sequence.is_none()) {
                self.sequence = Some(*carried);
            } else if let Some(sent) = self.sequence.as_mut() {
                sent.merge(carried);
            }
        }
        if is_rap && let Some(sent) = self.sequence.take() {
            for kind in [Kind::Vps, Kind::Sps, Kind::Pps] {
                if sent.any(kind) {
                    self.sets.list_mut(kind).retain(|e| sent.has(kind, e.id));
                }
            }
        }
        let Some(carried) = carried else {
            return;
        };
        self.clock += 1;
        for nal in nalus {
            if let Some((kind, id)) = classify(codec, nal)
                && carried.has(kind, id)
            {
                upsert(
                    self.sets.list_mut(kind),
                    id,
                    nal,
                    cap(codec, kind),
                    &mut self.last_sent.0[kind as usize],
                    self.clock,
                    |held| carried.has(kind, held),
                );
            }
        }
    }

    /// The table, if it holds `codec`'s sets.
    pub fn sets(&self, codec: VideoCodec) -> Option<&ParamSets> {
        (self.codec == Some(codec)).then_some(&self.sets)
    }

    /// The table, if it holds enough of `codec`'s sets to describe a track.
    pub fn complete_sets(&self, codec: VideoCodec) -> Option<&ParamSets> {
        self.sets(codec).filter(|s| s.is_complete(codec))
    }
}

/// Insert or replace one set by id, noting it sent at `now` in `sent`. The
/// bytes are copied only when they differ. A new id in a list already at
/// `cap` takes the place of the set sent longest ago (of those sent
/// together, the lowest id), so the newest set always goes in — but never of
/// one `keep` names, the access unit's own. `observe` takes no more of an
/// access unit's ids than `cap`, so one is always there to give way; were
/// none, the new id would be refused rather than the list grown past `cap`.
fn upsert(
    list: &mut Vec<ParamSet>,
    id: u32,
    nal: &[u8],
    cap: usize,
    sent: &mut [u64; 256],
    now: u64,
    keep: impl Fn(u32) -> bool,
) {
    match list.binary_search_by_key(&id, |e| e.id) {
        Ok(i) => {
            if list[i].nal != nal {
                list[i].nal.clear();
                list[i].nal.extend_from_slice(nal);
            }
        }
        Err(mut i) => {
            if list.len() >= cap {
                let oldest = (0..list.len())
                    .filter(|&j| !keep(list[j].id))
                    .min_by_key(|&j| sent.get(list[j].id as usize).copied().unwrap_or(0));
                let Some(oldest) = oldest else {
                    return;
                };
                list.remove(oldest);
                if oldest < i {
                    i -= 1;
                }
            }
            list.insert(i, ParamSet { id, nal: nal.to_vec() });
        }
    }
    if let Some(at) = sent.get_mut(id as usize) {
        *at = now;
    }
}

/// How many sets of a kind the codec's configuration record can hold. HEVC's
/// arrays count in sixteen bits, and its id ranges (16 / 16 / 64) bound them
/// well under that.
fn cap(codec: VideoCodec, kind: Kind) -> usize {
    match (codec, kind) {
        (VideoCodec::H264, Kind::Sps) => AVCC_MAX_SPS,
        (VideoCodec::H264, _) => AVCC_MAX_PPS,
        (VideoCodec::H265, _) => usize::MAX,
    }
}

/// The kind and id of a parameter set, or `None` for any other NAL, and for a
/// parameter set that is too short to be one, too long for a configuration
/// record, names no id in range, or (HEVC) belongs to a layer other than the
/// base layer.
fn classify(codec: VideoCodec, nal: &[u8]) -> Option<(Kind, u32)> {
    if !(MIN_PARAM_SET_LEN..=MAX_PARAM_SET_LEN).contains(&nal.len()) {
        return None;
    }
    let kind = match codec {
        VideoCodec::H264 => match h264_nal_type(nal) {
            H264_NAL_SPS => Kind::Sps,
            H264_NAL_PPS => Kind::Pps,
            _ => return None,
        },
        VideoCodec::H265 => {
            let kind = match h265_nal_type(nal) {
                H265_NAL_VPS => Kind::Vps,
                H265_NAL_SPS => Kind::Sps,
                H265_NAL_PPS => Kind::Pps,
                _ => return None,
            };
            // nuh_layer_id: the low bit of the first header byte and the top
            // five of the second. A base-layer decoder ignores the others.
            let layer = ((nal.first()? & 1) << 5) | (nal.get(1)? >> 3);
            if layer != 0 {
                return None;
            }
            kind
        }
    };
    Some((kind, read_id(codec, kind, nal)?))
}

/// The id a parameter set names, if it can be read and is in range.
fn read_id(codec: VideoCodec, kind: Kind, nal: &[u8]) -> Option<u32> {
    match (codec, kind) {
        (VideoCodec::H264, Kind::Sps) => h264_sps_id(nal),
        (VideoCodec::H264, Kind::Pps) => h264_pps_id(nal),
        (VideoCodec::H264, Kind::Vps) => None,
        (VideoCodec::H265, Kind::Vps) => hevc_vps_id(nal),
        (VideoCodec::H265, Kind::Sps) => hevc_sps_id(nal),
        (VideoCodec::H265, Kind::Pps) => hevc_pps_id(nal),
    }
}

/// H.264 §7.3.2.1.1: `seq_parameter_set_id` ue(v), 0..=31, after
/// `profile_idc`, the constraint flags and `level_idc`.
fn h264_sps_id(nal: &[u8]) -> Option<u32> {
    let mut r = BitReader::new(nal.get(1..)?);
    r.skip_bits(24)?;
    r.ue().filter(|id| *id <= 31)
}

/// H.264 §7.3.2.2: `pic_parameter_set_id` ue(v), 0..=255, first.
fn h264_pps_id(nal: &[u8]) -> Option<u32> {
    BitReader::new(nal.get(1..)?).ue().filter(|id| *id <= 255)
}

/// H.265 §7.3.2.1: `vps_video_parameter_set_id` u(4), first.
fn hevc_vps_id(nal: &[u8]) -> Option<u32> {
    nal.get(2).map(|b| u32::from(b >> 4))
}

/// H.265 §7.3.2.2.1: `sps_seq_parameter_set_id` ue(v), 0..=15, after the VPS
/// id, the sub-layer count, the nesting flag and the whole
/// `profile_tier_level`.
fn hevc_sps_id(nal: &[u8]) -> Option<u32> {
    let mut r = BitReader::new(nal.get(2..)?);
    r.skip_bits(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.read_bits(3)?;
    r.skip_bits(1)?; // sps_temporal_id_nesting_flag
    read_profile_tier_level(&mut r, max_sub_layers_minus1)?;
    r.ue().filter(|id| *id <= 15)
}

/// H.265 §7.3.2.3.1: `pps_pic_parameter_set_id` ue(v), 0..=63, first.
fn hevc_pps_id(nal: &[u8]) -> Option<u32> {
    BitReader::new(nal.get(2..)?).ue().filter(|id| *id <= 63)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::engine::cmaf::codecs::GeneralPtl;

    pub(crate) fn hx(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// A small MSB-first bit writer, for parameter sets and slice headers
    /// whose fields are known. It inserts no emulation-prevention bytes, so
    /// what it builds must not hold `00 00 0x` (x ≤ 3) — the patterns used
    /// here do not.
    pub(crate) struct Bits {
        out: Vec<u8>,
        n: usize,
    }

    impl Bits {
        pub(crate) fn new(head: &[u8]) -> Self {
            Self { out: head.to_vec(), n: head.len() * 8 }
        }
        pub(crate) fn put(&mut self, v: u64, width: u32) -> &mut Self {
            for i in (0..width).rev() {
                if self.n.is_multiple_of(8) {
                    self.out.push(0);
                }
                if (v >> i) & 1 == 1 {
                    *self.out.last_mut().unwrap() |= 0x80 >> (self.n % 8);
                }
                self.n += 1;
            }
            self
        }
        pub(crate) fn ue(&mut self, v: u32) -> &mut Self {
            let code = u64::from(v) + 1;
            let len = 64 - code.leading_zeros();
            self.put(0, len - 1).put(code, len)
        }
        /// The stop bit, alignment, and a tail of payload, so no NAL built
        /// here is "too short".
        pub(crate) fn done(&mut self) -> Vec<u8> {
            self.put(1, 1);
            while !self.n.is_multiple_of(8) {
                self.put(0, 1);
            }
            self.out.extend_from_slice(&[0xA5, 0x5A, 0xC3]);
            self.out.clone()
        }
    }

    /// H.264 SPS with `id`; `tag` varies the bytes behind the id.
    pub(in crate::engine::cmaf) fn h264_sps(id: u32, tag: u8) -> Vec<u8> {
        Bits::new(&[0x67, 0x64, 0x00, 0x28]).ue(id).put(u64::from(tag), 8).done()
    }
    pub(crate) fn h264_pps(id: u32, tag: u8) -> Vec<u8> {
        Bits::new(&[0x68]).ue(id).put(u64::from(tag), 8).done()
    }
    pub(in crate::engine::cmaf) fn hevc_vps(id: u32, tag: u8) -> Vec<u8> {
        Bits::new(&[0x40, 0x01]).put(u64::from(id), 4).put(0xFFF, 12).put(u64::from(tag), 8).done()
    }
    /// HEVC SPS with `id` and one sub-layer per entry of `sub_layers`, each
    /// `(sub_layer_profile_present_flag, sub_layer_level_present_flag)`.
    pub(in crate::engine::cmaf) fn hevc_sps_with(
        id: u32,
        tag: u8,
        sub_layers: &[(bool, bool)],
    ) -> Vec<u8> {
        let msl = sub_layers.len() as u64;
        let mut b = Bits::new(&[0x42, 0x01]);
        b.put(0, 4).put(msl, 3).put(1, 1);
        // general PTL: Main, compat flag 1 and 2, progressive + frame-only,
        // level 4.0.
        b.put(0x01, 8).put(0x6000_0000, 32).put(0x9000_0000_0000, 48).put(120, 8);
        for &(p, l) in sub_layers {
            b.put(u64::from(p), 1).put(u64::from(l), 1);
        }
        if msl > 0 {
            for _ in msl..8 {
                b.put(0, 2);
            }
        }
        for &(p, l) in sub_layers {
            if p {
                b.put(0x0A5_A5A5_A5A5, 44).put(0x0A5_A5A5_A5A5, 44);
            }
            if l {
                b.put(0x5D, 8);
            }
        }
        b.ue(id).put(u64::from(tag), 8).done()
    }
    pub(in crate::engine::cmaf) fn hevc_sps(id: u32, tag: u8) -> Vec<u8> {
        hevc_sps_with(id, tag, &[])
    }
    pub(crate) fn hevc_pps(id: u32, tag: u8) -> Vec<u8> {
        Bits::new(&[0x44, 0x01]).ue(id).put(u64::from(tag), 8).done()
    }

    /// `nal` with an emulation-prevention byte inserted wherever its payload
    /// (past the `header_len`-byte NAL header) holds two zero bytes followed
    /// by one of 0..=3 — a legal NAL, which survives an Annex B mux and makes
    /// the reader strip what it would strip from a real one.
    pub(crate) fn escaped(nal: Vec<u8>, header_len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(nal.len() + 4);
        let mut zeros = 0;
        for (i, &b) in nal.iter().enumerate() {
            if zeros >= 2 && b <= 3 {
                out.push(0x03);
                zeros = 0;
            }
            out.push(b);
            zeros = if i >= header_len && b == 0 { zeros + 1 } else { 0 };
        }
        out
    }

    /// What an HEVC SPS built by [`hevc_sps_full`] (or a VPS by
    /// [`hevc_vps_full`]) says: the fields an `hvcC` header is read from.
    #[derive(Clone, Copy)]
    pub(crate) struct HevcSpsSpec {
        pub id: u32,
        pub space: u8,
        pub tier: bool,
        pub profile: u8,
        pub compat: u32,
        pub constraint: u64,
        pub level: u8,
        /// `(sub_layer_profile_present_flag, sub_layer_level_present_flag)`
        /// per temporal sub-layer above the base.
        pub sub_layers: &'static [(bool, bool)],
        pub nested: bool,
        pub chroma: u32,
        /// `(bit_depth_luma_minus8, bit_depth_chroma_minus8)`.
        pub bit_depths: (u32, u32),
    }

    /// Main, Main tier, progressive + frame-only, level 4.0, no sub-layers,
    /// 4:2:0, 8-bit — the general PTL [`hevc_sps_with`] writes.
    impl Default for HevcSpsSpec {
        fn default() -> Self {
            Self {
                id: 0,
                space: 0,
                tier: false,
                profile: 1,
                compat: 0x6000_0000,
                constraint: 0x9000_0000_0000,
                level: 120,
                sub_layers: &[],
                nested: true,
                chroma: 1,
                bit_depths: (0, 0),
            }
        }
    }

    /// §7.3.3, the general part from `s` and the sub-layer part its flags ask
    /// for.
    fn put_ptl(b: &mut Bits, s: &HevcSpsSpec) {
        b.put(u64::from(s.space), 2)
            .put(u64::from(s.tier), 1)
            .put(u64::from(s.profile), 5)
            .put(u64::from(s.compat), 32)
            .put(s.constraint, 48)
            .put(u64::from(s.level), 8);
        for &(p, l) in s.sub_layers {
            b.put(u64::from(p), 1).put(u64::from(l), 1);
        }
        if !s.sub_layers.is_empty() {
            for _ in s.sub_layers.len()..8 {
                b.put(0, 2);
            }
        }
        for &(p, l) in s.sub_layers {
            if p {
                b.put(0x0A5_A5A5_A5A5, 44).put(0x0A5_A5A5_A5A5, 44);
            }
            if l {
                b.put(0x5D, 8);
            }
        }
    }

    /// An HEVC SPS written in full as far as the bit depths (§7.3.2.2.1): VPS
    /// id 0, the PTL, the id, the chroma format, a 64x64 picture with no
    /// conformance window, the bit depths. Escaped, so a PTL with zero bytes
    /// in it carries the emulation-prevention bytes a real one does.
    pub(crate) fn hevc_sps_full(s: HevcSpsSpec) -> Vec<u8> {
        let mut b = Bits::new(&[0x42, 0x01]);
        b.put(0, 4).put(s.sub_layers.len() as u64, 3).put(u64::from(s.nested), 1);
        put_ptl(&mut b, &s);
        b.ue(s.id).ue(s.chroma);
        if s.chroma == 3 {
            b.put(0, 1); // separate_colour_plane_flag
        }
        b.ue(64).ue(64).put(0, 1).ue(s.bit_depths.0).ue(s.bit_depths.1);
        escaped(b.done(), 2)
    }

    /// An HEVC VPS (§7.3.2.1) with id 0, the base layer internal and
    /// available, one layer, and `s`'s sub-layer count and PTL.
    pub(crate) fn hevc_vps_full(s: HevcSpsSpec) -> Vec<u8> {
        let mut b = Bits::new(&[0x40, 0x01]);
        b.put(0, 4).put(1, 1).put(1, 1).put(0, 6);
        b.put(s.sub_layers.len() as u64, 3).put(1, 1).put(0xFFFF, 16);
        put_ptl(&mut b, &s);
        escaped(b.done(), 2)
    }

    /// Program 4010 of `broadcast-mpts-hevc-1080p-hd-russia-dttv.ts` (the
    /// 770_H capture): Main 10, level 4.1, 1920x544 coded. Every IRAP carries
    /// VPS0, SPS0 and PPS0-2, and its slices name PPS0 and PPS1. Real bytes,
    /// emulation-prevention bytes in the PTL included.
    pub(crate) fn h770() -> (Vec<u8>, Vec<u8>, [Vec<u8>; 3]) {
        let vps = hx("40010c01ffff02200000030060000003000003007b0c190240");
        let sps = hx(concat!(
            "42010102200000030060000003000003007ba003c080221f6d8d0c199246f843fff91421ff",
            "fc8a10fffffffffffffffe45087fffffffffffffff22843fffffffffffffffc8a10fffffff",
            "fffffffff22843fffffffffffffffe10ffffffffffffffff5780a1010101eff00000030010",
            "000003032080",
        ));
        let pps = [
            hx("4401c02524f87640"),
            hx("44015009693e1d90"),
            hx(concat!(
                "44017009693e1f061838fff22830c1c7ff914187fc1c7ffffffffffffc8a0c3fe0e3ffffff",
                "ffffffe45061ff838fffffffffffff914187fe0e3ffffffffffffe45061ff838fffffffffffff",
                "c187fe0e3fffffffffffff9",
            )),
        ];
        (vps, sps, pps)
    }

    /// libx265 SPSs with two and three temporal sub-layers above the base
    /// (RExt 4:4:4, 320x240, level 2).
    pub(crate) fn x265_sps() -> [Vec<u8>; 2] {
        [
            hx(concat!(
                "4201040408000003009e0800000300003c000090014101e2cb2b29594acb24995e02dc0808",
                "00100000030010000003019080",
            )),
            hx(concat!(
                "4201060408000003009e0800000300003c000090014101e2cb2b125624ac4988264932bc05",
                "b81010002000000300200000030321",
            )),
        ]
    }

    const H264_IDR: [u8; 4] = [0x65, 0x88, 0x84, 0x21];
    const H264_P: [u8; 4] = [0x41, 0x9A, 0x02, 0x21];
    const HEVC_IDR: [u8; 4] = [0x26, 0x01, 0xAF, 0x21];
    const HEVC_TRAIL: [u8; 4] = [0x02, 0x01, 0xD0, 0x21];

    fn au(nals: &[&[u8]]) -> Vec<Vec<u8>> {
        nals.iter().map(|n| n.to_vec()).collect()
    }

    fn ids(list: &[ParamSet]) -> Vec<u32> {
        list.iter().map(|e| e.id).collect()
    }

    fn table(c: &ParamSetCollector, codec: VideoCodec) -> ParamSets {
        c.sets(codec).cloned().unwrap_or_default()
    }

    /// Real parameter sets — x264 told `sps-id=5`, the sky-witness capture's
    /// (id 0) — and synthetic ones across each id's range.
    #[test]
    fn h264_ids_are_read_from_sps_and_pps() {
        let c = VideoCodec::H264;
        let x264_sps = hx("6764000d32cd94141fb011000003000100000300320f142996");
        let x264_pps = hx("6831abe3cb22c0");
        assert_eq!(classify(c, &x264_sps), Some((Kind::Sps, 5)));
        assert_eq!(classify(c, &x264_pps), Some((Kind::Pps, 5)));
        let sky_sps = hx(concat!(
            "67640028ad843588742050b041074421ac47361882a210ffa69a4d5a31526c862c92c8a431cb10",
            "4111251c28c716161d1e09050b05d06d087fd7af93f11fd7e6f8af0870d608a0a0b290078044fd",
            "e036a020202800000300080000030194a0",
        ));
        assert_eq!(classify(c, &sky_sps), Some((Kind::Sps, 0)));
        assert_eq!(classify(c, &hx("68ef3cb0")), Some((Kind::Pps, 0)));
        for id in [0, 5, 31] {
            assert_eq!(classify(c, &h264_sps(id, 1)), Some((Kind::Sps, id)));
        }
        for id in [0, 1, 200, 255] {
            assert_eq!(classify(c, &h264_pps(id, 1)), Some((Kind::Pps, id)));
        }
        // An emulation-prevention byte on the way to the id: profile,
        // constraint and level all zero put `00 00 00` in the RBSP, which the
        // encoder escapes as `00 00 03 00`. Read without stripping it, the
        // id's byte would be taken as the level and the id read from the
        // wrong place.
        let escaped = [0x67, 0x00, 0x00, 0x03, 0x00, 0x30, 0xA5, 0x5A];
        assert_eq!(classify(c, &escaped), Some((Kind::Sps, 5)));
        // Out of range: an SPS id past 31, a PPS id past 255.
        assert_eq!(classify(c, &h264_sps(32, 1)), None);
        assert_eq!(classify(c, &h264_pps(256, 1)), None);
        // Not parameter sets at all.
        assert_eq!(classify(c, &H264_IDR), None);
        assert_eq!(classify(c, &H264_P), None);
    }

    /// The HEVC SPS id sits behind `profile_tier_level`, whose sub-layer
    /// fields are present only where their flags say so. A parser that skips
    /// them unconditionally, or not at all, reads the id from the wrong bits
    /// as soon as a stream has temporal sub-layers with a flag clear.
    #[test]
    fn hevc_ids_are_read_past_sub_layer_ptl() {
        let c = VideoCodec::H265;
        assert_eq!(classify(c, &hevc_vps(3, 1)), Some((Kind::Vps, 3)));
        assert_eq!(classify(c, &hevc_pps(1, 1)), Some((Kind::Pps, 1)));
        assert_eq!(classify(c, &hevc_pps(63, 1)), Some((Kind::Pps, 63)));
        assert_eq!(classify(c, &hevc_pps(64, 1)), None);
        for sub_layers in [
            &[][..],
            &[(true, true), (true, true)][..],
            // Mixed: the case an unconditional skip gets wrong.
            &[(false, true), (true, false)][..],
            &[(false, false), (false, false), (true, false)][..],
            &[(true, false); 6][..],
        ] {
            for id in [0, 7, 15] {
                assert_eq!(
                    classify(c, &hevc_sps_with(id, 1, sub_layers)),
                    Some((Kind::Sps, id)),
                    "{sub_layers:?}"
                );
            }
        }
        assert_eq!(classify(c, &hevc_sps(16, 1)), None);
        assert_eq!(classify(c, &HEVC_IDR), None);
        assert_eq!(classify(c, &HEVC_TRAIL), None);
    }

    /// Real encoder SPS, checked past the id against what the encoder was
    /// given: libx265 with two and three temporal sub-layers (4:4:4,
    /// 320x240), and the 770_H capture's (Main 10, emulation-prevention
    /// bytes in its PTL, 1920x544). The reader carries on past the id to the
    /// picture size, so a skip that is off by any number of bits fails here
    /// even where the id it happened to read was right — and the general PTL
    /// it reads on the way is what the encoder wrote, which on 770_H the
    /// raw-byte reads it replaced got wrong (profile byte 0x01, level 0).
    #[test]
    fn real_hevc_sps_parse_to_their_picture_size() {
        fn read(nal: &[u8]) -> (GeneralPtl, (u32, u32, u32, u32)) {
            let mut r = BitReader::new(&nal[2..]);
            r.skip_bits(4).unwrap();
            let msl = r.read_bits(3).unwrap();
            r.skip_bits(1).unwrap();
            let ptl = read_profile_tier_level(&mut r, msl).unwrap();
            let id = r.ue().unwrap();
            let chroma = r.ue().unwrap();
            if chroma == 3 {
                r.skip_bits(1).unwrap();
            }
            (ptl, (id, chroma, r.ue().unwrap(), r.ue().unwrap()))
        }
        let [x265_tl3, x265_tl4] = x265_sps();
        let (_, h770, _) = h770();
        assert_eq!((x265_tl3[2] >> 1) & 7, 2, "fixture: two sub-layers above the base");
        assert_eq!((x265_tl4[2] >> 1) & 7, 3);
        let x265_ptl = GeneralPtl {
            profile_space: 0,
            tier: false,
            profile_idc: 4,
            compatibility: 0x0800_0000,
            constraint: 0x9E08_0000_0000,
            level_idc: 60,
        };
        assert_eq!(read(&x265_tl3), (x265_ptl, (0, 3, 320, 240)));
        assert_eq!(read(&x265_tl4), (x265_ptl, (0, 3, 320, 240)));
        let h770_ptl = GeneralPtl {
            profile_space: 0,
            tier: false,
            profile_idc: 2,
            compatibility: 0x2000_0000,
            constraint: 0x6000_0000_0000,
            level_idc: 123,
        };
        assert_eq!(read(&h770), (h770_ptl, (0, 1, 1920, 544)));
        for nal in [&x265_tl3, &x265_tl4, &h770] {
            assert_eq!(classify(VideoCodec::H265, nal), Some((Kind::Sps, 0)));
        }
    }

    /// A PES cut short by loss can end on a one-byte NAL, and the bytes come
    /// off the wire: nothing too short to be a parameter set is indexed past
    /// its end, stored, or taken for a new SPS or VPS — which would start a
    /// new coded sequence and cut the table down at the random-access point.
    #[test]
    fn short_nals_are_ignored_and_never_panic() {
        let cases: [(VideoCodec, u8); 5] = [
            (VideoCodec::H265, 0x40),
            (VideoCodec::H265, 0x42),
            (VideoCodec::H265, 0x44),
            (VideoCodec::H264, 0x67),
            (VideoCodec::H264, 0x68),
        ];
        for (codec, header) in cases {
            for len in 1..=3usize {
                // Bytes that, read further, would name id 0.
                let short: Vec<u8> = [header, 0x01, 0x80][..len].to_vec();
                for rap in [true, false] {
                    let mut c = ParamSetCollector::default();
                    c.observe(codec, std::slice::from_ref(&short), rap);
                    let empty = ParamSets::default();
                    assert_eq!(table(&c, codec), empty, "{header:#x} x{len}, rap {rap}");

                    let full = match codec {
                        VideoCodec::H264 => {
                            au(&[&h264_sps(0, 1), &h264_pps(0, 1), &h264_pps(1, 1)])
                        }
                        VideoCodec::H265 => au(&[
                            &hevc_vps(0, 1),
                            &hevc_sps(0, 1),
                            &hevc_pps(0, 1),
                            &hevc_pps(1, 1),
                        ]),
                    };
                    let mut c = ParamSetCollector::default();
                    c.observe(codec, &full, true);
                    let before = table(&c, codec);
                    let slice = match codec {
                        VideoCodec::H264 => H264_IDR.to_vec(),
                        VideoCodec::H265 => HEVC_IDR.to_vec(),
                    };
                    c.observe(codec, &[short.clone(), slice], rap);
                    assert_eq!(table(&c, codec), before, "{header:#x} x{len}, rap {rap}");
                }
            }
        }
    }

    /// A parameter set that names no id — truncated mid-field, or out of
    /// range — is never stored, so it can neither sit in an init beside the
    /// good ones nor be the reason for a rotation.
    #[test]
    fn a_malformed_parameter_set_is_never_stored() {
        let c = VideoCodec::H264;
        let mut col = ParamSetCollector::default();
        let truncated = vec![0x68, 0x00, 0x00, 0x00]; // ue() runs off the end
        let out_of_range = h264_pps(300, 1);
        let rap = au(&[
            &h264_sps(0, 1),
            &h264_pps(0, 1),
            &h264_pps(1, 1),
            &h264_pps(2, 1),
            &truncated,
            &out_of_range,
            &H264_IDR,
        ]);
        col.observe(c, &rap, true);
        let t = table(&col, c);
        assert_eq!(ids(&t.pps), vec![0, 1, 2]);
        assert!(t.pps.iter().all(|e| e.nal != truncated && e.nal != out_of_range));
        // A clean random-access point starting a new sequence leaves exactly
        // its own sets.
        col.observe(c, &au(&[&h264_sps(0, 2), &h264_pps(0, 1), &h264_pps(1, 1), &H264_IDR]), true);
        assert_eq!(ids(&table(&col, c).pps), vec![0, 1]);

        // An HEVC SPS cut off inside its profile_tier_level.
        let sps = hevc_sps(0, 1);
        let mut col = ParamSetCollector::default();
        col.observe(VideoCodec::H265, &[sps[..9].to_vec()], true);
        assert_eq!(table(&col, VideoCodec::H265), ParamSets::default());

        // An id field opening with 32 zero bits. No `00 00 0x` start code
        // ends such a NAL, so the demuxer hands it over whole; read as an
        // Exp-Golomb code it is `1 << 32` — a shift overflow, which panicked
        // the output's task under overflow checks and stored garbage as id 0
        // without them.
        let zeros = [0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0xA5];
        let cases = [
            (VideoCodec::H264, [&[0x68][..], &zeros].concat()),
            (VideoCodec::H264, [&[0x67, 0x64, 0x00, 0x28][..], &zeros].concat()),
            (VideoCodec::H265, [&[0x44, 0x01][..], &zeros].concat()),
        ];
        for (codec, nal) in cases {
            assert_eq!(classify(codec, &nal), None, "{nal:02x?}");
            let mut col = ParamSetCollector::default();
            col.observe(codec, std::slice::from_ref(&nal), true);
            col.observe(codec, std::slice::from_ref(&nal), false);
            assert_eq!(table(&col, codec), ParamSets::default());
        }
    }

    /// A parameter set longer than a configuration record's 16-bit length is
    /// never stored: written into an init it would carry a truncated length,
    /// and nothing else bounds what one entry can hold.
    #[test]
    fn a_parameter_set_too_long_for_the_record_is_never_stored() {
        let c = VideoCodec::H264;
        let sized = |len: usize, tag: u8| {
            let mut nal = h264_pps(1, tag);
            nal.resize(len, 0xA5);
            nal
        };
        assert_eq!(classify(c, &sized(MAX_PARAM_SET_LEN, 1)), Some((Kind::Pps, 1)));
        assert_eq!(classify(c, &sized(MAX_PARAM_SET_LEN + 1, 1)), None);
        let mut col = ParamSetCollector::default();
        col.observe(c, &au(&[&h264_sps(0, 1), &h264_pps(0, 1), &H264_IDR]), true);
        let before = table(&col, c);
        let oversize = sized(MAX_PARAM_SET_LEN + 1, 2);
        // Merged between random-access points, and as the only PPS of a
        // random-access point: neither is stored, and neither changes what
        // the table holds of its kind.
        col.observe(c, &au(&[&oversize, &H264_P]), false);
        assert_eq!(table(&col, c), before);
        col.observe(c, &au(&[&h264_sps(0, 1), &oversize, &H264_IDR]), true);
        assert_eq!(table(&col, c), before);
    }

    /// What makes an id leave the table: a new coded sequence (a new or
    /// changed SPS / VPS) or a reset, never a random-access point that leaves
    /// it out. It used to be that a random-access point carrying a kind
    /// defined it, so an id the point left out went (edge#212).
    #[test]
    fn an_id_left_out_survives_until_a_new_sequence() {
        let c = VideoCodec::H264;
        let mut col = ParamSetCollector::default();
        let rap = au(&[&h264_sps(0, 1), &h264_pps(0, 1), &h264_pps(1, 1), &h264_pps(2, 1), &H264_IDR]);
        col.observe(c, &rap, true);
        let t = table(&col, c);
        assert_eq!((ids(&t.sps), ids(&t.pps)), (vec![0], vec![0, 1, 2]));
        assert!(t.vps.is_empty());
        assert!(col.complete_sets(c).is_some());

        // Between random-access points, a set is merged in by id.
        col.observe(c, &au(&[&h264_pps(3, 1), &H264_P]), false);
        assert_eq!(ids(&table(&col, c).pps), vec![0, 1, 2, 3]);

        // A random-access point leaving PPS1-3 out keeps them: the same SPS,
        // so the same sequence.
        col.observe(c, &au(&[&h264_sps(0, 1), &h264_pps(0, 1), &H264_IDR]), true);
        let t = table(&col, c);
        assert_eq!((ids(&t.sps), ids(&t.pps)), (vec![0], vec![0, 1, 2, 3]));

        // One carrying none leaves everything.
        col.observe(c, &au(&[&H264_IDR]), true);
        assert_eq!(table(&col, c), t);

        // One carrying only PPS5 keeps the rest.
        col.observe(c, &au(&[&h264_pps(5, 2), &H264_IDR]), true);
        assert_eq!(ids(&table(&col, c).pps), vec![0, 1, 2, 3, 5]);

        // Within one access unit the last of an id wins.
        col.observe(c, &au(&[&h264_pps(5, 3), &h264_pps(5, 4), &H264_IDR]), true);
        let t = table(&col, c);
        assert_eq!(ids(&t.pps), vec![0, 1, 2, 3, 5]);
        assert_eq!(t.pps[4], ParamSet { id: 5, nal: h264_pps(5, 4) });

        // A new SPS starts a sequence: each kind it records is cut down to
        // what it sent — the old SPS0 and PPS0-3 go.
        col.observe(c, &au(&[&h264_sps(1, 2), &h264_pps(5, 4), &H264_IDR]), true);
        let t = table(&col, c);
        assert_eq!((ids(&t.sps), ids(&t.pps)), (vec![1], vec![5]));

        // A reset — a new collector, as at a stream discontinuity — empties
        // the table.
        let col = ParamSetCollector::default();
        assert!(col.sets(c).is_none());
    }

    /// An id first sent between random-access points — `BTS204.ts` sends PPS1
    /// only so, its IDRs carrying SPS0 and PPS0 — is still in the table after
    /// the next random-access point, with its bytes, so the passthrough
    /// output's rotation can carry it into the init. It used to be dropped
    /// there, before the rotation check saw it (edge#212).
    #[test]
    fn an_id_sent_between_raps_is_kept_through_the_next_rap() {
        let c = VideoCodec::H264;
        let mut col = ParamSetCollector::default();
        let rap = au(&[&h264_sps(0, 1), &h264_pps(0, 1), &H264_IDR]);
        col.observe(c, &rap, true);
        col.observe(c, &au(&[&h264_pps(1, 7), &H264_P]), false);
        col.observe(c, &rap, true);
        let t = table(&col, c);
        assert_eq!(ids(&t.pps), vec![0, 1]);
        assert_eq!(t.pps[1].nal, h264_pps(1, 7));
        // And at every random-access point after, though it is never re-sent.
        for _ in 0..3 {
            col.observe(c, &au(&[&H264_P]), false);
            col.observe(c, &rap, true);
        }
        assert_eq!(table(&col, c), t);

        let c = VideoCodec::H265;
        let mut col = ParamSetCollector::default();
        let rap = au(&[&hevc_vps(0, 1), &hevc_sps(0, 1), &hevc_pps(0, 1), &HEVC_IDR]);
        col.observe(c, &rap, true);
        col.observe(c, &au(&[&hevc_pps(1, 7), &HEVC_TRAIL]), false);
        col.observe(c, &rap, true);
        let t = table(&col, c);
        assert_eq!((ids(&t.vps), ids(&t.sps), ids(&t.pps)), (vec![0], vec![0], vec![0, 1]));
        assert_eq!(t.pps[1].nal, hevc_pps(1, 7));
    }

    /// A set replaced under its id always wins, wherever the replacement
    /// rides, and a random-access point's own sets — the latest in decode
    /// order — win over what was sent before it.
    #[test]
    fn a_replaced_set_wins_by_id() {
        let c = VideoCodec::H264;
        let mut col = ParamSetCollector::default();
        col.observe(c, &au(&[&h264_sps(0, 1), &h264_pps(0, 1), &H264_IDR]), true);
        col.observe(c, &au(&[&h264_pps(1, 1), &H264_P]), false);
        col.observe(c, &au(&[&h264_pps(1, 2), &H264_P]), false);
        col.observe(c, &au(&[&h264_sps(0, 1), &h264_pps(0, 3), &H264_IDR]), true);
        let t = table(&col, c);
        assert_eq!(t.pps, vec![
            ParamSet { id: 0, nal: h264_pps(0, 3) },
            ParamSet { id: 1, nal: h264_pps(1, 2) },
        ]);
        // PPS0 re-sent with other bytes between random-access points, then a
        // random-access point re-sending the bytes it had: the point's own.
        col.observe(c, &au(&[&h264_pps(0, 4), &H264_P]), false);
        assert_eq!(table(&col, c).pps[0].nal, h264_pps(0, 4));
        col.observe(c, &au(&[&h264_sps(0, 1), &h264_pps(0, 3), &H264_IDR]), true);
        assert_eq!(table(&col, c), t);
    }

    /// A new or changed SPS or VPS starts a new coded sequence, and its first
    /// random-access point leaves each kind it sent at exactly what it sent —
    /// whether the sets ride that point or come ahead of it.
    #[test]
    fn a_new_sps_starts_a_sequence_that_drops_the_old_ids() {
        let c = VideoCodec::H264;
        let a = au(&[&h264_sps(0, 0xA1), &h264_pps(0, 0xA1), &h264_pps(1, 0xA1), &H264_IDR]);

        // (i) The new SPS on the random-access point.
        let mut col = ParamSetCollector::default();
        col.observe(c, &a, true);
        col.observe(c, &au(&[&h264_sps(0, 0xB2), &h264_pps(0, 0xB2), &H264_IDR]), true);
        let t = table(&col, c);
        assert_eq!((t.sps[0].nal.clone(), ids(&t.pps)), (h264_sps(0, 0xB2), vec![0]));

        // (ii) The new sets in an access unit ahead of a random-access point
        // that carries none: cut there, the old PPS1 with them.
        let mut col = ParamSetCollector::default();
        col.observe(c, &a, true);
        col.observe(c, &au(&[&h264_sps(0, 0xB2), &h264_pps(0, 0xB2)]), false);
        assert_eq!(ids(&table(&col, c).pps), vec![0, 1], "nothing is cut before the point");
        col.observe(c, &au(&[&H264_P]), false);
        col.observe(c, &au(&[&H264_IDR]), true);
        let t = table(&col, c);
        assert_eq!(t.sps, vec![ParamSet { id: 0, nal: h264_sps(0, 0xB2) }]);
        assert_eq!(t.pps, vec![ParamSet { id: 0, nal: h264_pps(0, 0xB2) }]);

        // The sequence records every id sent from its start to the point,
        // not only the first access unit's.
        let mut col = ParamSetCollector::default();
        col.observe(c, &a, true);
        col.observe(c, &au(&[&h264_sps(0, 0xB2), &h264_pps(0, 0xB2)]), false);
        col.observe(c, &au(&[&h264_pps(2, 0xB2), &H264_P]), false);
        col.observe(c, &au(&[&H264_IDR]), true);
        assert_eq!(ids(&table(&col, c).pps), vec![0, 2]);
        // A kind the sequence sent nothing of is left as it was.
        let mut col = ParamSetCollector::default();
        col.observe(c, &a, true);
        col.observe(c, &au(&[&h264_sps(0, 0xB2), &H264_P]), false);
        col.observe(c, &au(&[&H264_IDR]), true);
        assert_eq!(ids(&table(&col, c).pps), vec![0, 1]);
        // The cut is made once: an id sent after the point stays.
        col.observe(c, &au(&[&h264_pps(3, 1), &H264_P]), false);
        col.observe(c, &au(&[&h264_pps(0, 0xA1), &H264_IDR]), true);
        assert_eq!(ids(&table(&col, c).pps), vec![0, 1, 3]);

        // (iii) HEVC: a VPS whose bytes change, its SPS and PPSs as they were.
        let c = VideoCodec::H265;
        let rap = |vps_tag: u8, pps: &[u32]| {
            let mut nals = vec![hevc_vps(0, vps_tag), hevc_sps(0, 1)];
            nals.extend(pps.iter().map(|&id| hevc_pps(id, 1)));
            nals.push(HEVC_IDR.to_vec());
            nals
        };
        let mut col = ParamSetCollector::default();
        col.observe(c, &rap(1, &[0, 1]), true);
        col.observe(c, &rap(1, &[0]), true);
        assert_eq!(ids(&table(&col, c).pps), vec![0, 1], "the same VPS: one sequence");
        col.observe(c, &rap(2, &[0]), true);
        let t = table(&col, c);
        assert_eq!((t.vps[0].nal.clone(), ids(&t.pps)), (hevc_vps(0, 2), vec![0]));

        // (iv) SPS ids renumbered 0 -> 5.
        let c = VideoCodec::H264;
        let mut col = ParamSetCollector::default();
        col.observe(c, &a, true);
        col.observe(c, &au(&[&h264_sps(5, 1), &h264_pps(5, 1), &H264_IDR]), true);
        let t = table(&col, c);
        assert_eq!((ids(&t.sps), ids(&t.pps)), (vec![5], vec![5]));
    }

    /// A seeded run of random access units — some carrying parameter sets
    /// and no picture — against a reference model of the rule kept as plainly
    /// as it can be written — a map by (kind, id) and the set of ids the open
    /// sequence has sent — and against what the rule promises outright: every
    /// id sent since the sequence began is held, with its last bytes, the
    /// lists stay sorted with no id twice, and an access unit taken in twice
    /// leaves the table as once does.
    #[test]
    fn every_id_sent_since_the_sequence_began_is_held() {
        use std::collections::{BTreeMap, BTreeSet};
        let c = VideoCodec::H265;
        let make = |k: u8, id: u32, tag: u8| match k {
            0 => hevc_vps(id, tag),
            1 => hevc_sps(id, tag),
            _ => hevc_pps(id, tag),
        };
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut col = ParamSetCollector::default();
        let mut model: BTreeMap<(u8, u32), Vec<u8>> = BTreeMap::new();
        // The open sequence's ids.
        let mut sequence: Option<BTreeSet<(u8, u32)>> = None;
        let mut since_start: BTreeMap<(u8, u32), Vec<u8>> = BTreeMap::new();
        let (mut joined, mut restarted, mut merged) = (0, 0, 0);
        for step in 0..4000 {
            let rap = next(8) == 0;
            let picture = rap || next(3) != 0;
            // Mostly PPS, now and then an SPS or VPS — re-sent as held, or
            // with other bytes — and a few ids each, so they recur.
            let sets: Vec<(u8, u32, u8)> = (0..next(4))
                .map(|_| {
                    let k = match next(10) {
                        0 => 0,
                        1 | 2 => 1,
                        _ => 2,
                    };
                    let id = next(if k == 2 { 6 } else { 2 }) as u32;
                    let tag = if next(6) == 0 { next(3) as u8 } else { 0 };
                    (k, id, tag)
                })
                .collect();
            let mut nals: Vec<Vec<u8>> = sets.iter().map(|&(k, id, tag)| make(k, id, tag)).collect();
            if picture {
                nals.push(if rap { HEVC_IDR.to_vec() } else { HEVC_TRAIL.to_vec() });
            }
            col.observe(c, &nals, rap);
            let once = table(&col, c);
            let twice = next(4) == 0;
            if twice {
                col.observe(c, &nals, rap);
                assert_eq!(table(&col, c), once, "step {step}: taken in twice");
            }

            // The model is fed as often as the collector: an access unit
            // carrying one SPS or VPS id twice with other bytes, taken in
            // again, starts its sequence again — the table as once, the ids
            // the sequence has sent not.
            for _ in 0..1 + usize::from(twice) {
                // The sets the table does not hold with these bytes, judged
                // before this access unit's sets go in, and of them those it
                // holds with other bytes. An SPS / VPS among the first starts
                // a sequence on a random-access point, or beside any of the
                // second; one of the second the open sequence sent starts it
                // again; and a new SPS / VPS id between random-access points,
                // replacing nothing, is merged in like a PPS.
                let changed: Vec<(u8, u32)> = sets
                    .iter()
                    .filter(|&&(k, id, tag)| model.get(&(k, id)) != Some(&make(k, id, tag)))
                    .map(|&(k, id, _)| (k, id))
                    .collect();
                let replaced: Vec<&(u8, u32)> =
                    changed.iter().filter(|key| model.contains_key(key)).collect();
                let new_sps_or_vps = changed.iter().any(|&(k, _)| k != 2);
                if new_sps_or_vps && (rap || !replaced.is_empty()) {
                    let restarts =
                        sequence.as_ref().is_some_and(|seq| replaced.iter().any(|key| seq.contains(key)));
                    if restarts || sequence.is_none() {
                        restarted += usize::from(restarts);
                        sequence = Some(BTreeSet::new());
                        since_start.clear();
                    } else {
                        joined += 1;
                    }
                } else if new_sps_or_vps && sequence.is_none() {
                    merged += 1;
                }
                if let Some(seq) = sequence.as_mut() {
                    seq.extend(sets.iter().map(|&(k, id, _)| (k, id)));
                }
                if rap && let Some(seq) = sequence.take() {
                    for kind in 0..3u8 {
                        if seq.iter().any(|&(k, _)| k == kind) {
                            model.retain(|&(k, id), _| k != kind || seq.contains(&(k, id)));
                        }
                    }
                }
                for &(k, id, tag) in &sets {
                    model.insert((k, id), make(k, id, tag));
                    since_start.insert((k, id), make(k, id, tag));
                }
            }

            let t = table(&col, c);
            let got: BTreeMap<(u8, u32), Vec<u8>> = [&t.vps, &t.sps, &t.pps]
                .into_iter()
                .enumerate()
                .flat_map(|(k, list)| list.iter().map(move |e| ((k as u8, e.id), e.nal.clone())))
                .collect();
            assert_eq!(got, model, "step {step}");
            for (key, nal) in &since_start {
                assert_eq!(got.get(key), Some(nal), "step {step}: {key:?} sent since the sequence began");
            }
            for list in [&t.vps, &t.sps, &t.pps] {
                assert!(list.windows(2).all(|w| w[0].id < w[1].id), "step {step}: sorted, unique");
            }
        }
        // The script reaches both ways an open sequence meets a new SPS / VPS,
        // and a new id merged in with none open.
        assert!(
            joined > 20 && restarted > 20 && merged > 20,
            "joined {joined}, restarted {restarted}, merged {merged}"
        );
    }

    /// A source that sends its parameter sets ahead of its IDR and uses two
    /// SPS ids (PPS0 naming SPS0, PPS1 naming SPS1) — each set in an access
    /// unit of its own, or riding pictures: its IDR keeps both SPS — at the
    /// output's start, when the table is empty and its new ids are merged in,
    /// and when the encoder changes underneath, where its sets replacing the
    /// held ones are one sequence. The second new SPS used to start the
    /// sequence again — any new SPS did, and then one coming after a picture
    /// — and the IDR dropped the first although the new sequence had sent it.
    #[test]
    fn a_sequence_sent_set_by_set_ahead_of_its_point_is_one_sequence() {
        let c = VideoCodec::H264;
        for riding_pictures in [false, true] {
            let mut col = ParamSetCollector::default();
            for tag in [1u8, 1, 2] {
                for nal in [h264_sps(0, tag), h264_sps(1, tag), h264_pps(0, tag), h264_pps(1, tag)] {
                    let mut nals = vec![nal];
                    if riding_pictures {
                        nals.push(H264_P.to_vec());
                    }
                    col.observe(c, &nals, false);
                }
                col.observe(c, &au(&[&H264_IDR]), true);
                for _ in 0..5 {
                    col.observe(c, &au(&[&H264_P]), false);
                }
                let t = table(&col, c);
                let at = format!("tag {tag}, riding pictures: {riding_pictures}");
                assert_eq!(
                    t.sps,
                    vec![
                        ParamSet { id: 0, nal: h264_sps(0, tag) },
                        ParamSet { id: 1, nal: h264_sps(1, tag) },
                    ],
                    "{at}"
                );
                assert_eq!(
                    t.pps,
                    vec![
                        ParamSet { id: 0, nal: h264_pps(0, tag) },
                        ParamSet { id: 1, nal: h264_pps(1, tag) },
                    ],
                    "{at}"
                );
            }
        }

        // Each SPS with its PPS on a picture of its own, from an empty table.
        let mut col = ParamSetCollector::default();
        col.observe(c, &au(&[&h264_sps(0, 1), &h264_pps(0, 1), &H264_P]), false);
        col.observe(c, &au(&[&h264_sps(1, 1), &h264_pps(1, 1), &H264_P]), false);
        col.observe(c, &au(&[&H264_IDR]), true);
        let t = table(&col, c);
        assert_eq!((ids(&t.sps), ids(&t.pps)), (vec![0, 1], vec![0, 1]));
    }

    /// An SPS id first sent between random-access points, replacing
    /// nothing, is merged in like a PPS sent there: it starts no sequence, so
    /// a random-access point carrying no sets after it cuts nothing. A
    /// source whose IDRs carry no sets and that sends {SPS0, PPS0} riding a
    /// picture in one GOP and {SPS1, PPS1} in the next keeps both, and one
    /// that sent its sets once and later adds an SPS id keeps the first. Each
    /// such id used to start a sequence, and the next IDR cut the table down
    /// to it: the two SPS took turns in the table, a new init generation
    /// nearly every GOP, and the source adding an id lost SPS0 and PPS0 for
    /// good (edge#212).
    #[test]
    fn a_new_sps_id_between_random_access_points_is_merged_in() {
        let c = VideoCodec::H264;
        let both = |col: &ParamSetCollector, at: &str| {
            let t = table(col, c);
            assert_eq!((ids(&t.sps), ids(&t.pps)), (vec![0, 1], vec![0, 1]), "{at}");
        };

        // Each SPS riding a picture in alternate GOPs, every IDR bare.
        let mut col = ParamSetCollector::default();
        for gop in 0..8u32 {
            if gop > 0 {
                col.observe(c, &au(&[&H264_IDR]), true);
            }
            if gop >= 2 {
                both(&col, &format!("GOP {gop}, at its IDR"));
            }
            col.observe(c, &au(&[&H264_P]), false);
            let id = gop % 2;
            col.observe(c, &au(&[&h264_sps(id, 1), &h264_pps(id, 1), &H264_P]), false);
            col.observe(c, &au(&[&H264_P]), false);
        }
        col.observe(c, &au(&[&H264_IDR]), true);
        both(&col, "the last IDR");

        // The sets sent once, on the first IDR; SPS1 and PPS1 added mid-GOP
        // later, every IDR after bare.
        let mut col = ParamSetCollector::default();
        col.observe(c, &au(&[&h264_sps(0, 1), &h264_pps(0, 1), &H264_IDR]), true);
        col.observe(c, &au(&[&H264_P]), false);
        col.observe(c, &au(&[&H264_IDR]), true);
        col.observe(c, &au(&[&h264_sps(1, 1), &h264_pps(1, 1), &H264_P]), false);
        for gop in 0..4 {
            col.observe(c, &au(&[&H264_IDR]), true);
            col.observe(c, &au(&[&H264_P]), false);
            both(&col, &format!("GOP {gop} after SPS1"));
        }

        // HEVC: an SPS1 added between IRAPs, the IRAPs carrying VPS0, SPS0
        // and PPS0.
        let c = VideoCodec::H265;
        let mut col = ParamSetCollector::default();
        let irap = au(&[&hevc_vps(0, 1), &hevc_sps(0, 1), &hevc_pps(0, 1), &HEVC_IDR]);
        col.observe(c, &irap, true);
        col.observe(c, &au(&[&hevc_sps(1, 1), &hevc_pps(1, 1), &HEVC_TRAIL]), false);
        col.observe(c, &irap, true);
        let t = table(&col, c);
        assert_eq!((ids(&t.vps), ids(&t.sps), ids(&t.pps)), (vec![0], vec![0, 1], vec![0, 1]));
    }

    /// What starts a sequence where sets that opened none meet an encoder's
    /// new ones: sets an access unit that is no random-access point brought
    /// into a fresh table, with or without a picture — a source re-sending
    /// its sets mid-GOP after a discontinuity of its own, then changing
    /// encoder. (At an input switch the demuxer's clean cut no longer lets
    /// the old source's last access unit reach the fresh table:
    /// `param_set_tests::the_old_sources_last_picture_comes_before_the_discontinuity`.)
    /// Their ids are new to the table and replace nothing, so they open no
    /// sequence. The new sets start one where they ride a random-access
    /// point, which then leaves each kind it carries at its own sets, as
    /// every random-access point carrying a kind did before edge#212; or
    /// where they come ahead of it replacing an old set, SPS or PPS, as they
    /// do when both encoders number from 0. Either way the old extras go —
    /// least of all may an SPS of a lower id than the new one stay, which
    /// would drive the `avcC` profile, level and dimensions.
    #[test]
    fn a_random_access_point_or_a_replaced_set_starts_a_sequence() {
        let c = VideoCodec::H264;
        let old_sets = [h264_sps(0, 0xA1), h264_pps(0, 0xA1), h264_pps(1, 0xA1)];
        for old_has_picture in [false, true] {
            let fresh = || {
                let mut col = ParamSetCollector::default();
                let mut old = old_sets.to_vec();
                if old_has_picture {
                    old.push(H264_P.to_vec());
                }
                col.observe(c, &old, false);
                col
            };
            let at = format!("the old access unit has a picture: {old_has_picture}");

            // The new SPS on the new source's IDR: whatever its ids, the IDR
            // leaves each kind it carries at its own sets.
            for (sps_id, pps_id) in [(1, 0), (5, 5)] {
                let mut col = fresh();
                let idr = au(&[&h264_sps(sps_id, 0xB2), &h264_pps(pps_id, 0xB2), &H264_IDR]);
                col.observe(c, &idr, true);
                let t = table(&col, c);
                assert_eq!(t.sps, vec![ParamSet { id: sps_id, nal: h264_sps(sps_id, 0xB2) }], "{at}");
                assert_eq!(t.pps, vec![ParamSet { id: pps_id, nal: h264_pps(pps_id, 0xB2) }], "{at}");
            }

            // The new sets ahead of the IDR, replacing the old SPS0 or PPS0:
            // started there, and cut to them at the IDR.
            for (sps_id, pps_id) in [(0, 0), (5, 0)] {
                let mut col = fresh();
                col.observe(c, &au(&[&h264_sps(sps_id, 0xB2), &h264_pps(pps_id, 0xB2), &H264_P]), false);
                col.observe(c, &au(&[&H264_IDR]), true);
                let t = table(&col, c);
                assert_eq!(t.sps, vec![ParamSet { id: sps_id, nal: h264_sps(sps_id, 0xB2) }], "{at}");
                assert_eq!(t.pps, vec![ParamSet { id: pps_id, nal: h264_pps(pps_id, 0xB2) }], "{at}");
            }

            // Ahead of the IDR with ids none of the old sets have: nothing
            // tells them from a source adding an SPS id, so they are merged
            // in, and the old sets stay beside the new — as they did before
            // edge#212, when an IDR carrying no sets cut nothing.
            let mut col = fresh();
            col.observe(c, &au(&[&h264_sps(5, 0xB2), &h264_pps(5, 0xB2), &H264_P]), false);
            col.observe(c, &au(&[&H264_IDR]), true);
            let t = table(&col, c);
            assert_eq!((ids(&t.sps), ids(&t.pps)), (vec![0, 5], vec![0, 1, 5]), "{at}");
        }
    }

    /// An open sequence starts again only where an access unit replaces,
    /// with other bytes, a set the sequence itself sent: a second encoder
    /// change before the random-access point, whose sets replace the first
    /// one's. Anything else joins it — a random-access point bringing a new
    /// SPS id included, so a source whose changed sets come ahead of its IDR
    /// and whose IDR adds another SPS keeps them all. A random-access point
    /// bringing a new SPS used to start the sequence again, and its cut
    /// dropped the sets sent ahead of it, the PPS its pictures name among
    /// them.
    #[test]
    fn only_a_set_replacing_one_the_sequence_sent_starts_it_again() {
        let c = VideoCodec::H264;
        let a = au(&[&h264_sps(0, 0xA1), &h264_pps(0, 0xA1), &h264_pps(1, 0xA1), &H264_IDR]);

        // Replaced twice before the IDR: the first change's PPS1 goes.
        let mut col = ParamSetCollector::default();
        col.observe(c, &a, true);
        col.observe(c, &au(&[&h264_sps(0, 0xB2), &h264_pps(0, 0xB2), &h264_pps(1, 0xB2)]), false);
        col.observe(c, &au(&[&h264_sps(0, 0xC3), &h264_pps(0, 0xC3)]), false);
        col.observe(c, &au(&[&H264_IDR]), true);
        let t = table(&col, c);
        assert_eq!(t.sps, vec![ParamSet { id: 0, nal: h264_sps(0, 0xC3) }]);
        assert_eq!(t.pps, vec![ParamSet { id: 0, nal: h264_pps(0, 0xC3) }]);

        // The changed SPS0 and PPS0 ahead of the IDR, the IDR bringing SPS1
        // and PPS1: one sequence, all four kept and A's PPS1 bytes gone.
        let mut col = ParamSetCollector::default();
        col.observe(c, &a, true);
        col.observe(c, &au(&[&h264_sps(0, 0xB2), &h264_pps(0, 0xB2)]), false);
        col.observe(c, &au(&[&h264_sps(1, 0xB2), &h264_pps(1, 0xB2), &H264_IDR]), true);
        let t = table(&col, c);
        let b =
            |id: u32| (ParamSet { id, nal: h264_sps(id, 0xB2) }, ParamSet { id, nal: h264_pps(id, 0xB2) });
        assert_eq!(t.sps, vec![b(0).0, b(1).0]);
        assert_eq!(t.pps, vec![b(0).1, b(1).1]);
    }

    /// An H.264 list as full as an `avcC` can describe — 255 PPS, 31 SPS —
    /// makes room for a new id by letting the set sent longest ago go, so the
    /// newest set is always held. The table keeps an id until a new sequence,
    /// so a source can fill a list: one whose IDRs each carry SPS0 and one
    /// PPS, its id stepping by one each GOP, used to have its 256th refused —
    /// the PPS its IDR carried and its slices named.
    #[test]
    fn a_full_avcc_list_makes_room_for_the_newest_set() {
        let c = VideoCodec::H264;
        let mut col = ParamSetCollector::default();
        for g in 0..600u32 {
            let id = g % 256;
            let tag = (g / 256) as u8;
            col.observe(c, &au(&[&h264_sps(0, 1), &h264_pps(id, tag), &H264_IDR]), true);
            let t = table(&col, c);
            assert!(t.pps.contains(&ParamSet { id, nal: h264_pps(id, tag) }), "GOP {g}: its own PPS");
            assert!(t.pps.windows(2).all(|w| w[0].id < w[1].id), "GOP {g}: sorted, unique");
            if g >= 255 {
                assert_eq!(t.pps.len(), AVCC_MAX_PPS, "GOP {g}");
                assert!(!ids(&t.pps).contains(&((g + 1) % 256)), "GOP {g}: the one sent longest ago went");
            }
        }

        // A PPS every IDR carries is never the one to go, whatever the ids
        // sent between them.
        let mut col = ParamSetCollector::default();
        for g in 0..600u32 {
            col.observe(c, &au(&[&h264_sps(0, 1), &h264_pps(0, 1), &H264_IDR]), true);
            let id = 1 + g % 255;
            col.observe(c, &au(&[&h264_pps(id, 1), &H264_P]), false);
            let t = table(&col, c);
            assert!(t.pps.len() <= AVCC_MAX_PPS);
            assert!(ids(&t.pps).contains(&0), "GOP {g}: PPS0");
            assert!(ids(&t.pps).contains(&id), "GOP {g}: PPS{id}, just sent");
        }

        // SPS, sent one to an access unit ahead of the IDR: 32 new ids,
        // merged in one by one, in a list of 31.
        let mut col = ParamSetCollector::default();
        for id in 0..=31 {
            col.observe(c, &[h264_sps(id, 1)], false);
            assert!(ids(&table(&col, c).sps).contains(&id), "SPS{id}");
        }
        col.observe(c, &au(&[&h264_pps(0, 1), &H264_IDR]), true);
        assert_eq!(ids(&table(&col, c).sps), (1..=31).collect::<Vec<u32>>());

        // SPS0, which gave way, sent again before the IDR: it replaces
        // nothing the table holds, so it is merged in like the rest and
        // makes room in turn.
        let mut col = ParamSetCollector::default();
        for id in 0..=31 {
            col.observe(c, &[h264_sps(id, 1)], false);
        }
        col.observe(c, &[h264_sps(0, 1)], false);
        col.observe(c, &au(&[&h264_pps(0, 1), &H264_IDR]), true);
        let want: Vec<u32> = [0].into_iter().chain(2..=31).collect();
        assert_eq!(ids(&table(&col, c).sps), want);
    }

    /// A random-access point starting a new sequence at a full list: the cut
    /// to what the sequence sent comes before the point's own sets go in, so
    /// they find the room it frees. The cut used to come after: the point's
    /// new id was refused at the full list, then the cut kept only that id,
    /// leaving the kind empty and the track on the old sets — and taken in a
    /// second time, the point found the room and left another table.
    #[test]
    fn a_new_sequence_at_a_full_list_keeps_its_own_sets() {
        let c = VideoCodec::H264;
        let pps_ids = |c: VideoCodec, col: &ParamSetCollector| ids(&table(col, c).pps);

        let mut first: Vec<Vec<u8>> = vec![h264_sps(0, 1)];
        first.extend((0..255).map(|id| h264_pps(id, 1)));
        first.push(H264_IDR.to_vec());
        let mut col = ParamSetCollector::default();
        col.observe(c, &first, true);
        assert_eq!(pps_ids(c, &col).len(), AVCC_MAX_PPS);
        let rap = au(&[&h264_sps(0, 2), &h264_pps(255, 2), &H264_IDR]);
        col.observe(c, &rap, true);
        let once = table(&col, c);
        assert_eq!(once.sps, vec![ParamSet { id: 0, nal: h264_sps(0, 2) }]);
        assert_eq!(once.pps, vec![ParamSet { id: 255, nal: h264_pps(255, 2) }]);
        assert!(col.complete_sets(c).is_some());
        col.observe(c, &rap, true);
        assert_eq!(table(&col, c), once, "taken in twice");

        let mut first: Vec<Vec<u8>> = (0..31).map(|id| h264_sps(id, 1)).collect();
        first.extend([h264_pps(0, 1), H264_IDR.to_vec()]);
        let mut col = ParamSetCollector::default();
        col.observe(c, &first, true);
        assert_eq!(table(&col, c).sps.len(), AVCC_MAX_SPS);
        let rap = au(&[&h264_sps(31, 2), &h264_pps(0, 2), &H264_IDR]);
        col.observe(c, &rap, true);
        let once = table(&col, c);
        assert_eq!((ids(&once.sps), pps_ids(c, &col)), (vec![31], vec![0]));
        assert!(col.complete_sets(c).is_some());
        col.observe(c, &rap, true);
        assert_eq!(table(&col, c), once, "taken in twice");
    }

    /// Whatever the access units, after each one the table holds the last
    /// parameter set seen of every kind, with its bytes — never less than
    /// the single-slot cache the track used to be built from.
    #[test]
    fn the_last_set_of_each_kind_is_always_kept() {
        let c = VideoCodec::H265;
        // (is_rap, [(kind byte, id, tag)]) — 0 = VPS, 1 = SPS, 2 = PPS.
        let script: &[(bool, &[(u8, u32, u8)])] = &[
            (true, &[(0, 0, 1), (1, 0, 1), (2, 0, 1), (2, 1, 1), (2, 2, 1)]),
            (false, &[]),
            (false, &[(2, 1, 2)]),
            (true, &[(2, 4, 1)]),
            (true, &[(1, 3, 1), (2, 0, 9), (2, 4, 1)]),
            (false, &[(0, 1, 1), (2, 7, 1)]),
            (true, &[]),
            (true, &[(0, 0, 2), (1, 0, 2), (1, 3, 2), (2, 0, 3)]),
            (false, &[(1, 0, 5), (2, 0, 3), (2, 0, 4)]),
            (true, &[(2, 9, 1), (2, 2, 2), (2, 9, 2)]),
        ];
        let make = |k: u8, id: u32, tag: u8| match k {
            0 => hevc_vps(id, tag),
            1 => hevc_sps(id, tag),
            _ => hevc_pps(id, tag),
        };
        let mut col = ParamSetCollector::default();
        let mut last: [Option<(u32, Vec<u8>)>; 3] = [None, None, None];
        for (step, (rap, sets)) in script.iter().enumerate() {
            let mut nals: Vec<Vec<u8>> = sets.iter().map(|&(k, id, tag)| make(k, id, tag)).collect();
            nals.push(if *rap { HEVC_IDR.to_vec() } else { HEVC_TRAIL.to_vec() });
            for &(k, id, tag) in sets.iter() {
                last[k as usize] = Some((id, make(k, id, tag)));
            }
            col.observe(c, &nals, *rap);
            let t = table(&col, c);
            for (k, list) in [&t.vps, &t.sps, &t.pps].into_iter().enumerate() {
                if let Some((id, nal)) = &last[k] {
                    assert!(
                        list.iter().any(|e| e.id == *id && e.nal == *nal),
                        "step {step}: kind {k} lost its last set (id {id})"
                    );
                }
                assert!(list.windows(2).all(|w| w[0].id < w[1].id), "step {step}: sorted, unique");
            }
        }
    }

    /// A parameter set for a layer other than the base layer is not one a
    /// base-layer decoder uses, and must not displace the base layer's.
    #[test]
    fn non_base_layer_hevc_sets_are_ignored() {
        let c = VideoCodec::H265;
        let mut layer1 = hevc_pps(0, 9);
        layer1[1] = (1 << 3) | 1; // nuh_layer_id 1, temporal_id_plus1 1
        let mut layer32 = hevc_pps(0, 8);
        layer32[0] |= 1; // nuh_layer_id 32
        assert_eq!(classify(c, &layer1), None);
        assert_eq!(classify(c, &layer32), None);
        let mut col = ParamSetCollector::default();
        let base = au(&[&hevc_vps(0, 1), &hevc_sps(0, 1), &hevc_pps(0, 1), &HEVC_IDR]);
        col.observe(c, &base, true);
        let before = table(&col, c);
        col.observe(c, &au(&[&layer1, &layer32, &HEVC_IDR]), true);
        assert_eq!(table(&col, c), before);
    }

    #[test]
    fn a_codec_change_resets_the_table() {
        let mut col = ParamSetCollector::default();
        col.observe(VideoCodec::H264, &au(&[&h264_sps(0, 1), &h264_pps(0, 1), &H264_IDR]), true);
        assert!(col.complete_sets(VideoCodec::H264).is_some());
        assert!(col.sets(VideoCodec::H265).is_none());
        col.observe(VideoCodec::H265, &au(&[&hevc_pps(0, 1), &HEVC_TRAIL]), false);
        assert!(col.sets(VideoCodec::H264).is_none());
        let t = table(&col, VideoCodec::H265);
        assert_eq!((ids(&t.vps), ids(&t.sps), ids(&t.pps)), (vec![], vec![], vec![0]));
        assert!(col.complete_sets(VideoCodec::H265).is_none(), "no VPS or SPS yet");
    }

    /// `avcC` counts SPS in five bits and PPS in eight; one access unit
    /// carrying more than either keeps the first ids it sent that fit rather
    /// than writing a count that wraps — the lowest ones, for a source sending
    /// them in id order. (Across access units a new id makes room:
    /// `a_full_avcc_list_makes_room_for_the_newest_set`.)
    #[test]
    fn the_avcc_caps_hold() {
        let c = VideoCodec::H264;
        let mut nals: Vec<Vec<u8>> = (0..=31).map(|id| h264_sps(id, 1)).collect();
        nals.extend((0..=255).map(|id| h264_pps(id, 1)));
        nals.push(H264_IDR.to_vec());
        let mut col = ParamSetCollector::default();
        col.observe(c, &nals, true);
        let t = table(&col, c);
        assert_eq!(t.sps.len(), AVCC_MAX_SPS);
        assert_eq!(t.pps.len(), AVCC_MAX_PPS);
        assert_eq!(ids(&t.pps), (0..255).collect::<Vec<u32>>());

        // The id past the first that fit is left out as if never sent: a
        // random-access point re-sending the 31 SPS held, with a 32nd that
        // cannot go in, starts no sequence, so the PPS5 sent between
        // random-access points stays — taken for a new SPS, the 32nd would
        // start one and cut PPS5 away for a set the table never took — and
        // taken in twice, the point leaves the table as once does.
        let mut col = ParamSetCollector::default();
        let mut first: Vec<Vec<u8>> = (0..31).map(|id| h264_sps(id, 1)).collect();
        first.extend([h264_pps(0, 1), H264_IDR.to_vec()]);
        col.observe(c, &first, true);
        col.observe(c, &au(&[&h264_pps(5, 1), &H264_P]), false);
        let mut rap: Vec<Vec<u8>> = (0..=31).map(|id| h264_sps(id, 1)).collect();
        rap.extend([h264_pps(0, 1), H264_IDR.to_vec()]);
        col.observe(c, &rap, true);
        let once = table(&col, c);
        assert_eq!((ids(&once.sps), ids(&once.pps)), ((0..31).collect::<Vec<u32>>(), vec![0, 5]));
        col.observe(c, &rap, true);
        assert_eq!(table(&col, c), once, "taken in twice");
    }

    #[test]
    fn contains_all_is_a_subset_check() {
        let set = |pps: &[(u32, u8)]| ParamSets {
            vps: Vec::new(),
            sps: vec![ParamSet { id: 0, nal: h264_sps(0, 1) }],
            pps: pps.iter().map(|&(id, tag)| ParamSet { id, nal: h264_pps(id, tag) }).collect(),
        };
        let track = set(&[(0, 1), (1, 1), (2, 1)]);
        assert!(track.contains_all(&track));
        assert!(track.contains_all(&set(&[(0, 1), (1, 1)])), "an omission is not a change");
        assert!(!track.contains_all(&set(&[(0, 1), (1, 2)])), "changed bytes are");
        assert!(!track.contains_all(&set(&[(0, 1), (3, 1)])), "so is a new id");
        let mut other_sps = set(&[(0, 1)]);
        other_sps.sps[0].nal = h264_sps(0, 2);
        assert!(!track.contains_all(&other_sps));
    }

    /// `has_every_id` asks only whether each id is there: the bytes under it
    /// may differ.
    #[test]
    fn has_every_id_ignores_bytes() {
        let set = |pps: &[(u32, u8)]| ParamSets {
            vps: Vec::new(),
            sps: vec![ParamSet { id: 0, nal: h264_sps(0, 1) }],
            pps: pps.iter().map(|&(id, tag)| ParamSet { id, nal: h264_pps(id, tag) }).collect(),
        };
        let track = set(&[(0, 1), (1, 1)]);
        let mut other_bytes = set(&[(0, 2), (1, 3)]);
        other_bytes.sps[0].nal = h264_sps(0, 9);
        assert!(track.has_every_id(&other_bytes), "the same ids, other bytes");
        assert!(!track.has_every_id(&set(&[(0, 1), (1, 1), (2, 1)])), "one more id");
        assert!(track.has_every_id(&ParamSets::default()), "nothing asked for");
        let mut other_sps = set(&[(0, 1)]);
        other_sps.sps[0].id = 1;
        assert!(!track.has_every_id(&other_sps), "an SPS id the track lacks");
    }

    /// `single` keeps one entry of each kind whatever the bytes — the
    /// re-encoder's and the tests' tracks — and no VPS for H.264.
    #[test]
    fn single_keeps_one_of_each_whatever_the_bytes() {
        let s = ParamSets::single(
            VideoCodec::H264,
            vec![0x40],
            vec![0x67, 0x42, 0xC0, 0x1E],
            vec![0x68, 0xCE],
        );
        assert!(s.vps.is_empty());
        assert_eq!(s.sps, vec![ParamSet { id: 0, nal: vec![0x67, 0x42, 0xC0, 0x1E] }]);
        assert_eq!(s.pps, vec![ParamSet { id: 0, nal: vec![0x68, 0xCE] }]);
        let s = ParamSets::single(VideoCodec::H265, Vec::new(), hevc_sps(4, 1), hevc_pps(9, 1));
        assert_eq!((ids(&s.vps), ids(&s.sps), ids(&s.pps)), (vec![0], vec![4], vec![9]));
        assert!(s.vps[0].nal.is_empty());
        assert!(s.is_complete(VideoCodec::H265));
    }
}
