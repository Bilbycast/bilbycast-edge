// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Per-output PCR-anchored wire emission.
//!
//! One thread per output, decoupled from the Tokio runtime so wire timing
//! does not depend on the timer wheel. Userspace sleeps — `tokio::time::
//! sleep`, `std::thread::sleep`, and even `clock_nanosleep` on a
//! `SCHED_FIFO` thread — are unreliable at sub-1 ms targets. Two release
//! paths are available, picked per output at spawn time based on a
//! one-shot capability probe:
//!
//! - **SO_TXTIME** (preferred, Linux ≥ 4.19, requires the
//!   `wire_emit_txtime` setsockopt to succeed): each datagram carries a
//!   `SCM_TXTIME` CMSG with a target nanosecond timestamp; the kernel
//!   ETF qdisc (and on supported NICs, hardware tx scheduling) honours
//!   the timestamp without further userspace involvement. Sub-µs jitter
//!   with ETF + NIC HW offload; ~1–10 µs with software ETF; same as
//!   no-pacing if ETF qdisc isn't installed (kernel ignores the CMSG
//!   silently — degrades gracefully).
//! - **`clock_nanosleep` fallback** (Linux without setsockopt
//!   permission, kernels < 4.19, non-Linux): the thread sleeps to the
//!   target via `clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME)` and
//!   then issues a blocking `send_to`. Realistic envelope: ~50–500 µs at
//!   SCHED_FIFO under typical desktop load, ~1–5 ms at SCHED_OTHER.
//!   Acceptable for ≤ 6 Mbps TS; degraded above that. At ST 2110
//!   regimes (250 k+ pps) userspace sleep cannot pace at all and the
//!   emitter logs a Critical event + emits unpaced.
//!
//! Both paths share the same target-derivation math.
//!
//! ## Anchors
//!
//! Two anchor strategies, selected by [`AnchorSource`]:
//!
//! - [`AnchorSource::Pcr`] (TS regime): the emitter parses each datagram
//!   for an MPEG-TS PCR sample. PCR-bearing datagrams re-anchor the
//!   wallclock target. Non-PCR datagrams interpolate across the PCR
//!   interval they sit in: to the PCR that closes it when that one is
//!   already queued ([`WireTxReceiver::next_pcr`]), else over the length
//!   and byte count of the last interval, as an estimate. So their spacing
//!   follows the stream's own byte count (`observed_rate_bps`, an inter-PCR
//!   EMA, is telemetry on this path and the servo's rate input). There is
//!   no "declared bitrate" parameter —
//!   open-loop pacing on a configured rate drifts when the encoder runs
//!   above (or below) the configured target, and that drift is what
//!   reverted the prior wire_emit integration on 2026-05-09. Measuring
//!   the interval from the stream itself is the universal fix regardless
//!   of codec, rate-control mode, or encoder backend.
//! - [`AnchorSource::St2110Raster`] (uncompressed video regime): the
//!   caller computes a per-packet `target_tx_time_ns` from the active
//!   ST 2110-21 frame raster and passes it on the [`WireDatagram`]. The
//!   emitter just delivers at the requested time.
//!
//! ## First-datagram preroll
//!
//! Anchor on the first datagram: `wall_anchor_ns = monotonic_now() +
//! PREROLL_NS` (50 ms). Emit there. Subsequent PCRs re-anchor.
//!
//! ## Late-rebase
//!
//! If a PCR *arrives* more than 5 ms after its target (an encoder stall,
//! arrival jitter past the cushion), `wall_anchor` moves to its arrival: a
//! step later instead of every following PCR leaving late. The step is the
//! data's lateness, so the anchor settles at the worst arrival seen and a
//! stall that recurs fits in the cushion the first one left.
//!
//! A PCR that was already queued at its target and is only released late —
//! the emitter woke late, or a batch took long to send — is the emitter's
//! own lateness and moves nothing: it leaves at once and the datagrams
//! behind it catch the timeline up. Keeping that lateness too, as this code
//! once did, stacked one step per occurrence until the residence cap shed:
//! about 1 s of programme every 15-19 s on an output re-encoding video
//! (edge#209).
//!
//! ## Ordering floor
//!
//! Successive targets never go backwards (a discontinuity or a late-rebase
//! restarts the timeline on purpose): one that would is lifted
//! to the previous target + 1 µs. The floor lifts the *returned* instant
//! only and never moves `wall_anchor`, which stays the PCR-implied instant
//! of the latest anchor PCR. On the `clock_nanosleep` tier the emitter
//! derives a datagram only after sleeping to the previous target, so the
//! floor only ever fires on a target already in the past and changes no
//! emission instant. Moving the anchor with it, as this code once did, folded every
//! late wake into permanent egress latency (edge#157).
//!
//! ## Discontinuity
//!
//! A PCR jump > 500 ms forward or any backwards step resets the anchor
//! and resumes from the new PCR. Mirrors `engine::pcr_pll` and
//! `stats::pcr_trust`. The new time base goes on where the old one ended,
//! at the latency the output had, with two corrections
//! ([`TargetState::seam_ns`]): it gets at least the preroll's cushion, and
//! it gives back part of the latency nothing has used since the last seam,
//! 50 ms or a quarter of it. A source that loops hands its new time base over a little
//! early, behind the old one's tail, and keeping that lead added a step per
//! loop (edge#209).
//!
//! ## Cancellation
//!
//! `recv_timeout(50 ms)` polls the cancellation token; the emitter exits
//! within ~50 ms of cancel. Channel disconnect (encoder dropped) also
//! exits cleanly.
//!
//! ## Wrap is the caller's job
//!
//! [`WireDatagram::bytes`] is on-the-wire-final. RTP wrap, FEC packet
//! framing, ST 2110 RFC 4175 packetisation — all handled upstream. This
//! lets multiple emitters share a wrap state (2022-7 dual-leg with
//! byte-identical RTP headers on Red + Blue) and lets one emitter carry
//! mixed traffic on one socket (RTP media + RTP FEC).
//!
//! ## Stats
//!
//! `packets_sent`, `bytes_sent` on every successful send.
//! `record_latency(recv_time_us)` on every successful send.
//! `record_pcr_egress(pcr, now_us)` on every PCR-bearing send.
//! `packets_dropped` is incremented by the caller on `try_send::Full`.

use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError, sync_channel};
use std::time::Duration;

use bytes::Bytes;
use tokio_util::sync::CancellationToken;

use crate::config::models::EgressPacingMode;
use crate::engine::ts_parse::PcrSpan;
use crate::stats::collector::OutputStatsAccumulator;

/// 50 ms preroll on the first emit. Avoids the immediate send-cliff
/// when the first datagram arrives at the wire thread before the
/// encoder has settled.
const PREROLL_NS: u64 = 50_000_000;

/// If a PCR arrives after its target by more than this, rebase
/// `wall_anchor` to its arrival. Causes a one-time jitter step at the
/// rebase moment; without it, a single late burst pins the anchor
/// permanently behind the data and subsequent PCRs all emit ASAP. Judged on
/// arrival, never on the instant the emitter got to it: see "Late-rebase"
/// in the module doc.
const LATE_REBASE_THRESHOLD_NS: u64 = 5_000_000;

/// Hard upper bound on how far into the future a single derive_target
/// return may sit relative to `now_ns`. The closed-loop pacer can drift
/// `wall_anchor` ahead of wallclock during catch-up bursts (e.g. SRT
/// jitter-buffer dump on connect, or input-switch backlog drain) — once
/// past the bound, the natural-paced math keeps stretching the target
/// further out, the userspace mpsc fills, and `try_send` from the
/// producer collapses to drop-on-full at single-digit packet rates.
/// Capping at 200 ms is harmless on the SO_TXTIME path (the kernel ETF
/// qdisc has plenty of margin) and breaks the death spiral on the
/// clock_nanosleep fallback where the userspace queue is the bottleneck.
const MAX_FUTURE_LOOKAHEAD_NS: u64 = 200_000_000;

/// 500 ms in 27 MHz ticks. PCR jumps beyond this trigger an anchor reset.
const PCR_DISCONTINUITY_27MHZ: i64 = 13_500_000;

/// If no PCR is seen on anchor_pid for this long, reset the anchor so
/// the emitter can re-lock on a different PID (input switch). 200 ms
/// covers 5× the typical 40 ms PCR cadence — long enough to ride out
/// a single lost PCR packet, short enough to re-lock within one GOP.
/// See [`TargetState::track_pcr_pid`] for the two clocks it is judged on.
const PCR_ANCHOR_STALE_NS: u64 = 200_000_000;

/// How many datagrams [`WireTxReceiver::next_pcr`] may hold off the channel
/// while it looks for the next PCR. 100 ms, the longest PCR interval
/// ISO/IEC 13818-1 allows, is about 1900 datagrams at 200 Mbps. It bounds
/// what a stream without PCR adds to [`WIRE_CHANNEL_CAP`].
const PCR_LOOKAHEAD_MAX: usize = 2048;

/// `recv_timeout` polling cadence. Bounds cancel latency.
const RECV_POLL: Duration = Duration::from_millis(50);

/// Drain MSG_ERRQUEUE every Nth packet on the SO_TXTIME path. ~1024
/// packets ≈ 1.7 s at 6 Mbps TS ≈ 4 ms at ST 2110 1080p50. Cheap (one
/// non-blocking `recvmsg` call returning EAGAIN when empty).
const SO_TXTIME_ERRQUEUE_DRAIN_EVERY: u64 = 1024;

/// Minimum lead time (ns) stamped into a SO_TXTIME launch timestamp on the
/// ETF path. The `etf` qdisc DROPS any packet whose launch time is at or
/// behind "now" when it reaches the qdisc (its `delta` lookahead is 200 µs);
/// the generator legitimately emits "now" targets (late-rebase, PCR
/// discontinuities, input-switch resets, catch-up on bursty/contribution
/// sources), and on a bursty source that dropped ~14 % of packets at the
/// qdisc. Flooring the launch time to `now + ETF_LATE_FLOOR_NS` turns a late
/// packet into "emit ~1 ms from now" instead of a drop. 1 ms is comfortably
/// above the 200 µs etf `delta` + sendmsg→qdisc latency, and trivial added
/// latency. On-time targets (the common case) already exceed the floor and
/// pass through untouched; because both the derived target and the floor are
/// monotonically non-decreasing, the floored stream stays ordered (no etf
/// reorder of HEVC reference frames).
///
/// Sized at 15 ms (not the etf `delta` + a hair): the floor must also cover
/// the gap between stamping `now` here and the etf qdisc's hrtimer actually
/// dequeuing the packet. On a contended box where the SCHED_FIFO wire-emit
/// thread shares cores with the input/media-pacer threads, that gap was
/// observed to exceed 1 ms for ~13 % of packets — etf then dropped them as
/// late (data loss). 15 ms is comfortably past worst-case scheduling slop yet
/// well inside the receiver's T-STD jitter buffer (output PCR carries 80 ms
/// preroll), so a floored (late) packet is delivered intact, just slightly
/// late, instead of dropped. CPU-isolating the wire-emit thread
/// (`BILBYCAST_WIRE_EMIT_CPUS`) is the complementary deployment-side fix.
const ETF_LATE_FLOOR_NS: u64 = 15_000_000;

/// Channel capacity. Bumped from 1024 → 8192 to absorb startup
/// bursts that previously caused drop-on-full at the `wire_tx`
/// boundary:
///   - SRT input jitter-buffer dumps 1+ s of buffered media on
///     connect (at 50 Mbps, ~4800 packets in one burst);
///   - PCR PLL pre-lock, first-emit preroll, and 2022-7 dual-leg
///     merge transients all push more than 1024 datagrams through
///     before the wire pacer stabilises;
///   - ST 2110-20 narrow-profile frame bursts approach ~5700
///     packets per frame at 1080p50 (one frame in <1 ms followed
///     by ~20 ms of pacing), and the higher cap covers a full
///     frame plus the next being prepared.
///
/// 8192 datagrams ≈ 14 s in-flight at 6 Mbps TS / ~3.5 s at 25 Mbps
/// / 30 ms at 3 Gbps ST 2110. Memory cost is ~400 KB of slot space
/// per output socket (8192 × ~48 B); the heap behind each
/// `Bytes::clone` is refcounted and only held while a slot is
/// occupied. At ST 2110 rates with SO_TXTIME, the kernel takes
/// packets at line rate so the queue stays nearly empty in steady
/// state regardless — depth only matters during transients.
pub const WIRE_CHANNEL_CAP: usize = 8192;

// `MIN_BITRATE_BPS` was a clamp on the natural-paced
// `wall + bytes/observed_rate` interpolation. Removed alongside the
// natural pacing itself — between PCRs we now emit ASAP, and PCR-to-PCR
// targets come from the source's PCR clock difference (no rate divisor
// involved). See `derive_target_raw` for the rationale.

// ── Wire-tx depth tracking for codec backpressure ──────────────────────
//
// The codec thread upstream (engine::transcode_chain::run_chain) needs
// to know how deep the wire pacer's queue is so it can pause before
// over-producing during transient encoder bursts. Without this, a VBR
// encoder that briefly overshoots its target rate during a complex
// scene fills the wire_tx channel, hits the cap, and drops. cell24 x264
// surfaces this on every long run at t=270 s when the source content
// drives the encoder into a sustained overshoot window.
//
// The depth is shared via a single `Arc<AtomicUsize>` updated on every
// successful `try_send` (incr) and `recv_timeout` (decr). The codec
// thread polls it once per frame; if it's above
// `BACKPRESSURE_THRESHOLD` (75% of cap) the codec sleeps one frame
// interval before encoding more. This naturally rate-matches the
// encoder to the wire pacer's drain rate without any explicit rate
// limit — once the queue drains below the threshold the codec resumes
// at full speed.

/// Codec backpressure kicks in at 75% of WIRE_CHANNEL_CAP. Below this
/// the codec runs at full speed; above, it sleeps one frame interval
/// before each encode to let the wire pacer drain.
pub const WIRE_CHANNEL_BACKPRESSURE_THRESHOLD: usize = (WIRE_CHANNEL_CAP * 3) / 4;

/// Wraps a `SyncSender<WireDatagram>` with a shared depth counter so
/// upstream codec threads can apply backpressure when the wire pacer
/// falls behind. Cloneable; all clones share the same depth.
#[derive(Clone)]
pub struct WireTxHandle {
    tx: SyncSender<WireDatagram>,
    depth: Arc<std::sync::atomic::AtomicUsize>,
}

impl WireTxHandle {
    /// Try to send a datagram. Returns `Ok(())` on success (depth
    /// incremented), `Err(WireDatagram)` if the channel was full (depth
    /// unchanged, caller decides whether to count the drop).
    /// Stamps `enqueue_us` so the emitter's residence-cap shed measures
    /// wire-queue dwell only (see `WireDatagram::enqueue_us`).
    pub fn try_send(&self, mut dg: WireDatagram) -> Result<(), WireDatagram> {
        dg.enqueue_us = crate::util::time::now_us();
        match self.tx.try_send(dg) {
            Ok(()) => {
                self.depth.fetch_add(1, Ordering::Release);
                Ok(())
            }
            Err(std::sync::mpsc::TrySendError::Full(dg)) => Err(dg),
            Err(std::sync::mpsc::TrySendError::Disconnected(dg)) => Err(dg),
        }
    }

    /// Snapshot of the depth Arc, for passing into upstream codec
    /// threads that need to poll it independently of the sender.
    pub fn depth_handle(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        Arc::clone(&self.depth)
    }
}

/// Wraps a `Receiver<WireDatagram>` so the depth counter decrements on
/// every datagram handed out. The wire-emit thread owns this; no other
/// code path should construct or hold a `WireTxReceiver`.
struct WireTxReceiver {
    rx: Receiver<WireDatagram>,
    depth: Arc<std::sync::atomic::AtomicUsize>,
    /// Datagrams [`Self::next_pcr`] has taken off the channel, in order, and
    /// not handed out. Still queued as far as `depth` is concerned.
    ahead: VecDeque<WireDatagram>,
    /// The PID `ahead` has been searched for.
    scan_pid: Option<u16>,
    /// How many datagrams at the front of `ahead` have been searched, and
    /// their bytes. The search stops at a PCR, so only the last of them can
    /// carry one.
    scanned: usize,
    scanned_bytes: u64,
    /// The PCR that last searched datagram carries, if it does.
    found_pcr: Option<u64>,
}

/// The next PCR waiting in the wire queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct QueuedPcr {
    pcr_27mhz: u64,
    /// Bytes still queued up to and including the datagram that carries it.
    bytes: u64,
}

impl WireTxReceiver {
    fn new(rx: Receiver<WireDatagram>, depth: Arc<std::sync::atomic::AtomicUsize>) -> Self {
        Self {
            rx,
            depth,
            ahead: VecDeque::new(),
            scan_pid: None,
            scanned: 0,
            scanned_bytes: 0,
            found_pcr: None,
        }
    }

    fn recv_timeout(&mut self, timeout: Duration) -> Result<WireDatagram, RecvTimeoutError> {
        let dg = match self.pop_ahead() {
            Some(dg) => dg,
            None => self.rx.recv_timeout(timeout)?,
        };
        self.count_out();
        Ok(dg)
    }

    fn try_recv(&mut self) -> Result<WireDatagram, TryRecvError> {
        let dg = match self.pop_ahead() {
            Some(dg) => dg,
            None => self.rx.try_recv()?,
        };
        self.count_out();
        Ok(dg)
    }

    fn count_out(&self) {
        // Saturate-on-underflow guard: depth is incremented on send and
        // decremented here. Under normal flow they balance, but on
        // shutdown the receiver may drain after the sender has been
        // dropped — keep the count non-negative.
        self.depth.try_update(Ordering::Release, Ordering::Acquire, |d| {
            Some(d.saturating_sub(1))
        }).ok();
    }

    fn pop_ahead(&mut self) -> Option<WireDatagram> {
        let dg = self.ahead.pop_front()?;
        if self.scanned > 0 {
            self.scanned -= 1;
            self.scanned_bytes -= dg.bytes.len() as u64;
            if self.scanned == 0 {
                self.found_pcr = None;
            }
        }
        Some(dg)
    }

    /// The next PCR on `pid` among the datagrams queued behind the one last
    /// handed out, or `None` when none has arrived yet. Never waits. Each
    /// datagram is searched once however often this is called.
    fn next_pcr(&mut self, pid: u16) -> Option<QueuedPcr> {
        if self.scan_pid != Some(pid) {
            self.scan_pid = Some(pid);
            self.scanned = 0;
            self.scanned_bytes = 0;
            self.found_pcr = None;
        }
        while self.found_pcr.is_none() {
            if self.scanned == self.ahead.len() {
                if self.ahead.len() >= PCR_LOOKAHEAD_MAX {
                    return None;
                }
                self.ahead.push_back(self.rx.try_recv().ok()?);
            }
            let dg = &self.ahead[self.scanned];
            self.scanned += 1;
            self.scanned_bytes += dg.bytes.len() as u64;
            self.found_pcr =
                crate::engine::ts_parse::pcr_span_in_ts_buffer_pid(dg.ts(), Some(pid))
                    .map(|s| s.first);
        }
        self.found_pcr.map(|pcr_27mhz| QueuedPcr { pcr_27mhz, bytes: self.scanned_bytes })
    }
}

/// Anchor strategy chosen at spawn time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorSource {
    /// PCR-anchored (MPEG-TS). The emitter parses each datagram for a
    /// PCR sample; cold-start emits ASAP; observed inter-PCR rate
    /// disciplines between-PCR pacing. `WireDatagram::target_tx_time_ns`
    /// is ignored.
    Pcr,
    /// Caller-supplied target (ST 2110-20/-23 raster pacing).
    /// `WireDatagram::target_tx_time_ns` MUST be set; the emitter
    /// delivers at the requested wallclock time without parsing the
    /// payload.
    St2110Raster,
}

/// Wire-pacing QoS class — selects whether an output may ride the kernel
/// ETF / SO_TXTIME hard-drop path. Orthogonal to [`AnchorSource`] (which
/// only decides how the send target is *derived*); this decides which
/// traffic class the packets land on.
///
/// The ETF qdisc DROPS any packet whose launch time has already passed
/// when it reaches the qdisc. That is correct for ST 2110 uncompressed
/// essence (no receiver re-timing buffer — wire precision is the only
/// timing source) but WRONG for compressed MPEG-TS, where the receiver
/// reconstructs timing from PCR + its jitter buffer (and from SRT/RIST
/// TSBPD when carried over those). A compressed feed forced onto the etf
/// class loses packets as "late" on a contended box — unrecoverable on
/// RTP/UDP (no ARQ). So compressed outputs stay LOSSLESS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WirePacingClass {
    /// Compressed MPEG-TS (UDP / RTP / SMPTE 302M; every codec). **NEVER** paced
    /// by the kernel etf qdisc: etf DROPS any packet whose launch time has
    /// already passed when it reaches the qdisc — unrecoverable corruption on
    /// bare UDP/RTP (no ARQ) that freezes video to the next IDR. The receiver
    /// re-times from PCR + its own jitter buffer (and from SRT/RIST TSBPD when
    /// carried onward), so a few-ms-late packet is harmless but a dropped one is
    /// not. Paced in userspace by `clock_nanosleep` on a SCHED_FIFO thread
    /// (~50–500 µs p99 — broadcast tier-2, ample for any PCR-re-clocking
    /// receiver), with the closed-loop release servo bounding latency. When the
    /// operator has installed the etf qdisc (its priomap routes skb-priority 0,
    /// the kernel default, to the etf TC0 class), a Lossless output is pinned to
    /// a NON-etf `SO_PRIORITY` so its plain sends are queued by fq_codel rather
    /// than late-dropped by etf — the DSCP wire byte (set separately via IP_TOS)
    /// is unaffected, so downstream QoS marking is preserved.
    Lossless,
    /// ST 2110 essence (-20/-23 video, -30/-31 audio, -40 ANC). No
    /// receiver re-timing buffer, so wire precision matters: eligible for
    /// SO_TXTIME + the ETF qdisc class when the operator enabled it
    /// (`BILBYCAST_ENABLE_TXTIME=1`) and the setsockopt probe succeeds.
    EtfEligible,
}

/// Egress de-jitter / smoothing-buffer policy for the wire emitter.
///
/// Compressed MPEG-TS (`WirePacingClass::Lossless`) must never let a
/// source-rate-vs-wallclock mismatch or burst grow the internal queue
/// unbounded (the diagnosed 47 s latency runaway). When `enabled`, the
/// `clock_nanosleep` drain enforces a hard RESIDENCE CAP: a datagram that
/// has waited longer than `shed_residence_ns` (and the stale backlog behind
/// it) is shed and the pacing anchor re-set to "now", bounding output
/// latency by construction — the downstream receiver re-clocks from the
/// (untouched) PCR via its own T-STD buffer. ST 2110
/// (`WirePacingClass::EtfEligible`) sets `enabled = false`: its strict
/// raster / SO_TXTIME pacing owns timing and has no receiver re-clock.
/// Full rationale + IRD references: `docs/egress-dejitter-design.md`.
#[derive(Clone, Copy, Debug)]
pub struct DejitterConfig {
    pub enabled: bool,
    /// Hard end-to-end residence cap (ns); older datagrams are shed.
    pub shed_residence_ns: u64,
    /// After a shed, drain the wire channel down to this many datagrams
    /// (the de-jitter buffer setpoint floor, ~56 ms @ 6 Mbps for 32).
    pub drain_floor_dgms: usize,
    /// Release-rate servo setpoint: the buffer fill (in ms of content) the
    /// servo holds the queue centred on. The ±authority rate trim pulls the
    /// fill back toward this. 0 disables the servo (shed-only). Default 60 ms.
    pub setpoint_ms: u64,
    /// Servo rate authority in permille (‰) of the recovered source rate.
    /// 50 = ±5 %: enough to absorb any realistic source-vs-wallclock ppm
    /// offset, small enough that the induced PCR_OJ stays inside the
    /// receiver T-STD. Default 50.
    pub authority_permille: u64,
    /// De-jitter buffer mode (OPT-IN): build + hold a `setpoint_ms` cushion so
    /// a bursty/jittery contribution is metered out smoothly. Engaged ONLY when
    /// the operator explicitly sets a per-output `egress_buffer_ms` (manager-
    /// configurable; validation requires `egress_pacing: "servo"`). When
    /// `false` (the default — `egress_buffer_ms` unset) the servo keeps its
    /// legacy emit-on-arrival behaviour byte-for-byte, so the default deploy
    /// carries zero regression risk and adds no latency. Set an
    /// `egress_buffer_ms` to turn the output into a real de-jitter buffer that
    /// absorbs `~setpoint_ms` of arrival jitter (at the cost of that latency).
    pub seed_cushion: bool,
    /// Pacing model for the released datagrams (independent of the residence
    /// cap, which is always governed by `enabled`). `true` → the rate-leaky-
    /// bucket **servo** (`derive_target_servo`): bounds latency by metering at
    /// the recovered source rate, but smooths *rate* rather than aligning *PCR
    /// instants*, so per-packet PCR_AC degrades to tens/hundreds of ms on a
    /// contended box. `false` → **open-loop PCR-delta** pacing (`derive_target`):
    /// emits each packet at its PCR-implied wall instant (PCR_AC ≈ the input's
    /// own PDV — tier-2), self-draining any backlog via the `.max(now)` guard;
    /// the (always-on) residence cap is the sole runaway bound. Open-loop is the
    /// tier-1 choice for PCR-disciplined / `ffmpeg -re`-class sources; the servo
    /// suits sources with a sustained source-vs-wallclock rate offset where the
    /// cap would otherwise sawtooth-shed. Selected at construction from the
    /// per-output `egress_pacing` config field (`"servo"`). Ignored when
    /// `forward_cadence` is set.
    pub use_servo: bool,
    /// Forward at the INPUT's own cadence — emit each datagram as it arrives, no
    /// edge re-pacing (the residence cap still applies as a runaway backstop).
    /// This is the **default** for compressed: the upstream (SRT/RIST TSBPD,
    /// `media_player` pacer, a clean encoder) has already paced the stream, and
    /// the downstream receiver re-clocks from PCR + its own buffer. Re-metering a
    /// variable-bitrate feed to a smooth rate (servo) or to PCR-delta targets
    /// (open-loop) HOLDS each I-frame burst → egress latency swings on the GOP
    /// cadence → receiver-buffer under/overrun (the "freezes/pixelates every few
    /// seconds on a clean SRT feed" symptom). Forwarding preserves the source's
    /// own low-jitter timing (output PCR_AC ≈ input PDV) at the lowest latency.
    /// Per-output `egress_pacing: "pcr"` re-enables open-loop PCR-delta pacing
    /// (for 2022-7 hitless coherence / strict T-STD), `"servo"` the rate servo
    /// (for a genuinely bursty raw-UDP ingress that nothing upstream has
    /// smoothed). Both are manager-configurable per output — no env vars.
    pub forward_cadence: bool,
}

impl DejitterConfig {
    /// Test-only convenience: the rate servo with no cushion (60 ms setpoint,
    /// ±5 % authority, 1000 ms residence cap) — what production builds via
    /// `lossless(EgressPacingMode::Servo, None)`.
    #[cfg(test)] // test-only convenience wrapper; production paths call lossless
    pub fn servo() -> Self {
        Self::lossless(EgressPacingMode::Servo, None)
    }

    /// Policy for compressed (`Lossless`) outputs, built from the per-output
    /// manager-configurable config: `egress_pacing` selects the pacing model
    /// (forward / pcr / servo — see [`EgressPacingMode`]) and
    /// `egress_buffer_ms` seeds the servo's de-jitter cushion (validation
    /// guarantees it is only set in servo mode; clamped to [20, 2000] ms,
    /// 60 ms servo setpoint when unset). The residence cap is
    /// `max(4×setpoint, 1000)` ms so a bigger buffer gets proportionally
    /// more burst headroom before the hard shed.
    pub fn lossless(mode: EgressPacingMode, egress_buffer_ms: Option<u32>) -> Self {
        // De-jitter (cushion) is OPT-IN: only when the operator explicitly set
        // a per-output egress_buffer_ms. Unset → legacy emit-on-arrival servo
        // (no cushion, no added latency, no regression).
        let seed_cushion = egress_buffer_ms.is_some();
        let setpoint_ms = egress_buffer_ms.map(|m| m as u64).unwrap_or(60).clamp(20, 2000);
        // The residence cap is the LAST-RESORT runaway bound, NOT a normal-
        // operation shedder. It must clear (a) the servo's own
        // MAX_FUTURE_LOOKAHEAD_NS (200 ms) hold and (b) the realistic
        // contribution-ingress burst envelope (an SRT/RIST TSBPD release or an
        // input-switch buffer dump is routinely 200–500 ms). The old 250 ms
        // floor sat only 50 ms above the lookahead, so the cap shed datagrams
        // the pacer was legitimately holding — on a compressed feed that is
        // unrecoverable corruption (measured: ~50 % of a normal feed shed under
        // burst → the VLC breakup). 1000 ms clears the lookahead + burst
        // envelope and still sits inside the receiver T-STD / SRT-onward re-clock
        // window. Pacing rate-/PCR-tracking (not this cap) prevents the 47 s
        // runaway, so a generous cap costs nothing at steady state (residence
        // stays near 0) and only bounds a genuine sustained drift.
        let cap_ms =
            (setpoint_ms.saturating_mul(4)).max(1_000).clamp(setpoint_ms.saturating_add(40), 5_000);
        // Pacing model — per-output `egress_pacing` (manager-configurable):
        //   forward (DEFAULT) → forward at input cadence (no re-pace);
        //   pcr   → open-loop PCR-delta (tier-1 PCR_AC; for 2022-7 / strict);
        //   servo → rate leaky-bucket (for a bursty raw-UDP ingress).
        // The residence cap above is active in ALL modes (gated on `enabled`).
        let (forward_cadence, use_servo) = match mode {
            EgressPacingMode::Forward => (true, false),
            EgressPacingMode::Pcr => (false, false),
            EgressPacingMode::Servo => (false, true),
        };
        Self {
            enabled: true,
            shed_residence_ns: cap_ms.saturating_mul(1_000_000),
            drain_floor_dgms: 32,
            setpoint_ms,
            authority_permille: 50,
            seed_cushion,
            use_servo,
            forward_cadence,
        }
    }

    /// Whether a TS output is paced on its own PCR (`egress_pacing: "pcr"`).
    fn is_open_loop(&self) -> bool {
        self.enabled && !self.forward_cadence && !self.use_servo
    }

    /// No de-jitter (ST 2110 strict pacing / SO_TXTIME owns timing).
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            shed_residence_ns: 0,
            drain_floor_dgms: 0,
            setpoint_ms: 0,
            authority_permille: 0,
            seed_cushion: false,
            use_servo: false,
            forward_cadence: false,
        }
    }
    /// Residence cap in microseconds (for comparison with `recv_time_us`).
    fn shed_residence_us(&self) -> u64 {
        self.shed_residence_ns / 1_000
    }
}

impl Default for DejitterConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

/// One datagram on its way to the wire. `bytes` is on-the-wire-final
/// (caller has already wrapped RTP / FEC / RFC 4175 / etc.).
///
/// `bytes::Bytes` so callers feeding from a `BytesMut` staging buffer
/// can `.freeze()` (zero-copy) instead of `.to_vec()` (per-datagram
/// heap copy on the data path). For 2022-7 dual-leg, `Bytes::clone()`
/// is a refcount bump — no copy.
#[derive(Clone, Debug)]
pub struct WireDatagram {
    pub bytes: Bytes,
    pub recv_time_us: u64,
    /// Stamped by `WireTxHandle::try_send` when the datagram enters the
    /// wire queue (`util::time::now_us` epoch). The residence-cap shed
    /// measures queue dwell from THIS, not `recv_time_us`: anchoring the
    /// shed at input arrival silently counted every configured upstream
    /// hold (RIST ARQ `buffer_ms`, output-delay, hitless merger) against
    /// the egress cap — a RIST input with `buffer_ms ≥ 1000` pre-aged
    /// every datagram past the 1000 ms cap and the emitter shed 100 % of
    /// traffic (observed live 2026-06-06: UDP/RTP outputs emitted only
    /// keepalives while SRT/RIST outputs flowed). `recv_time_us` keeps
    /// the end-to-end input→wire latency stat. 0 = unstamped (direct
    /// channel pushes in tests): the shed check skips it.
    pub enqueue_us: u64,
    /// Caller-supplied target wallclock (CLOCK_MONOTONIC ns) for the
    /// `St2110Raster` anchor. Ignored under `Pcr` anchor. `None` is
    /// "emit ASAP" under either anchor.
    pub target_tx_time_ns: Option<u64>,
    /// Byte offset within `bytes` where the MPEG-TS payload starts.
    /// Set to 0 for raw-TS callers (UDP); set to 12 for RTP-wrapped
    /// callers so the `Pcr` anchor's PCR scan finds the `0x47` sync
    /// bytes at correct strides. Without this offset, RTP datagrams
    /// look like "between PCRs" forever and the wire pacer collapses
    /// to producer cadence (no PCR-anchored re-pacing). For non-`Pcr`
    /// anchors (`St2110Raster`) the field is ignored.
    pub ts_offset: usize,
}

impl WireDatagram {
    /// The MPEG-TS payload: `bytes` past any RTP header.
    fn ts(&self) -> &[u8] {
        &self.bytes[self.ts_offset.min(self.bytes.len())..]
    }

    /// When this datagram entered the wire queue, on the emitter's clock.
    /// `enqueue_us` is stamped on another clock, so only its age carries
    /// over; the age is read after `now_ns`, so a preemption between the
    /// two reads makes the arrival look earlier, never later. An unstamped
    /// datagram (tests) has just arrived.
    fn arrival_ns(&self, now_ns: u64) -> u64 {
        if self.enqueue_us == 0 {
            return now_ns;
        }
        let age_us = crate::util::time::now_us().saturating_sub(self.enqueue_us);
        now_ns.saturating_sub(age_us.saturating_mul(1_000))
    }
}

/// Internal: which release path the spawned thread will use.
#[derive(Clone, Copy, Debug)]
enum Releaser {
    /// Linux SO_TXTIME on a setsockopt-enabled UDP socket. Per-packet
    /// `sendmsg(SCM_TXTIME)` hands the kernel the target tx time; the
    /// thread does no userspace sleep.
    SoTxtime,
    /// `clock_nanosleep(TIMER_ABSTIME)` to the target, then blocking
    /// `send_to`. Universal fallback.
    ClockNanosleep,
}

/// The release-path tier as logged + reported via stats.
fn tier_label(releaser: Releaser, sched_fifo_granted: bool) -> &'static str {
    match (releaser, sched_fifo_granted) {
        (Releaser::SoTxtime, _) => "so_txtime",
        (Releaser::ClockNanosleep, true) => "clock_nanosleep_fifo",
        (Releaser::ClockNanosleep, false) => "clock_nanosleep",
    }
}

/// Spawn a dedicated wire-emission thread.
///
/// Returns the encoder-side `SyncSender`. `try_send` is non-blocking;
/// overflow is the caller's responsibility (count under
/// `stats.packets_dropped`).
///
/// `socket` must be a blocking `std::net::UdpSocket`. Callers converting
/// from `tokio::net::UdpSocket` should call `into_std()` then
/// `set_nonblocking(false)`.
///
/// At spawn time the function probes SO_TXTIME on `socket`. On success
/// the thread emits via `wire_emit_txtime::send_with_txtime`; on
/// failure it falls back to `clock_nanosleep` + blocking `send_to`. The
/// active tier is logged at info level and registered on
/// `stats.set_wire_pacing_tier`.
pub fn spawn_wire_emitter(
    id: String,
    socket: UdpSocket,
    dest: SocketAddr,
    anchor: AnchorSource,
    pacing: WirePacingClass,
    egress_pacing: EgressPacingMode,
    egress_buffer_ms: Option<u32>,
    // Epoch-locked egress. `Some` switches PCR anchoring from "first
    // datagram + preroll" to the analytic derivation in
    // `engine::epoch_lock`, aligning this output with other nodes
    // carrying the same stream. `None` (every ST 2110 caller, and any
    // output without `epoch_lock` configured) keeps the existing relative
    // anchoring unchanged. Only meaningful with `AnchorSource::Pcr` — the
    // raster anchor bypasses `derive_target` entirely.
    epoch_lock: Option<EpochLockParams>,
    stats: Arc<OutputStatsAccumulator>,
    cancel: CancellationToken,
) -> WireTxHandle {
    // Always use CLOCK_TAI for SO_TXTIME's clockid. The kernel etf
    // qdisc on Intel ice / igc drivers (and most others) only accepts
    // CLOCK_TAI; setsockopt with CLOCK_MONOTONIC silently degrades to
    // "kernel ignores the cmsg" — looks like the SO_TXTIME path is
    // active but in practice every datagram sends ASAP, giving the
    // same precision as no qdisc at all. ST 2110 raster has always
    // used CLOCK_TAI (PTP grandmaster reference); for PCR-anchored
    // we're switching to TAI too — `derive_target`'s math is purely
    // ns-relative so the absolute clock domain doesn't matter, and
    // `clock_nanosleep`/`clock_gettime` both accept CLOCK_TAI on
    // Linux ≥ 4.6. ST 2110 raster targets that arrive in TAI from
    // upstream `St2110_21Pacer` work unchanged.
    let clockid = crate::engine::wire_emit_txtime::CLOCK_TAI;

    // Split once here: the offset travels to `TargetState` on the hot
    // path, the label only to telemetry at startup.
    let epoch_offset_ns = epoch_lock.as_ref().map(|e| e.offset_ns);
    let epoch_group_label = epoch_lock.as_ref().and_then(|e| e.group_label.clone());
    let epoch_anchor = epoch_lock.as_ref().and_then(|e| e.anchor);
    let epoch_anchor_cell = epoch_lock.as_ref().and_then(|e| e.anchor_cell.clone());
    // Seed the live cell so a manager re-mint and a config-borne anchor
    // are the same mechanism rather than two competing ones.
    if let (Some(cell), Some(a)) = (epoch_anchor_cell.as_ref(), epoch_anchor) {
        cell.store(a);
    }

    // Releaser selection policy. **Default = clock_nanosleep**, *not* SO_TXTIME.
    //
    // Rationale (operator directive `feedback_no_etf_qdisc.md`): on every host
    // that doesn't ship with an ETF qdisc + PTP grandmaster + HW-PTP NIC —
    // i.e. essentially every production deployment today — the kernel
    // accepts `SO_TXTIME(setsockopt)` but silently emits each packet *as
    // soon as `sendmsg` is called* because there's no etf qdisc to honour
    // the `SCM_TXTIME` cmsg. The wire-emit thread then runs in a tight
    // producer-paced loop, propagating any burstiness from upstream
    // (media-pacer, encoder, broadcast subscriber lag) straight through to
    // the wire. Result: PCR_AC degrades to the source's burst envelope,
    // even though `OutputStats.wire_pacing_tier` reports `so_txtime` and
    // gives operators a false sense of broadcast-grade pacing.
    //
    // The `clock_nanosleep(CLOCK_TAI, TIMER_ABSTIME)` path actually paces in
    // userspace using the closed-loop observed inter-PCR rate. On modern
    // CPUs at SCHED_FIFO it consistently delivers ~50–500 µs p99 jitter,
    // which sits comfortably in the broadcast tier-2 envelope and is
    // sufficient for every real-world receiver short of T-STD-strict
    // contribution decoders.
    //
    // SO_TXTIME stays available as an opt-in for the small minority of hosts
    // that *do* have a properly-configured ETF qdisc (see
    // `packaging/setup-etf-qdisc.sh` and the boot-time systemd template
    // `packaging/bilbycast-etf-qdisc@.service`) **and** a PTP discipline
    // stack (`ptp4l` + `phc2sys`) running. Set `BILBYCAST_ENABLE_TXTIME=1` to
    // take that path on those hosts.
    //
    // It is opt-in rather than probed because the `setsockopt` probe
    // succeeding does NOT guarantee an ETF qdisc is configured on the output
    // NIC. Without ETF the kernel ignores the per-packet timestamp and sends
    // immediately, losing all PCR pacing — so the operator must set the qdisc
    // up first (`packaging/setup-etf-qdisc.sh`), then set this.
    // `BILBYCAST_FORCE_NANOSLEEP=1` forces the fallback for diagnostics.
    //
    // One name for one knob. `BILBYCAST_ENABLE_SO_TXTIME` was a second
    // spelling of this and has been removed; a host that still sets it is
    // told so at startup by `config::env_compat` rather than quietly
    // running on the default tier.
    let enable_so_txtime = std::env::var("BILBYCAST_ENABLE_TXTIME")
        .map(|v| v == "1")
        .unwrap_or(false);
    let force_nanosleep = std::env::var("BILBYCAST_FORCE_NANOSLEEP")
        .map(|v| v == "1")
        .unwrap_or(false);
    // ── Releaser + qdisc-class selection ─────────────────────────────────
    //
    // SO_TXTIME + the kernel etf qdisc are reserved for `EtfEligible` (ST 2110
    // uncompressed essence). There is no receiver re-timing buffer for raw
    // essence, so wire precision IS the clock and a late packet is useless —
    // etf's drop-if-late policy is correct there.
    //
    // Compressed MPEG-TS (`Lossless` — every codec, UDP/RTP/302M) is the exact
    // opposite and must NEVER touch etf. The receiver re-clocks from PCR + its
    // jitter buffer (and SRT/RIST TSBPD downstream), so a packet a few ms late
    // on the wire is fine, but a DROPPED packet is unrecoverable corruption (no
    // ARQ on bare UDP/RTP) that freezes video until the next IDR. Forcing
    // compressed onto etf measured 16k+ kernel late-drops and a 148 ms p99
    // PCR_AC on a contended box (the `ETF_LATE_FLOOR_NS` 15 ms band-aid did NOT
    // hold under real scheduling slop) — the diagnosed VLC freeze/stutter.
    // Compressed therefore always paces in userspace (`clock_nanosleep` on a
    // SCHED_FIFO thread, ~50–500 µs p99 — broadcast tier-2, ample for any
    // PCR-re-clocking receiver), with the closed-loop servo bounding latency.
    //
    // `TargetState::derive_target`'s ordering floor relies on this too: it
    // leaves the pacing anchor alone only because the clock_nanosleep
    // releaser never derives ahead of real time. Routing PCR-paced TS onto
    // SO_TXTIME must revisit that floor (edge#157).
    let etf_eligible = matches!(pacing, WirePacingClass::EtfEligible);
    let releaser = if !force_nanosleep
        && enable_so_txtime
        && etf_eligible
        && try_enable_so_txtime(&socket, clockid)
    {
        Releaser::SoTxtime
    } else {
        Releaser::ClockNanosleep
    };

    // Keep compressed (`Lossless`) datagrams OFF the etf traffic class.
    //
    // Only relevant when the operator opted into the SO_TXTIME/etf world
    // (`enable_so_txtime`) — i.e. an etf qdisc is installed for ST 2110 pacing.
    // Its mqprio priomap (`0 0 0 0 1 1 1 1 2 2 2 2 …`) routes skb-priority 0 —
    // the kernel default for every socket, and what a low/zero DSCP yields — to
    // TC0 = etf. A compressed datagram sent there on the clock_nanosleep path
    // carries no SCM_TXTIME, so its skb->tstamp is 0, which etf reads as "launch
    // time already passed" and DROPS. This is the identical trap the setup
    // script's PTP-bypass filter dodges by rewriting PTP to priority 4 (TC1,
    // fq_codel); pin Lossless to that same non-etf class so its plain sends are
    // queued, not dropped, regardless of the source's DSCP. The DSCP byte on the
    // wire is set separately via IP_TOS and is unaffected (downstream QoS marking
    // intact); only the local qdisc-class selection changes. Left untouched when
    // `enable_so_txtime` is false (no etf qdisc present — the DSCP-derived
    // priority is honoured exactly as before, zero change to the default deploy).
    if matches!(pacing, WirePacingClass::Lossless) && enable_so_txtime {
        let lossless_prio = std::env::var("BILBYCAST_LOSSLESS_SO_PRIORITY")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(4);
        match crate::engine::wire_emit_txtime::set_so_priority(&socket, lossless_prio) {
            Ok(()) => tracing::info!(
                "wire-emit '{}': compressed output pinned to SO_PRIORITY={} (non-etf class — userspace-paced, never late-dropped)",
                id,
                lossless_prio
            ),
            Err(e) => tracing::debug!(
                "wire-emit '{}': set_so_priority({}) failed: {} (no mqprio — ordinary qdisc, no etf trap)",
                id,
                lossless_prio,
                e
            ),
        }
    }

    let (tx_raw, rx_raw) = sync_channel::<WireDatagram>(WIRE_CHANNEL_CAP);
    let depth = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let tx = WireTxHandle {
        tx: tx_raw,
        depth: Arc::clone(&depth),
    };
    let rx = WireTxReceiver::new(rx_raw, Arc::clone(&depth));
    // Surface live queue depth on the output stats so the manager UI can
    // show the egress buffer occupancy (and catch a runaway early).
    stats.set_wire_emit_depth_handle(Arc::clone(&depth));
    let thread_id = id.clone();
    let stats_for_thread = stats.clone();
    // CPU pin index — round-robin across the operator-configured set so
    // multiple wire-emit threads on the same edge spread across the
    // dedicated cores instead of stacking onto one.
    let cpu_index = next_wire_emit_cpu_index();
    // Compressed (Lossless) egress pacing — per-output, manager-configurable
    // via `egress_pacing` (+ `egress_buffer_ms` cushion in servo mode):
    //
    //   forward (DEFAULT) → emit at input cadence, no re-pacing. The upstream
    //     already paced the stream and the receiver re-clocks from PCR;
    //     re-metering holds I-frame bursts → GOP-cadence latency swing →
    //     receiver underrun (the diagnosed "freezes every few seconds on a
    //     clean SRT feed", 2026-06-05).
    //   pcr → open-loop PCR-delta. Emits at PCR-implied wall instants, but has
    //     NO term comparing the internal wire-queue fill or the wallclock
    //     drain rate, so any sub-% source-rate-vs-CLOCK_TAI offset, `ffmpeg
    //     -re` overrun, SRT jitter-buffer dump, file-loop PCR-handoff drift,
    //     or encoder burst would integrate into this thread's input channel —
    //     a MEASURED output-latency runaway to 1–2 s+ on BOTH file
    //     (media_player) and live (SRT) inputs (2026-06-04) → receiver T-STD
    //     over/underflow → pixelation + pausing on consumer players (VLC).
    //     The (always-on) residence cap is the runaway bound here.
    //   servo → leaky-bucket release trimmed ±authority by the buffer-fill
    //     error, holding residence near `setpoint_ms` — a steady source
    //     offset is absorbed as a steady, tiny rate trim with NO accumulation
    //     and NO loss. With `egress_buffer_ms` UNSET `seed_cushion=false`:
    //     cold-start emits ASAP and there is no hold-release gap — only the
    //     gentle rate trim. Setting `egress_buffer_ms` additionally seeds a
    //     jitter-absorption cushion for genuinely bursty INGRESS, at the cost
    //     of that latency.
    //
    // ST 2110 / MXL (`EtfEligible`, `St2110Raster` anchor) keep strict
    // isochronous raster + SO_TXTIME pacing — that IS their clock — and NEVER
    // take any of these models, by construction (this gate is Lossless-only
    // and the raster anchor bypasses `derive_target` entirely).
    let dejitter = if matches!(pacing, WirePacingClass::Lossless) {
        DejitterConfig::lossless(egress_pacing, egress_buffer_ms)
    } else {
        DejitterConfig::disabled()
    };
    // Same partition as `dejitter` above, and for the same underlying
    // reason: `Lossless` is compressed MPEG-TS, `EtfEligible` is ST 2110
    // essence. See `EmitterCfg::carries_ts`.
    let carries_ts = matches!(pacing, WirePacingClass::Lossless);
    std::thread::Builder::new()
        .name(format!("wire-emit-{}", id))
        .spawn(move || {
            let who = format!("wire-emit '{}'", thread_id);
            let sched_fifo = crate::util::runtime_diag::apply_sched_fifo(&who, 50);
            let pinned_to = crate::util::runtime_diag::apply_cpu_pinning(&who, cpu_index);
            stats_for_thread.set_wire_pacing_tier(tier_label(releaser, sched_fifo));
            stats_for_thread.set_wire_pacing_pinned_cpu(pinned_to);
            if let Some(off_ns) = epoch_offset_ns {
                // Registering the offset is what makes `epoch_lock`
                // appear in telemetry at all, so do it before the first
                // datagram rather than lazily on first anchor — an
                // output that never receives a PCR should still be
                // visibly *configured* for epoch lock.
                stats_for_thread.set_epoch_lock(off_ns / 1_000, epoch_group_label.as_deref());
            }
            tracing::info!(
                "wire-emit '{}': starting (anchor={:?}, tier={}, sched_fifo={}, pinned_cpu={:?})",
                thread_id,
                anchor,
                tier_label(releaser, sched_fifo),
                sched_fifo,
                pinned_to,
            );
            run_emitter(thread_id, socket, dest, EmitterCfg { anchor, releaser, dejitter, epoch_offset_ns, epoch_anchor, epoch_anchor_cell, stats: stats_for_thread, carries_ts, cancel, rx });
        })
        .expect("wire-emit thread spawn");
    tx
}

/// Round-robin next CPU from `BILBYCAST_WIRE_EMIT_CPUS`. Returns `None`
/// when the env var is unset or empty, which leaves the wire-emit
/// thread on the kernel's default placement.
fn next_wire_emit_cpu_index() -> Option<usize> {
    use std::sync::OnceLock;
    use std::sync::atomic::AtomicUsize;
    static SET: OnceLock<Vec<usize>> = OnceLock::new();
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let set =
        SET.get_or_init(|| crate::util::runtime_diag::parse_cpu_set_env("BILBYCAST_WIRE_EMIT_CPUS"));
    if set.is_empty() {
        return None;
    }
    let i = COUNTER.fetch_add(1, Ordering::Relaxed) % set.len();
    Some(set[i])
}

/// Best-effort SO_TXTIME enablement. Returns `true` only when the
/// setsockopt actually succeeded — matches the existing
/// `wire_emit_txtime::probe()` semantics but operates on the
/// already-opened output socket.
///
/// Logs the EXACT errno on failure. The kernel ≥ 6.x in mainline (and
/// every recent Ubuntu kernel that backports the same patch) rejects
/// `SO_TXTIME` with non-`CLOCK_MONOTONIC` clockids unless the calling
/// process has `CAP_NET_ADMIN` — `setsockopt` returns `EPERM` and the
/// emitter silently falls back to the `clock_nanosleep` tier. Without
/// this log line the only externally-visible symptom is the tier
/// label on `OutputStats.wire_pacing_tier`; with it, the operator
/// sees the cause and the remediation (grant the cap via systemd
/// `AmbientCapabilities=CAP_NET_ADMIN`, `setcap cap_net_admin+ep`, or
/// run as root) the moment the edge starts.
fn try_enable_so_txtime(socket: &UdpSocket, clockid: i32) -> bool {
    match crate::engine::wire_emit_txtime::enable_so_txtime(socket, clockid) {
        Ok(()) => {
            // The ETF qdisc lives on one mqprio traffic class (TC0 under the
            // standard `0 0 0 0 1 1 1 1 …` prio_tc_map). A DSCP marking on the
            // output socket derives a non-zero sk_priority that routes the
            // packet OFF that class, so SO_TXTIME is silently ignored and the
            // wire runs unpaced. Pin the priority back onto the ETF class so
            // SO_TXTIME actually takes effect. Default 0 (TC0 under the
            // standard map); override via BILBYCAST_ETF_SO_PRIORITY for
            // non-default qdisc layouts.
            let etf_prio = std::env::var("BILBYCAST_ETF_SO_PRIORITY")
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);
            match crate::engine::wire_emit_txtime::set_so_priority(socket, etf_prio) {
                Ok(()) => tracing::info!(
                    "wire-emit: SO_PRIORITY set to {} so SO_TXTIME packets land on the ETF traffic class (overrides DSCP-derived priority)",
                    etf_prio
                ),
                Err(e) => tracing::warn!(
                    "wire-emit: failed to set SO_PRIORITY={} ({}); a DSCP marking may route packets off the ETF class and silently disable SO_TXTIME pacing",
                    etf_prio, e
                ),
            }
            true
        }
        Err(e) => {
            // Distinguish "no permission" from "kernel doesn't know
            // this clockid / option" — both surface as setsockopt
            // failures but call for different operator action.
            let hint = match e.raw_os_error() {
                Some(libc::EPERM) => {
                    " (kernel requires CAP_NET_ADMIN for non-CLOCK_MONOTONIC SO_TXTIME on this kernel; \
                     grant via systemd `AmbientCapabilities=CAP_NET_ADMIN` or `setcap cap_net_admin+ep <binary>`)"
                }
                Some(libc::EINVAL) => {
                    " (unknown clockid or invalid flags — check kernel ≥ 4.19 and iproute2)"
                }
                Some(libc::ENOPROTOOPT) => " (kernel built without SO_TXTIME — needs CONFIG_NET_SCH_ETF=y/m)",
                _ => "",
            };
            tracing::warn!(
                "wire-emit: SO_TXTIME(clockid={}) setsockopt failed: {}{} — falling back to clock_nanosleep tier",
                clockid,
                e,
                hint
            );
            false
        }
    }
}

// ── Target derivation state ─────────────────────────────────────────────

/// One datagram as the pacer sees it.
#[derive(Clone, Copy, Debug)]
struct Paced {
    /// When it entered the wire queue, on the emitter's clock.
    arrival_ns: u64,
    bytes: usize,
    /// The PCRs it carries on the anchor PID.
    pcr: Option<PcrSpan>,
    /// For one that carries none: the next PCR behind it, when that has
    /// already arrived.
    next_pcr: Option<QueuedPcr>,
}

/// PCR-anchored target derivation state. Closed-loop on observed
/// inter-PCR rate; no declared/configured rate parameter.
#[derive(Default)]
struct TargetState {
    /// PID of the first PCR-bearing packet observed. Locks subsequent PCR
    /// extraction to this single PID — critical for MPTS streams where
    /// every program has its own independent 27 MHz clock and naive
    /// "first PCR in datagram" returns values from unrelated clocks. See
    /// `engine::ts_parse::first_pcr_in_ts_buffer_pid` for the rationale.
    /// `None` until the first PCR is seen on this stream.
    anchor_pid: Option<u16>,
    /// Most recent PCR sample (27 MHz ticks): the anchor datagram's last.
    /// `None` until first PCR.
    pcr_anchor: Option<u64>,
    /// Wallclock instant `pcr_anchor` stands for (CLOCK_TAI ns). The anchor
    /// datagram emits at its *first* PCR's instant, so this is later than
    /// that by the PCR time the datagram spans, if it carries several. Set
    /// to `now + PREROLL_NS` on the first datagram regardless of PCR
    /// presence.
    wall_anchor_ns: u64,
    /// Bytes accumulated past `wall_anchor` by datagrams since the most
    /// recent re-anchor. Reset to 0 when we re-anchor on a PCR.
    bytes_since_anchor: u64,
    /// EMA of inter-PCR observed bitrate (telemetry only).
    observed_rate_bps: u64,
    /// Byte count of the most recently completed PCR interval. Used for
    /// between-PCR linear interpolation while the PCR that closes the
    /// current interval has not arrived: `target = wall_anchor +
    /// (bytes_since_anchor / prev_interval_bytes) × prev_interval_ns`.
    /// Per-interval local — tracks VBR instantly without EMA lag.
    prev_interval_bytes: u64,
    /// Duration (ns) of the most recently completed PCR interval.
    prev_interval_ns: u64,
    /// Duration (ns) of the one before it.
    interval_before_ns: u64,
    /// Set after the very first datagram so we don't preroll again.
    initialised: bool,
    /// When the emitter reached the last datagram with a PCR on
    /// `anchor_pid`, and when that datagram had arrived. See
    /// [`Self::track_pcr_pid`]. Set whenever `anchor_pid` is.
    last_pcr_seen_ns: u64,
    last_pcr_arrival_ns: u64,
    /// The shortest time any PCR since the last seam or cold start had been
    /// in the queue at its instant: cushion no arrival has needed. See
    /// [`Self::seam_ns`].
    spare_ns: u64,
    /// Last `tx-time` value returned by `derive_target` — the reference
    /// for its ordering floor, which guarantees the kernel ETF qdisc
    /// never sees a tx-time that goes backwards. Without it, an input
    /// switch (PCR discontinuity → wall_anchor reset to "now") would hand
    /// the kernel a packet with `target = now` while the qdisc still holds
    /// residue from before the switch with `target = now + small_delta`.
    /// ETF sorts by target time and releases earliest-first, so the new
    /// packet would jump ahead of legitimately-queued residue, breaking
    /// HEVC reference-frame integrity at the receiver. Flooring the return
    /// at `last_returned_ns + EPSILON` emulates the strict-FIFO behaviour
    /// of the clock_nanosleep tier on the SO_TXTIME path.
    ///
    /// The floor lifts the returned instant only. It never moves
    /// `wall_anchor_ns` — see [`Self::derive_target`] for why that is
    /// safe and what moving it cost (edge#157).
    last_returned_ns: u64,
    /// Times the late-rebase moved `wall_anchor_ns` to a late PCR's arrival,
    /// moving the pacing timeline later for good. Diagnostic, cumulative;
    /// reported on the emitter's 5 s diag log line as `rebase=` and nowhere
    /// else.
    late_rebases: u64,
    /// Times the future-lookahead ceiling cut a target to `now + lookahead`,
    /// and `wall_anchor_ns` by as much where the target was a PCR's or timed
    /// to one. Diagnostic, cumulative; `ceil=` on the diag line.
    /// Together with `late_rebases`, a discontinuity, a re-lock after
    /// 200 ms without a PCR ([`Self::track_pcr_pid`]) and the residence-cap
    /// shed (`egress_shed`), these are the only things that move the
    /// anchor off the PCR timeline.
    ceiling_clamps: u64,
    /// Times the ordering floor lifted a returned target. Diagnostic,
    /// cumulative; `floor=` on the diag line. It moves nothing. Where the
    /// queue holds no cushion, a VBR or ±1-datagram stream engages it on
    /// about every other PCR, so a large value here is not an anomaly.
    order_floors: u64,
    /// Epoch-locked egress offset in ns, when the operator enabled it on
    /// this output. `None` = classic relative anchoring, byte-for-byte
    /// unchanged.
    ///
    /// When set, PCR-bearing datagrams anchor *analytically*: the target
    /// is derived from the PCR value itself rather than from a local
    /// first-datagram preroll, so nodes carrying the same stream align
    /// without talking to each other. See [`crate::engine::epoch_lock`].
    epoch_offset_ns: Option<u64>,
    /// Most recent shortfall (ns) between the analytic epoch target and
    /// `now` — how far this node is from being able to honour the
    /// configured offset. Zero while the target is still in the future.
    ///
    /// Only meaningful under `epoch_offset_ns`. Surfaced as telemetry so
    /// an operator can tell "my offset budget is too tight for this
    /// node's path" apart from "the group is misaligned".
    epoch_deficit_ns: u64,
    /// Whether the analytic anchor has been applied at least once.
    /// Distinguishes "epoch lock configured but no PCR seen yet" (still
    /// pacing off the cold-start preroll) from "epoch lock live".
    epoch_engaged: bool,
    /// Cached CLOCK_TAI − CLOCK_REALTIME skew in ns.
    ///
    /// Sampled by reading both clocks back-to-back, never by differencing
    /// the caller's `now_ns` against a fresh realtime read — `now_ns` is
    /// reused across a whole batch, and its staleness would otherwise be
    /// mistaken for skew and shifted into every target.
    ///
    /// Only changes at a leap second, so it is refreshed on a slow timer
    /// rather than per datagram.
    epoch_tai_skew_ns: i64,
    /// `now_ns` after which [`Self::epoch_tai_skew_ns`] is re-sampled.
    /// Zero forces a sample on first use.
    epoch_skew_refresh_at_ns: u64,
    /// Group-shared source-PCR → wall-instant anchor, when the manager has
    /// minted one for this output's alignment group.
    ///
    /// `Some` selects the **anchored** derivation, which is a pure
    /// function of `(pcr, anchor)` and reads no local clock — that is what
    /// makes independent nodes agree. `None` falls back to the closed-form
    /// UNIX-epoch inversion, which is correct only when the stream's
    /// originator is itself epoch-locked.
    epoch_anchor: Option<crate::engine::epoch_lock::SourceAnchor>,
    /// Live cell the manager re-mints into. Polled once per PCR-bearing
    /// datagram (~25-50/s), never per datagram.
    epoch_anchor_cell: Option<std::sync::Arc<crate::engine::epoch_lock::EpochAnchorCell>>,
    /// Anchor to adopt once the source PCR reaches its `effective_from_pcr`
    /// trigger. Staged rather than applied on arrival so every member
    /// switches on the same *packet*.
    epoch_pending_anchor: Option<crate::engine::epoch_lock::SourceAnchor>,
    /// Consecutive implausible / plausible anchor derivations, for the
    /// disengage hysteresis. See [`TargetState::epoch_plausible`].
    epoch_implausible_run: u32,
    epoch_plausible_run: u32,
    /// True while the plausibility gate has taken this output *off* the
    /// analytic anchor and back onto classic relative pacing.
    ///
    /// Deliberately re-enterable rather than a latch: a one-off clock step
    /// or a burst of foreign PCR must not take the output off the group
    /// timeline for the life of the flow.
    epoch_disengaged: bool,
    /// Times the analytic target was truncated by the future-lookahead
    /// ceiling. Non-zero means the emitter could not hold the datagram as
    /// long as the group timeline asked, so this node ran early.
    epoch_clamped: u64,
    /// Times the gate rejected a derivation as implausible.
    epoch_implausible: u64,
    /// Set for the duration of one `derive_target` call when the analytic
    /// anchor produced this datagram's target, so the outer monotonic
    /// guard knows to accept it verbatim instead of flooring it against a
    /// stale local value. Reset at the top of every call.
    epoch_anchor_applied: bool,
}

/// How often to re-sample the TAI−realtime skew. The value only moves at
/// a leap second, so this is about eventually noticing one, not about
/// tracking anything. Cheap either way — two vDSO reads.
const EPOCH_SKEW_REFRESH_NS: u64 = 10_000_000_000;

/// Epoch-locked egress parameters for one output.
///
/// Resolved from `EpochLockConfig` at output spawn and handed to the wire
/// thread. Kept separate from `DejitterConfig` because the two answer
/// different questions: the dejitter config decides *how smoothly* to
/// release, this decides *at what absolute instant*.
#[derive(Debug, Clone)]
pub struct EpochLockParams {
    /// Operator's egress offset, pre-converted to ns so the hot path
    /// never divides.
    pub offset_ns: u64,
    /// Operator's group label, telemetry only.
    pub group_label: Option<String>,
    /// Group-shared source-PCR → wall anchor, when one has been minted.
    /// `None` leaves the emitter on the closed-form UNIX-epoch inversion,
    /// which only aligns nodes when the source itself is epoch-locked.
    pub anchor: Option<crate::engine::epoch_lock::SourceAnchor>,
    /// Live cell the manager re-mints into, so a refreshed anchor reaches
    /// a running emitter without restarting the output — a restart would
    /// drop the accumulated dwell and glitch the feed.
    pub anchor_cell: Option<std::sync::Arc<crate::engine::epoch_lock::EpochAnchorCell>>,
}

/// Slack either side of the expected target before a derivation is judged
/// implausible, on top of the configured offset.
///
/// Sized off the offset rather than fixed: the whole point is to catch a
/// PCR that has no relationship to the group's timeline (a foreign or
/// free-running source, a mis-latched MPTS program, a stale anchor), and
/// those miss by seconds to hours, not by milliseconds. A fixed 30 s
/// window — as the first cut used — is 30-60x the dwell budget, so every
/// discontinuity between half a second and half a minute sails through and
/// silently un-aligns the node.
const EPOCH_PLAUSIBILITY_SLACK_NS: u64 = 2_000_000_000;

/// Consecutive implausible derivations before the gate disengages.
/// More than one so a single corrupt PCR cannot drop the output off the
/// group timeline.
const EPOCH_DISENGAGE_AFTER: u32 = 3;

/// Consecutive plausible derivations before the gate re-engages. Wider
/// than the disengage threshold so the output cannot flap between the two
/// pacing models at the boundary — flapping would move the two nodes apart
/// at exactly the moment an operator is trying to diagnose them.
const EPOCH_REENGAGE_AFTER: u32 = 16;

/// Minimum gap (ns) between consecutive `derive_target` returns when
/// the natural computation would have produced a non-monotonic step.
/// 1 µs is well below the wire-time of any real datagram (a 1316-byte
/// datagram at 1 Gbps takes ~10 µs; at 10 Mbps takes ~1 ms).
///
/// The floor this sets is not rare. On the clock_nanosleep tier it
/// engages whenever the emitter reaches a PCR-bearing datagram after that
/// PCR's instant — where the queue holds no cushion, on a VBR or
/// ±1-datagram stream about every other PCR, because the tail of an interval
/// fuller than the one before it is capped at the next PCR's instant and
/// batched at the emitter's wake. It lifts
/// the returned instant only and never moves the pacing anchor, so it
/// changes no emission instant there.
const MONOTONIC_TARGET_EPSILON_NS: u64 = 1_000;

impl TargetState {
    /// Analytic epoch-locked anchor for a PCR-bearing datagram, or `None`
    /// when epoch lock is not enabled on this output.
    ///
    /// This is the whole of the cross-node alignment mechanism: rather
    /// than advancing a locally-seeded anchor by the observed PCR delta,
    /// we invert the PCR straight back to the wall instant that generated
    /// it and add the operator's offset. Two nodes handed the same PCR
    /// compute the same answer, so their egress lines up without either
    /// knowing the other exists.
    ///
    /// Returns the target on the emitter's CLOCK_TAI timeline, already
    /// floored at `now_ns`. A target that *wanted* to be in the past means
    /// this node cannot meet the configured offset; the shortfall is
    /// recorded in `epoch_deficit_ns` rather than silently absorbed, since
    /// it is the difference between "the group is misaligned" and "this
    /// node's budget is too tight" — two problems with different fixes.
    /// Is a derived target close enough to `now` to be believable?
    ///
    /// A target should land within roughly `[now, now + offset]`. Anything
    /// far outside that means the PCR being inverted is not on the group's
    /// timeline at all — a `passthrough_clock` stream behind a
    /// non-epoch-locked encoder, a mis-latched MPTS program, a stale
    /// anchor generation, or plain corruption. Those miss by seconds or
    /// hours, so a generous slack still catches them while never firing on
    /// ordinary jitter.
    #[inline]
    fn epoch_plausible(&self, target: i128, now_ns: u64, offset_ns: u64) -> bool {
        let window = offset_ns.saturating_add(EPOCH_PLAUSIBILITY_SLACK_NS) as i128;
        (target - now_ns as i128).abs() <= window
    }

    /// Analytic epoch anchor for a PCR-bearing datagram.
    ///
    /// `#[inline(never)]`: this is ~120 instructions and `derive_target_raw`
    /// is called from two sites, so letting it inline doubled the hottest
    /// per-datagram function's code footprint (measured 1440 -> 2695 bytes)
    /// — paid in I-cache by every output on the host, including the ST 2110
    /// ones that can never reach this code. It runs once per PCR-bearing
    /// datagram (~25-50/s), so the call is free at this rate.
    #[inline(never)]
    fn epoch_anchor_ns(&mut self, pcr: u64, now_ns: u64) -> Option<u64> {
        let offset_ns = self.epoch_offset_ns?;

        // Pick up a re-mint. Staged rather than applied on sight so the
        // switch happens on a content coordinate; see below.
        if let Some(published) = self.epoch_anchor_cell.as_ref().and_then(|c| c.load()) {
            let live_gen = self
                .epoch_anchor
                .map(|a| a.generation)
                .unwrap_or(crate::engine::epoch_lock::DISARM_GENERATION);
            if published.generation == crate::engine::epoch_lock::DISARM_GENERATION {
                // The group withdrew. Drop back to the closed form (still
                // covered by the plausibility gate) and let
                // `report_epoch_deficit` resume publishing mint
                // observations, which is what lets the manager re-mint.
                // Idempotent: once cleared, live_gen is itself DISARM and
                // this stops firing.
                self.epoch_anchor = None;
                self.epoch_pending_anchor = None;
            } else {
                let staged_gen = self.epoch_pending_anchor.map(|a| a.generation);
                if published.generation != live_gen && staged_gen != Some(published.generation) {
                    if published.effective_from_pcr.is_some() {
                        self.epoch_pending_anchor = Some(published);
                    } else {
                        self.epoch_anchor = Some(published);
                    }
                }
            }
        }

        // Adopt a staged anchor once the source timeline reaches its
        // trigger, so every member switches on the same packet.
        if let Some(pending) = self.epoch_pending_anchor
            && pending.is_effective_for(pcr) {
                self.epoch_anchor = Some(pending);
                self.epoch_pending_anchor = None;
            }

        let target = match self.epoch_anchor.as_ref() {
            // Group-shared anchor: a pure function of (pcr, anchor). No
            // local clock reading enters the result, which is precisely
            // why two nodes agree.
            Some(anchor) => crate::engine::epoch_lock::target_tai_ns_anchored(
                pcr,
                self.epoch_tai_skew_ns,
                offset_ns,
                anchor,
            ),
            // No anchor: fall back to the closed-form UNIX-epoch
            // inversion. Correct only for a source that is itself
            // epoch-locked; the plausibility gate below is what stops a
            // free-running source from being paced off a garbage instant.
            None => crate::engine::epoch_lock::target_tai_ns(
                pcr,
                now_ns,
                self.epoch_tai_skew_ns,
                offset_ns,
            ),
        };

        if self.epoch_plausible(target, now_ns, offset_ns) {
            self.epoch_implausible_run = 0;
            self.epoch_plausible_run = self.epoch_plausible_run.saturating_add(1);
            if self.epoch_disengaged && self.epoch_plausible_run >= EPOCH_REENGAGE_AFTER {
                self.epoch_disengaged = false;
            }
        } else {
            self.epoch_plausible_run = 0;
            self.epoch_implausible_run = self.epoch_implausible_run.saturating_add(1);
            self.epoch_implausible = self.epoch_implausible.saturating_add(1);
            if self.epoch_implausible_run >= EPOCH_DISENGAGE_AFTER {
                self.epoch_disengaged = true;
            }
        }

        // Disengaged: hand the datagram back to classic relative pacing
        // rather than to a target we do not believe. Reported, never
        // silent — an operator must be able to tell "aligned" from
        // "quietly pacing itself".
        if self.epoch_disengaged {
            self.epoch_engaged = false;
            return None;
        }

        self.epoch_engaged = true;
        if target <= now_ns as i128 {
            self.epoch_deficit_ns = (now_ns as i128 - target).unsigned_abs() as u64;
            Some(now_ns)
        } else {
            self.epoch_deficit_ns = 0;
            Some(target as u64)
        }
    }

    /// Follow the PCR PID. Call on every datagram, before deriving its
    /// target, whichever path took it off the queue.
    ///
    /// Locks onto the first PCR-bearing PID the stream shows, so the scan
    /// filters to it from there on. PCRs from other programs in an MPTS are
    /// ignored: each program has its own 27 MHz clock, and mixing them
    /// produces wild apparent discontinuities that collapse the closed-loop
    /// pacer. PCR_AC for the anchored program tracks the same as an SPTS
    /// would.
    ///
    /// Lets go of a PID that has carried no PCR for `PCR_ANCHOR_STALE_NS`,
    /// so the next PCR-bearing datagram re-locks: the active input likely
    /// switched to a stream with another PCR PID, and staying pinned to the
    /// old one would run every later input unpaced. Both the time between
    /// the arrivals and the time between the emitter reaching them must say
    /// so. The first alone is an arrival stall the queue rode out, the
    /// second alone an emitter that was held up; letting go for either
    /// re-prerolls a stream that never lost its PCR, 50 ms later each time.
    ///
    /// Returns the PID let go of, if it did.
    fn track_pcr_pid(&mut self, now_ns: u64, arrival_ns: u64, pcr: Option<PcrSpan>) -> Option<u16> {
        if let Some(span) = pcr {
            self.anchor_pid = Some(span.pid);
            self.last_pcr_seen_ns = now_ns;
            self.last_pcr_arrival_ns = arrival_ns;
            return None;
        }
        let pid = self.anchor_pid?;
        if now_ns.saturating_sub(self.last_pcr_seen_ns) <= PCR_ANCHOR_STALE_NS
            || arrival_ns.saturating_sub(self.last_pcr_arrival_ns) <= PCR_ANCHOR_STALE_NS
        {
            return None;
        }
        self.anchor_pid = None;
        self.pcr_anchor = None;
        self.initialised = false;
        Some(pid)
    }

    /// Anchor on a datagram that leaves at `target_ns`, the instant of its
    /// first PCR. What follows it is timed from its last: a datagram can
    /// carry two or three PCRs, 20-40 ms of PCR time, and timing the next
    /// interval from the first made it look that much longer than it is.
    ///
    /// Returns whether the time base changes inside the datagram. The new
    /// one then starts at `target_ns` too, and the caller may know better.
    fn anchor_on(&mut self, span: PcrSpan, target_ns: u64) -> bool {
        let spanned_27 = crate::engine::ts_parse::pcr_diff_27mhz(span.last, span.first);
        let one_time_base = (0..=PCR_DISCONTINUITY_27MHZ).contains(&spanned_27);
        let spanned_ns = if one_time_base { spanned_27 as u64 * 1000 / 27 } else { 0 };
        self.pcr_anchor = Some(span.last);
        self.wall_anchor_ns = target_ns.saturating_add(spanned_ns);
        self.bytes_since_anchor = 0;
        !one_time_base
    }

    /// A PCR closed an interval of `interval_ns`. Kept for between-PCR
    /// linear interpolation and for [`Self::seam_ns`].
    fn close_interval(&mut self, interval_ns: u64) {
        self.interval_before_ns = self.prev_interval_ns;
        self.prev_interval_bytes = self.bytes_since_anchor;
        self.prev_interval_ns = interval_ns;
    }

    /// Where a new time base starts: `old_ns` is the instant of the old
    /// one's last PCR, `arrival_ns` when the new one's first PCR arrived.
    ///
    /// One PCR interval on from the old one, which keeps the output's
    /// latency across the seam: a cushion the late-rebase built up is still
    /// there for the next stall, and nothing leaves in a burst. When the
    /// emitter got there plays no part, as for any other PCR. The length of
    /// this interval is not known; the shorter of the last two stands in,
    /// since one long one at the end of a file that loops would add its
    /// excess at every loop. Except that:
    ///
    /// - The new base gets the preroll's cushion at least. A seam the queue
    ///   ran dry before would otherwise leave none for good, and pacing with
    ///   none sends each coded frame as it comes.
    /// - Of the latency no PCR has used since the last seam, over the
    ///   preroll's, 50 ms is given back, or a quarter where that is more.
    ///   That takes out what a loop that starts early adds (edge#209): the
    ///   unused part settles at four times the lead, or under 100 ms for a
    ///   lead of less than 50. All of it at once would leave in one burst,
    ///   and the next stall may still need it. A lead of about 200 ms or
    ///   more still climbs to the residence cap.
    fn seam_ns(&mut self, old_ns: u64, arrival_ns: u64) -> u64 {
        let interval_ns = match self.interval_before_ns {
            0 => self.prev_interval_ns,
            before => self.prev_interval_ns.min(before),
        };
        let unused = self.spare_ns.saturating_sub(PREROLL_NS);
        let start = old_ns
            .saturating_add(interval_ns)
            .saturating_sub(unused.min(PREROLL_NS.max(unused / 4)))
            .max(arrival_ns.saturating_add(PREROLL_NS));
        self.spare_ns = start - arrival_ns;
        start
    }
    /// How far into its PCR interval, in ns past `wall_anchor_ns`, the
    /// datagram just added to `bytes_since_anchor` belongs, given the PCR
    /// that closes the interval. `None` across a discontinuity, where that
    /// PCR says nothing about this interval's length.
    fn interval_offset_ns(&self, next: QueuedPcr) -> Option<u64> {
        let delta_27 = crate::engine::ts_parse::pcr_diff_27mhz(next.pcr_27mhz, self.pcr_anchor?);
        if !(0..=PCR_DISCONTINUITY_27MHZ).contains(&delta_27) {
            return None;
        }
        let interval_ns = delta_27 as u64 * 1000 / 27;
        let interval_bytes = self.bytes_since_anchor.saturating_add(next.bytes);
        self.bytes_since_anchor.saturating_mul(interval_ns).checked_div(interval_bytes)
    }

    /// Compute the target wall instant (CLOCK_TAI ns, see
    /// [`monotonic_now_ns`]) at which the just-handed datagram should hit
    /// the wire. Mutates internal anchors so the next call sees consistent
    /// state.
    ///
    /// The return is guaranteed monotonically non-decreasing across
    /// calls (with a `MONOTONIC_TARGET_EPSILON_NS` minimum step) — see
    /// `last_returned_ns` for why. This **ordering floor** applies to the
    /// returned instant only. It never moves `wall_anchor_ns`, which stays
    /// the PCR-implied instant of the latest anchor PCR; the anchor is
    /// re-seated only by a cold start, a PCR re-anchor, a discontinuity,
    /// the late-rebase, the future-lookahead ceiling below and the
    /// residence-cap shed in `run_emitter`.
    ///
    /// Leaving the anchor alone rests on how the `clock_nanosleep`
    /// releaser drives this function: it derives a datagram only after
    /// sleeping to the previous target, and batches one only when its
    /// target is not in the future, so `now_ns >= last_returned_ns` at
    /// every call. The floor therefore fires only on a target that is
    /// already in the past, and what it returns (at most `now_ns + ε`)
    /// leaves at the same instant the raw target would have; the datagrams
    /// after it return to the PCR timeline. This function used to advance
    /// `wall_anchor_ns` to the floor as well, which folded every late wake
    /// into the anchor for good — on a VBR stream ~1 ms/s of egress
    /// latency until the residence cap shed (edge#157).
    ///
    /// The argument does not hold on the SO_TXTIME releaser, which derives
    /// at producer rate ahead of real time: there a floored run returns
    /// `last_returned + N·ε` and the ETF qdisc releases it as one burst,
    /// as long as the raw targets sit behind `last_returned`. No PCR-paced
    /// TS reaches that releaser today — `Lossless` is never etf-eligible,
    /// and the ST 2110-30/-31/-40 outputs that can use it carry no real
    /// PCR, so the floor fires for them only on a false-positive PCR match
    /// in their payload. Routing real PCR onto SO_TXTIME must revisit this
    /// floor.
    fn derive_target(&mut self, now_ns: u64, d: Paced) -> u64 {
        self.epoch_anchor_applied = false;
        let raw = self.derive_target_raw(now_ns, d);
        // An analytic epoch target is authoritative: it is the same value
        // on every member, and `epoch_anchor_ns` has already floored it at
        // `now_ns`, so it can never ask the emitter to send in the past.
        // Running it through the backwards guard would replace it with
        // `last_returned + 1 us` — a stale *local* value — which is the one
        // thing that must not happen to a target whose whole purpose is to
        // be node-independent. The classic branches below reset
        // `last_returned_ns` for exactly this reason (see the discontinuity
        // and late-rebase resets); the epoch branch returns early and
        // cannot, so it is handled here instead.
        let guarded = if self.epoch_anchor_applied {
            self.last_returned_ns = raw;
            raw
        } else if raw < self.last_returned_ns {
            // Strict backwards step — kernel ETF would reorder. Floor the
            // RETURNED instant at last_returned + epsilon and leave
            // `wall_anchor_ns` on the PCR timeline. On the clock_nanosleep
            // tier this only fires for a target already in the past, so
            // the floor moves no emission; carrying it into the anchor
            // turned every late wake into permanent latency (edge#157).
            self.order_floors = self.order_floors.saturating_add(1);
            self.last_returned_ns.saturating_add(MONOTONIC_TARGET_EPSILON_NS)
        } else {
            // raw is monotonic with the previous return (equal is fine —
            // multiple cold-start preroll datagrams legitimately target
            // the same wall_anchor and queue FIFO at the kernel).
            raw
        };
        // Cap `wall_anchor` at `now + MAX_FUTURE_LOOKAHEAD_NS`. The closed-
        // loop pacer drifts `wall_anchor` ahead of wallclock during catch-
        // up bursts (initial SRT jitter-buffer dump, input-switch backlog
        // drain, encoder-bursts faster than declared rate). Once the
        // anchor races past wallclock by more than `MAX_FUTURE_LOOKAHEAD`,
        // the natural-paced math (`wall + bytes/observed_rate`) keeps
        // pushing subsequent targets further into the future, the wire-
        // emit mpsc fills (1024 cap), and the producer's try_send
        // collapses into drop-on-full at single-digit packet rates —
        // exactly the documented `wire pacer collapses to ~0.5 Mbps after
        // 4-5 input switches` regression. Snapping back to `now + MAX`
        // when the lookahead is exceeded breaks the spiral. Reset
        // `wall_anchor` and `last_returned_ns` to the cap so subsequent
        // natural-paced calls compute from the bounded baseline rather
        // than re-clamping each packet.
        //
        // **Epoch lock widens this ceiling, and only for itself.** The
        // spiral above is a property of the *closed-loop* pacer: each
        // target is built from the previous anchor, so an over-estimate
        // compounds. The analytic anchor is recomputed from the PCR on
        // every PCR-bearing datagram and never reads the previous anchor,
        // so it cannot integrate and cannot spiral. Leaving the ceiling at
        // a flat 200 ms instead silently truncates every offset above it —
        // reintroducing a dependence on local `now`, which is exactly what
        // epoch lock exists to remove (measured: 80 ms of inter-node
        // divergence, i.e. the full ingest skew, at every offset >= 300
        // ms). The ceiling is retained as a bounded backstop at
        // `offset + MAX_FUTURE_LOOKAHEAD_NS`, and truncations are now
        // counted rather than absorbed in silence.
        let lookahead = match self.epoch_offset_ns {
            Some(off) if self.epoch_engaged => {
                MAX_FUTURE_LOOKAHEAD_NS.saturating_add(off)
            }
            // Byte-for-byte the previous behaviour for every output that
            // does not run epoch lock — which is all of them by default.
            _ => MAX_FUTURE_LOOKAHEAD_NS,
        };
        let max_future = now_ns.saturating_add(lookahead);
        let final_target = if guarded > max_future {
            if self.epoch_engaged {
                self.epoch_clamped = self.epoch_clamped.saturating_add(1);
            }
            self.ceiling_clamps = self.ceiling_clamps.saturating_add(1);
            let timed = d.pcr.is_some()
                || d.next_pcr.and_then(|next| self.interval_offset_ns(next)).is_some();
            self.wall_anchor_ns = if timed {
                // By as much as the datagram itself. The anchor can be later
                // than it (its last PCR's instant) or earlier (the interval's
                // start): moving that onto `max_future` put the interval's
                // next datagram past the ceiling again, 200 ms and one
                // datagram at a time.
                self.wall_anchor_ns.saturating_sub(guarded - max_future)
            } else {
                // Its place in the interval is an estimate, and says nothing
                // about where the timeline is.
                self.wall_anchor_ns.min(max_future)
            };
            max_future
        } else {
            guarded
        };
        self.last_returned_ns = final_target;
        final_target
    }

    /// Inner derivation; may produce non-monotonic targets — routinely for a
    /// PCR the emitter reaches after its instant, and at discontinuities or
    /// under late-rebase. The outer `derive_target` applies the ordering
    /// floor to the returned value before handing it to the caller.
    fn derive_target_raw(&mut self, now_ns: u64, d: Paced) -> u64 {
        if !self.initialised {
            // Epoch lock anchors on the PCR itself, so a cold start needs
            // no preroll guess — the very first PCR-bearing datagram
            // lands on the group's shared timeline immediately. Without a
            // PCR we still have nothing to invert, so fall through to the
            // classic preroll and pick up the anchor on the first PCR.
            let target = match d.pcr
                .and_then(|span| self.epoch_anchor_ns(span.first, now_ns))
            {
                Some(epoch_target) => {
                    self.epoch_anchor_applied = true;
                    epoch_target
                }
                // From the arrival: this can also be a stream that let go of
                // its PCR PID, whose datagrams have waited in the queue.
                // Adding the preroll to that wait each time stacked it.
                None => now_ns.max(d.arrival_ns.saturating_add(PREROLL_NS)),
            };
            self.initialised = true;
            self.spare_ns = target.saturating_sub(d.arrival_ns);
            // First datagram emits exactly at the anchor instant — no
            // accumulated bytes past it yet.
            match d.pcr {
                Some(span) => {
                    self.anchor_on(span, target);
                }
                None => {
                    self.wall_anchor_ns = target;
                    self.bytes_since_anchor = 0;
                }
            }
            return target;
        }

        if let Some(span) = d.pcr {
            let pcr = span.first;
            // ── Epoch-locked anchoring ──────────────────────────────
            //
            // Placed ahead of every relative-anchoring case on purpose,
            // including the discontinuity reset below. Under epoch lock a
            // PCR discontinuity is not a special case: the target depends
            // only on the PCR value in hand, never on where the previous
            // anchor sat, so an input switch or source restart re-anchors
            // correctly on its own. Routing a discontinuity through the
            // "reset to now" branch would be actively wrong — it would
            // silently drop this node off the group's timeline exactly
            // when the stream changed, which is the moment an operator is
            // least likely to be watching for it.
            //
            // The classic relative path below is untouched when epoch
            // lock is off.
            if self.epoch_offset_ns.is_some() {
                // Keep the inter-PCR interval bookkeeping fed so non-PCR
                // datagrams still interpolate across the interval instead
                // of clumping on the anchor and bursting once per PCR.
                if let Some(prev) = self.pcr_anchor {
                    let delta_27 = crate::engine::ts_parse::pcr_diff_27mhz(pcr, prev);
                    if (0..=PCR_DISCONTINUITY_27MHZ).contains(&delta_27) {
                        let delta_ns = (delta_27 as u64) * 1000 / 27;
                        if delta_ns >= 1_000_000 && self.bytes_since_anchor > 0 {
                            self.close_interval(delta_ns);
                            let observed_bps = self
                                .bytes_since_anchor
                                .saturating_mul(8 * 1_000_000_000)
                                / delta_ns;
                            self.observed_rate_bps = if self.observed_rate_bps == 0 {
                                observed_bps
                            } else {
                                (3 * self.observed_rate_bps + observed_bps) / 4
                            };
                        }
                    } else {
                        // Genuine discontinuity: the old interval no
                        // longer describes the new stream, so drop it
                        // rather than interpolate the next datagrams
                        // against a stale rate.
                        self.prev_interval_bytes = 0;
                        self.prev_interval_ns = 0;
                        self.observed_rate_bps = 0;
                    }
                }
                if let Some(epoch_target) = self.epoch_anchor_ns(pcr, now_ns) {
                    self.anchor_on(span, epoch_target);
                    self.epoch_anchor_applied = true;
                    return epoch_target;
                }
                // Gate disengaged: fall through to classic relative
                // anchoring for this datagram rather than pacing off a
                // target we do not believe.
            }

            if let Some(prev) = self.pcr_anchor {
                let delta_27 = crate::engine::ts_parse::pcr_diff_27mhz(pcr, prev);
                // Discontinuity: backwards by any meaningful amount, or
                // forward jump > 500 ms. Restart the timeline here. Also
                // reset `last_returned_ns` here so the outer ordering
                // floor (`derive_target`) doesn't hold the new source at
                // the previous in-flight target. When the floor still
                // moved `wall_anchor` (before edge#157) that was the
                // documented `wire-pacer collapse after 4-5 input
                // switches` regression: the anchor was lifted from `now`
                // back to `last_returned + ε` (= future), every subsequent
                // natural-paced packet targeted further out, and the
                // wire-emit channel drowned in drops. Resetting both makes
                // the discontinuity reset complete.
                if !(0..=PCR_DISCONTINUITY_27MHZ).contains(&delta_27) {
                    let target = self.seam_ns(self.wall_anchor_ns, d.arrival_ns);
                    self.anchor_on(span, target);
                    self.observed_rate_bps = 0;
                    self.last_returned_ns = target;
                    return target;
                }
                let delta_ns = (delta_27 as u64) * 1000 / 27;

                // Update inter-PCR observed rate (EMA, 1/4 step toward
                // each new sample). Skip ultra-short inter-PCR windows
                // (< 1 ms) to avoid noise from clock-quantization at
                // tiny deltas.
                if delta_ns >= 1_000_000 && self.bytes_since_anchor > 0 {
                    let observed_bps = self
                        .bytes_since_anchor
                        .saturating_mul(8 * 1_000_000_000)
                        / delta_ns;
                    if self.observed_rate_bps == 0 {
                        self.observed_rate_bps = observed_bps;
                    } else {
                        self.observed_rate_bps = (3 * self.observed_rate_bps + observed_bps) / 4;
                    }
                    self.close_interval(delta_ns);
                }

                let mut target = self.wall_anchor_ns.saturating_add(delta_ns);

                // Late-rebase: if the PCR arrived after its instant (an
                // encoder stall, arrival jitter past the cushion), move the
                // timeline to its arrival so subsequent PCRs are paced from
                // there. Otherwise wall_anchor stays behind the data forever
                // and the arrival pattern shows up at the receiver as
                // PCR-spacing-equivalent jitter. When this fires, also reset
                // `last_returned_ns` for the same reason as the discontinuity
                // branch — without it, the outer monotonic guard would lift
                // the rebased target back to the previously-queued future
                // value.
                //
                // Judged on ARRIVAL. A PCR that was queued by its instant and
                // is only reached late was delayed by this emitter, and
                // moving the timeline for that keeps a delay it can still
                // give back: it leaves at once and those behind it catch up.
                // Judging it on `now` stacked a step per occurrence, 2-3 a
                // second on an output re-encoding video, until the residence
                // cap shed (edge#209).
                if target + LATE_REBASE_THRESHOLD_NS < d.arrival_ns {
                    target = d.arrival_ns;
                    self.last_returned_ns = target;
                    self.late_rebases = self.late_rebases.saturating_add(1);
                }

                self.spare_ns = self.spare_ns.min(target.saturating_sub(d.arrival_ns));
                if self.anchor_on(span, target) {
                    // The new time base's first PCR shares the datagram with
                    // the old one's last, and leaves with it.
                    self.wall_anchor_ns = self.seam_ns(target, d.arrival_ns);
                }
                return target;
            }
            // First PCR after a no-PCR run: anchor on it. Target the
            // wall_anchor itself so the datagram queues behind the
            // initial preroll-anchored emit instead of jumping ahead
            // of it, and at least a preroll past its arrival: the first
            // one can have gone on a keepalive sent before the source was
            // there, and nothing builds that cushion later.
            let target = self.wall_anchor_ns.max(d.arrival_ns.saturating_add(PREROLL_NS));
            self.spare_ns = target - d.arrival_ns;
            self.anchor_on(span, target);
            return target.max(now_ns);
        }

        // Between PCRs: linearly interpolate each non-PCR datagram's target
        // across its PCR interval, so datagrams spread evenly instead of all
        // clumping at `wall_anchor` and bursting out in one sendmmsg per PCR
        // interval.
        // The clumping showed up at the receiver as PCR-spacing-equivalent
        // jitter (40–60 ms at 50 fps) — fine for a pro T-STD jitter buffer,
        // but it breaks consumer receivers (VLC) and, when the kernel ETF
        // qdisc is bypassed, hits the wire as a burst.
        //
        // The PCR that closes the interval has usually arrived by the time
        // the interval's datagrams are due: the cushion is longer than a PCR
        // interval. The interval's length and byte count are then known, and
        // the datagrams end exactly where that PCR's instant is.
        //
        // When it has not, the last completed interval stands in for this one:
        // `target = wall_anchor + (bytes_since_anchor / prev_interval_bytes)
        //           × prev_interval_ns`, capped at one interval of that length.
        // An estimate: where this interval is shorter than the last, the cap
        // is past the next PCR's instant, and that PCR leaves late behind the
        // datagrams in front of it. Cold start (no completed interval yet)
        // falls back to emit-at-anchor.
        self.bytes_since_anchor = self.bytes_since_anchor.saturating_add(d.bytes as u64);
        if let Some(offset_ns) = d.next_pcr.and_then(|next| self.interval_offset_ns(next)) {
            self.wall_anchor_ns.saturating_add(offset_ns).max(now_ns)
        } else if self.prev_interval_bytes > 0 && self.prev_interval_ns > 0 {
            let frac_ns = (self
                .bytes_since_anchor
                .saturating_mul(self.prev_interval_ns)
                / self.prev_interval_bytes)
                .min(self.prev_interval_ns);
            self.wall_anchor_ns.saturating_add(frac_ns).max(now_ns)
        } else {
            self.wall_anchor_ns.max(now_ns)
        }
    }

    /// Pacing dispatch. Compressed/`Lossless` outputs (`cfg.enabled`) use
    /// the closed-loop [`Self::derive_target_servo`]; ST 2110 / everything
    /// else keeps the open-loop PCR-delta [`Self::derive_target`] **byte for
    /// byte unchanged** (its strict raster + SO_TXTIME pacing is the clock).
    fn derive_target_paced(
        &mut self,
        now_ns: u64,
        d: Paced,
        depth: usize,
        cfg: &DejitterConfig,
    ) -> u64 {
        // Pacing model (the residence cap in `run_emitter` is active whenever
        // `cfg.enabled`, independent of this choice):
        //   • `use_servo` (opt-in, per-output `egress_pacing: "servo"`) → the closed-loop
        //     rate leaky bucket: smooth UNIFORM-RATE release holding residence
        //     near `setpoint_ms`. Bounds latency on a sustained source-vs-
        //     wallclock offset with NO drift-shed, but smooths *rate* not *PCR
        //     instants*, so per-packet PCR_AC degrades to tens/hundreds of ms.
        //   • default (open-loop PCR-delta `derive_target`) → emits each packet
        //     at its PCR-implied wall instant: PCR_AC ≈ the source's own PDV
        //     (tier-2), and the `.max(now)` guard self-drains any backlog so
        //     egress latency stays low. The residence cap is the sole runaway
        //     bound. This is the tier-1 default for PCR-disciplined sources.
        // ST 2110 / `disabled` (cfg.enabled == false) always uses open-loop —
        // its raster anchor owns the clock and never reaches the servo.
        if cfg.enabled && cfg.forward_cadence {
            // Forward at input cadence: emit at the instant the datagram arrived,
            // no re-pacing — preserving the source's own (already-paced) timing.
            // No anchor bookkeeping: nothing here consumes `last_returned_ns` /
            // `wall_anchor`, and the residence-cap shed re-anchors on its own if
            // it ever fires (it won't at steady state — depth stays ~0). The
            // receiver re-clocks from the untouched PCR.
            now_ns
        } else if cfg.enabled && cfg.use_servo {
            self.derive_target_servo(now_ns, d.pcr.map(|s| s.first), d.bytes, depth, cfg)
        } else {
            self.derive_target(now_ns, d)
        }
    }

    /// Closed-loop release-rate servo for compressed (`Lossless`) outputs.
    ///
    /// The open-loop [`Self::derive_target_raw`] paces by **source-PCR
    /// deltas** against a startup wall anchor, with no term comparing the
    /// internal buffer fill or the wallclock drain rate — so any steady
    /// source-rate-vs-`CLOCK_TAI` offset (or burst) integrates into the wire
    /// queue with nothing correcting it (the 47 s latency runaway). This
    /// servo replaces that integration with a **leaky-bucket release** whose
    /// rate is the recovered source rate (`observed_rate_bps`) trimmed
    /// ±`authority` by the buffer-fill error. Holding the buffer at
    /// `setpoint_ms` absorbs a steady offset as a steady rate trim with **no
    /// accumulation and no loss** — there is no integrator for the runaway.
    /// The hard residence-cap shed (in `run_emitter`) stays as the safety net
    /// for bursts beyond the servo's ±authority.
    ///
    /// PCR is used here ONLY to *measure* the nominal rate; pacing is by
    /// byte/rate, not by PCR delta. The PCR field in the bytes is never
    /// rewritten — the receiver re-clocks from it exactly as before.
    ///
    /// OPT-IN only (egress_buffer_ms set). The computed target is bounded by its
    /// OWN `MAX_FUTURE_LOOKAHEAD_NS` cap (mirroring `derive_target`): a sustained
    /// source overrun would otherwise walk the `clock_nanosleep` wake target
    /// arbitrarily far into the future, parking datagrams in the wire queue. The
    /// cap keeps servo latency bounded to the same ceiling as the legacy path.
    fn derive_target_servo(
        &mut self,
        now_ns: u64,
        datagram_pcr: Option<u64>,
        datagram_bytes: usize,
        depth: usize,
        cfg: &DejitterConfig,
    ) -> u64 {
        // 1. Recover the nominal source rate from inter-PCR observations
        //    (same EMA as the raw path). On a source discontinuity (input
        //    switch / loop seam) re-anchor the rate MEASUREMENT but KEEP
        //    `observed_rate_bps` AND the wallclock release cursor — the leaky
        //    bucket is paced by wallclock, not by source PCR, so a source-PCR
        //    jump must NOT collapse the cushion (the receiver re-clocks from
        //    the new PCR across the discontinuity exactly as before). Earlier
        //    this set `force_asap` → reset the cursor to `now`, which dumped
        //    the de-jitter cushion at every loop seam (~every 64 s) and left
        //    the steady state tracking the bursty arrival.
        let mut discontinuity = false;
        if let Some(pcr) = datagram_pcr {
            match self.pcr_anchor {
                Some(prev) => {
                    let delta_27 = crate::engine::ts_parse::pcr_diff_27mhz(pcr, prev);
                    if (0..=PCR_DISCONTINUITY_27MHZ).contains(&delta_27) {
                        let delta_ns = (delta_27 as u64) * 1000 / 27;
                        if delta_ns >= 1_000_000 && self.bytes_since_anchor > 0 {
                            let observed_bps = self
                                .bytes_since_anchor
                                .saturating_mul(8 * 1_000_000_000)
                                / delta_ns;
                            self.observed_rate_bps = if self.observed_rate_bps == 0 {
                                observed_bps
                            } else {
                                (3 * self.observed_rate_bps + observed_bps) / 4
                            };
                        }
                    } else {
                        // Source discontinuity (loop seam / input switch): skip
                        // the rate EMA (don't measure a rate across the jump).
                        discontinuity = true;
                    }
                    self.pcr_anchor = Some(pcr);
                    self.bytes_since_anchor = 0;
                }
                None => {
                    self.pcr_anchor = Some(pcr);
                    self.bytes_since_anchor = 0;
                }
            }
        }
        self.bytes_since_anchor = self.bytes_since_anchor.saturating_add(datagram_bytes as u64);

        let nominal = self.observed_rate_bps;
        let cushion_ns = cfg.setpoint_ms.max(1).saturating_mul(1_000_000);

        if cfg.seed_cushion {
            // ── De-jitter mode (OPT-IN via egress_buffer_ms) ──────────────
            // 2a. Cold start → BUILD the cushion: hold the first datagram one
            //     setpoint into the future so arrival jitter is absorbed. The
            //     legacy path (below) seeds at `now`, so no cushion forms and
            //     the output tracks the bursty arrival — the de-jitter gap.
            //     The kernel ETF qdisc builds this same cushion via its PREROLL
            //     wall-anchor; this is the userspace twin.
            if !self.initialised {
                self.initialised = true;
                self.last_returned_ns = now_ns.saturating_add(cushion_ns);
                return self.last_returned_ns;
            }
            // 2b. No rate yet, OR a source-PCR discontinuity: PRESERVE the
            //     cursor (do NOT collapse to `now`, which dumped the cushion at
            //     every loop seam). The wallclock leaky bucket is immune to a
            //     source-PCR jump; the receiver re-clocks from the new PCR.
            //     `.max(now_ns)` guards a genuine underrun. A discontinuity with
            //     a known rate falls through to the leaky bucket from the
            //     preserved cursor.
            if nominal == 0 {
                let target = self.last_returned_ns.max(now_ns);
                self.last_returned_ns = target;
                return target;
            }
        } else {
            // ── Legacy mode (DEFAULT, egress_buffer_ms unset): UNCHANGED ──
            // Emit ASAP on cold start, source discontinuity, or before a rate
            // is recovered, seeding the cursor at `now`. No cushion, no added
            // latency — byte-for-byte the pre-fix behaviour, so the default
            // deploy carries zero regression risk.
            if discontinuity || !self.initialised || nominal == 0 {
                self.initialised = true;
                self.last_returned_ns = now_ns;
                return now_ns;
            }
        }

        // 4. Buffer-level trim (the feedback the open-loop pacer lacked).
        //    Time domain so it auto-adapts to datagram size + bitrate:
        //    fill_ms = how many ms of content sit in the queue behind this
        //    datagram. err is ‰ of setpoint, clamped ±1000 (±1.0).
        let fill_ms = (depth as u64)
            .saturating_mul(datagram_bytes as u64)
            .saturating_mul(8_000)
            / nominal.max(1);
        let setpoint_ms = cfg.setpoint_ms.max(1);
        let err_permille = (((fill_ms as i64 - setpoint_ms as i64) * 1000)
            / setpoint_ms as i64)
            .clamp(-1000, 1000);
        // release = nominal · (1 + authority·err). authority_permille=50 → ±5%.
        let factor_permille = 1000 + (cfg.authority_permille as i64 * err_permille) / 1000;
        let release_bps = nominal.saturating_mul(factor_permille.max(1) as u64) / 1000;

        // 5. Leaky bucket: schedule this datagram `interval` after the last,
        //    where interval = wire-time of these bytes at the trimmed rate.
        let interval_ns = (datagram_bytes as u64).saturating_mul(8_000_000_000)
            / release_bps.max(1);
        let target = self
            .last_returned_ns
            .saturating_add(interval_ns)
            .max(now_ns) // drained buffer (target in the past) → emit ASAP
            // Bound the lookahead like `derive_target` does: an unbounded target
            // would walk the `clock_nanosleep` wake time arbitrarily far into
            // the future on a sustained source overrun, parking datagrams in the
            // wire queue. The residence-cap shed is keyed to arrival time and
            // would NOT catch a future-targeted datagram — this is the cap that
            // does. Caps servo latency to the same 200 ms as the legacy path.
            .min(now_ns.saturating_add(MAX_FUTURE_LOOKAHEAD_NS));
        self.last_returned_ns = target;
        target
    }
}

// ── Emitter main loop ───────────────────────────────────────────────────

/// Greedy collect cap for the `ClockNanosleep`-tier batch send. The
/// batch naturally bounds at the next PCR-bearing datagram with a
/// future target (one full inter-PCR window of bytes), so this cap is
/// only the absolute safety ceiling. Sized to absorb a worst-case
/// uncompressed-class I-frame burst — 2 MB raw video per 33 ms PCR
/// cycle (≈ 480 Mbps peak) is ~1600 datagrams. The cycle's `try_recv`
/// + `derive_target` overhead at 2 048 datagrams is ~3 ms (1.5 µs ×
/// 2 048) plus one `sendmmsg` syscall (~50 µs at 1 500 dgms on a
/// loopback socket) — well under the 33 ms cycle budget.
///
/// Shipping the full inter-PCR window in **one** batch (a `sendmmsg(2)` call
/// per 1024 datagrams, the most the kernel takes) is
/// what keeps the wire_tx channel from accumulating during I-frame
/// bursts: a 200 KB I-frame on a 5 Mbps stream is 152 datagrams within
/// a single 33 ms PCR cadence; capping the batch at e.g. 64 would
/// spread that single I-frame across 3 PCR cycles (99 ms wallclock vs
/// the 33 ms of content it represents), accumulating 66 ms of latency
/// per I-frame and ultimately filling the channel on long runs.
const NANOSLEEP_BATCH_MAX: usize = 2048;

/// One entry in the `ClockNanosleep`-tier batch: the datagram + the
/// PCR sample we parsed out of it (for `record_pcr_egress`).
struct BatchEntry {
    dg: WireDatagram,
    pcr_27mhz: Option<u64>,
}

/// A datagram whose `derive_target` was already evaluated in a prior
/// iteration's batch-collection step. Carries the resolved target so
/// the next iteration's main path skips a second `derive_target` call
/// (which would double-advance `state`).
struct PendingDatagram {
    dg: WireDatagram,
    target_ns: u64,
    pcr_27mhz: Option<u64>,
}

/// Shed the stale wire-queue backlog after the residence cap was exceeded.
///
/// The caller has already pulled the over-residence anchor datagram (counted
/// as the first shed) and decided to drop it. This drains the channel down to
/// `floor` datagrams — dropping the stale backlog that has piled up behind the
/// anchor — and re-anchors the pacing state so the next datagram restarts ASAP
/// rather than chasing the stale future target.
///
/// Terminates: every `try_recv` decrements `rx.depth` (saturating), so the
/// loop exits when depth reaches `floor` or the channel empties (`Err`).
/// Returns the total number of datagrams shed (≥ 1, the anchor included).
///
/// Re-anchor semantics mirror the PCR-discontinuity reset in
/// `derive_target_raw`: clearing `initialised` routes the next datagram through
/// the cold-start path, and resetting `last_returned_ns` stops the outer
/// ordering floor from holding that fresh anchor's datagrams at the stale
/// future target. `anchor_pid` (same stream) and `observed_rate_bps` (the recovered
/// rate the Phase-2 servo reuses) are intentionally preserved.
fn shed_stale_backlog(
    state: &mut TargetState,
    rx: &mut WireTxReceiver,
    floor: usize,
    now_ns: u64,
) -> u64 {
    let mut shed: u64 = 1; // the anchor datagram the caller already pulled
    while rx.depth.load(Ordering::Relaxed) > floor {
        match rx.try_recv() {
            Ok(_) => shed += 1,
            Err(_) => break,
        }
    }
    state.initialised = false;
    state.pcr_anchor = None;
    state.bytes_since_anchor = 0;
    state.last_returned_ns = now_ns;
    shed
}

/// Sample the CLOCK_TAI − CLOCK_REALTIME skew by reading both clocks
/// back-to-back.
///
/// Deliberately *not* derived from a `now_ns` the caller is already
/// holding: that value is reused across a whole batch, and its staleness
/// would be indistinguishable from real skew.
fn sample_tai_skew_ns() -> i64 {
    let tai = monotonic_now_ns();
    let realtime = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    crate::engine::epoch_lock::tai_minus_realtime_ns(tai, realtime)
}

/// Keep `TargetState`'s cached TAI skew fresh on a slow timer.
///
/// Lives here rather than inside `TargetState` so that type stays a pure
/// function of its inputs — it is covered by a large unit-test suite that
/// would otherwise be at the mercy of the host's leap-second data.
#[inline]
fn refresh_epoch_skew(state: &mut TargetState, now_ns: u64) {
    if state.epoch_offset_ns.is_none() {
        return;
    }
    if state.epoch_skew_refresh_at_ns == 0 || now_ns >= state.epoch_skew_refresh_at_ns {
        state.epoch_tai_skew_ns = sample_tai_skew_ns();
        state.epoch_skew_refresh_at_ns = now_ns.saturating_add(EPOCH_SKEW_REFRESH_NS);
    }
}

/// Push the latest epoch-lock anchor outcome to telemetry.
///
/// Kept outside `TargetState` so that type stays a pure, allocation-free
/// function of its inputs — it carries a large unit-test suite that would
/// otherwise need a stats handle threaded through every case.
///
/// A no-op unless epoch lock is configured, so the classic pacing path
/// pays one predictable branch.
///
/// `pcr`, the first PCR of the datagram just derived, gates the write to
/// PCR-bearing datagrams only. The values it
/// publishes change exactly when an anchor is derived (~25-50/s), so
/// firing per datagram instead would issue ~950k lock-prefixed `fetch_max`
/// per second at 10 Gbps on the SCHED_FIFO wire thread for no new
/// information.
#[inline]
fn report_epoch_deficit(state: &TargetState, stats: &OutputStatsAccumulator, pcr: Option<u64>) {
    if let Some(pcr) = pcr
        && state.epoch_offset_ns.is_some()
    {
        // Mint observation, only while unarmed: once the emitter is
        // dwelling, its dequeue instant no longer answers "when did this
        // node have this content".
        if state.epoch_anchor.is_none() {
            // CLOCK_TAI -> CLOCK_REALTIME with the skew already cached
            // for the derivation, so this costs no extra clock read.
            let unix_ns = state.last_returned_ns as i128 - state.epoch_tai_skew_ns as i128;
            stats.record_epoch_mint_observation(pcr, unix_ns as i64);
        } else {
            // Armed: retire the pair rather than leaving the last unarmed
            // reading standing. A stale pair is indistinguishable from a
            // live one on the wire, so the manager would re-mint the very
            // same anchor from each member's frozen first-engagement
            // reading — a re-mint that reports success and moves nothing.
            // The field doc has always promised this; until now nothing
            // did it.
            stats.clear_epoch_mint_observation();
        }
        stats.record_epoch_lock_anchor(
            state.epoch_engaged,
            state.epoch_deficit_ns / 1_000,
            state.epoch_clamped,
            state.epoch_implausible,
            state.epoch_disengaged,
            state.epoch_anchor.map(|a| a.generation).unwrap_or(0),
        );
    }
}

/// How one wire emitter paces and reports: the anchor + releaser pair, the
/// de-jitter and epoch-lock settings, and where stats and cancellation go.
struct EmitterCfg {
    anchor: AnchorSource,
    releaser: Releaser,
    dejitter: DejitterConfig,
    epoch_offset_ns: Option<u64>,
    epoch_anchor: Option<crate::engine::epoch_lock::SourceAnchor>,
    epoch_anchor_cell: Option<Arc<crate::engine::epoch_lock::EpochAnchorCell>>,
    stats: Arc<OutputStatsAccumulator>,
    /// Whether this output's payload is MPEG-TS, and therefore whether the
    /// A/V mux-interleave sampler should be fed at all.
    ///
    /// Derived from [`WirePacingClass`], which already draws exactly this
    /// line: `Lossless` is compressed MPEG-TS (UDP / RTP / SMPTE 302M),
    /// `EtfEligible` is ST 2110 essence (-20/-23 video, -30/-31 audio,
    /// -40 ANC). It is deliberately NOT derived from `AnchorSource`, which
    /// does not partition the same way — ST 2110-30/-31/-40 are spawned
    /// with `AnchorSource::Pcr` (`st2110_io.rs:469`, `:924`), so an anchor
    /// test would leave four of the five non-TS output types feeding the
    /// sampler.
    ///
    /// Without this gate the emitter walks *every* payload in 188-byte
    /// windows and calls `observe_av_interleave_packet` on each; the
    /// sampler's only rejection test is a first-byte `0x47` compare
    /// (`stats::av_interleave::observe_packet`), which roughly 1 in 256
    /// windows of uncompressed video passes by chance. On ST 2110-20/-23
    /// that is both a false sample injected into an operator-facing metric
    /// and a lock acquisition on a SCHED_FIFO thread.
    ///
    /// It is also a **soundness** precondition, not just a cost one: an
    /// ST 2110-23 output hands one `Arc<OutputStatsAccumulator>` to every
    /// one of its 2..=16 sub-stream emitters (`st2110_video_io.rs:1931`),
    /// so the sampler can be entered concurrently from several OS threads.
    /// This gate is what makes each remaining (Lossless) sampler
    /// single-writer.
    carries_ts: bool,
    cancel: CancellationToken,
    rx: WireTxReceiver,
}

/// Derive when a datagram just taken off the queue leaves, on a PCR-anchored
/// output. Returns its target and the first PCR it carries on the anchor PID.
/// Advances `state`, so call it once per datagram, in queue order.
/// `arrival_ns` is the datagram's own ([`WireDatagram::arrival_ns`]).
#[allow(clippy::too_many_arguments)]
fn derive_release(
    state: &mut TargetState,
    rx: &mut WireTxReceiver,
    dg: &WireDatagram,
    now_ns: u64,
    arrival_ns: u64,
    dejitter: &DejitterConfig,
    stats: &OutputStatsAccumulator,
    id: &str,
) -> (u64, Option<u64>) {
    // `WireDatagram::ts` skips the 12-byte RTP header RTP-wrapped callers
    // prepend. Without that the 188-byte-stride sync scan never lands on
    // `0x47` and the pacer treats every datagram as "between PCRs",
    // collapsing to producer cadence on RTP outputs.
    //
    // The outputs with no de-jitter policy carry ST 2110 audio and ANC, whose
    // payload looks like a PCR now and then. Following one held the output for
    // a preroll, and again when no other came.
    let pcr = if dejitter.enabled {
        crate::engine::ts_parse::pcr_span_in_ts_buffer_pid(dg.ts(), state.anchor_pid)
    } else {
        None
    };
    let started = state.initialised;
    if let Some(pid) = state.track_pcr_pid(now_ns, arrival_ns, pcr) {
        tracing::debug!(
            "wire-emit '{id}': no PCR on PID {pid:#06x} for over {} ms, re-locking",
            PCR_ANCHOR_STALE_NS / 1_000_000,
        );
        // The servo paces by wall clock. Where its cushion is still in the
        // queue, a cold start would hold another on top of it.
        let waited_ns = now_ns.saturating_sub(arrival_ns);
        state.initialised =
            started && dejitter.use_servo && waited_ns >= dejitter.setpoint_ms * 1_000_000 / 2;
    }
    let next_pcr = match state.anchor_pid {
        Some(pid) if pcr.is_none() && dejitter.is_open_loop() => rx.next_pcr(pid),
        _ => None,
    };
    refresh_epoch_skew(state, now_ns);
    let target_ns = state.derive_target_paced(
        now_ns,
        Paced { arrival_ns, bytes: dg.bytes.len(), pcr, next_pcr },
        rx.depth.load(Ordering::Relaxed),
        dejitter,
    );
    let first_pcr = pcr.map(|span| span.first);
    report_epoch_deficit(state, stats, first_pcr);
    (target_ns, first_pcr)
}

fn run_emitter(
    id: String,
    socket: UdpSocket,
    dest: SocketAddr,
    params: EmitterCfg,
) {
    // Destructured back into the original bindings so the body is unchanged.
    let EmitterCfg {
        anchor,
        releaser,
        dejitter,
        epoch_offset_ns,
        epoch_anchor,
        epoch_anchor_cell,
        stats,
        carries_ts,
        cancel,
        mut rx,
    } = params;

    let mut state = TargetState {
        epoch_offset_ns,
        epoch_anchor,
        epoch_anchor_cell,
        ..TargetState::default()
    };
    let mut packets_since_drain: u64 = 0;
    let mut pending: Option<PendingDatagram> = None;
    // Initial capacity covers a typical TS inter-PCR window (~20 dgms)
    // plus comfortable headroom for I-frame bursts. The Vec grows on
    // demand up to NANOSLEEP_BATCH_MAX; the initial size just avoids
    // reallocation on the first few cycles.
    let mut batch: Vec<BatchEntry> = Vec::with_capacity(256);
    // Diagnostic — log average batch size every 5 seconds so operators
    // can confirm the batching path is firing on bursty TS outputs.
    let mut batch_count: u64 = 0;
    let mut batch_dgms_total: u64 = 0;
    let mut batch_log_next_ns: u64 = monotonic_now_ns().saturating_add(5_000_000_000);
    // Diagnostic: per-5s throughput + PCR event counters
    let mut diag_dgms: u64 = 0;
    let mut diag_bytes: u64 = 0;
    let mut diag_pcr_events: u64 = 0;
    let mut diag_sleep_ns: u64 = 0;
    let mut diag_last_ns: u64 = monotonic_now_ns();

    loop {
        if cancel.is_cancelled() {
            return;
        }
        // The "anchor" datagram for this iteration is either the one we
        // deferred from the previous iteration (its target was in the
        // future so we couldn't batch it — but `derive_target` already
        // ran for it, so we MUST NOT re-derive here) or a fresh blocking
        // recv.
        let (dg, target_ns, pcr_27mhz) = match pending.take() {
            Some(p) => (p.dg, p.target_ns, p.pcr_27mhz),
            None => {
                let dg = match rx.recv_timeout(RECV_POLL) {
                    Ok(d) => d,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return,
                };

                let now_ns = monotonic_now_ns();
                match anchor {
                    AnchorSource::Pcr => {
                        let arrival_ns = dg.arrival_ns(now_ns);
                        let (target_ns, pcr_27mhz) = derive_release(
                            &mut state, &mut rx, &dg, now_ns, arrival_ns, &dejitter, &stats, &id,
                        );
                        (dg, target_ns, pcr_27mhz)
                    }
                    AnchorSource::St2110Raster => {
                        let target_ns = dg.target_tx_time_ns.unwrap_or(now_ns);
                        (dg, target_ns, None)
                    }
                }
            }
        };
        let now_ns = monotonic_now_ns();

        // ── Egress de-jitter: hard residence cap (compressed only) ───────
        //
        // The pacer (`derive_target_raw`) is open-loop on source-PCR deltas
        // against a startup wall anchor — it has NO term comparing the
        // internal wire queue's fill or the wallclock drain rate. So a
        // sub-% source-rate-vs-CLOCK_TAI offset, or a burst, integrates into
        // this thread's input channel with nothing correcting it: the
        // diagnosed 47 s output-latency runaway. (etf masked it as late-drop
        // stutter before the WirePacingClass fix; clock_nanosleep buffers it
        // unbounded.)
        //
        // The safety net: if the anchor datagram has waited longer than the
        // residence cap, the queue has backed up past what any receiver
        // buffer can use — shed this datagram and drain the stale backlog
        // behind it down to the de-jitter floor, then re-anchor pacing at
        // "now". Bounds end-to-end latency by construction (the runaway
        // becomes physically impossible). The PCR field is never touched, so
        // the downstream IRD / SRT-TSBPD / RIST receiver re-clocks across the
        // discontinuity from its own T-STD buffer exactly as it would across
        // any upstream packet loss. Lossless-only (`dejitter.enabled`); ST
        // 2110 keeps strict pacing untouched. The richer release-rate servo
        // (Phase 2) holds occupancy far below this cap so it rarely fires;
        // this is the floor that makes the failure mode bounded regardless.
        // Residence uses the SAME clock on both ends (`util::time::now_us`,
        // the Instant epoch that stamped `enqueue_us`) — NOT the CLOCK_TAI
        // `now_ns` above, which is a different time base. Anchored at wire-
        // queue ENTRY (`enqueue_us`), not input arrival (`recv_time_us`):
        // configured upstream holds (RIST ARQ buffer_ms, output-delay,
        // hitless merger) must not spend the egress runaway budget — with
        // arrival anchoring, a RIST input at buffer_ms ≥ cap pre-aged every
        // datagram and this shed dropped 100 % of traffic (2026-06-06).
        if dejitter.enabled && dg.enqueue_us > 0 {
            let residence_us = crate::util::time::now_us().saturating_sub(dg.enqueue_us);
            if residence_us > dejitter.shed_residence_us() {
                let shed =
                    shed_stale_backlog(&mut state, &mut rx, dejitter.drain_floor_dgms, now_ns);
                stats.egress_shed.fetch_add(shed, Ordering::Relaxed);
                tracing::warn!(
                    "wire-emit '{}': egress residence {}ms exceeded {}ms cap — shed {} stale datagram(s) and re-anchored; receiver re-clocks from PCR",
                    id,
                    residence_us / 1000,
                    dejitter.shed_residence_us() / 1000,
                    shed,
                );
                continue;
            }
        }

        // PCR is left exactly as packetized. An earlier attempt to
        // re-stamp PCR to `target_ns - preroll` here was reverted —
        // it broke passthrough because PTS values in the PES headers
        // come from the source while the rewritten PCR was a
        // wallclock-derived value, so the PTS-PCR offset that
        // receivers use to time frame rendering became nonsensical
        // and decoders dropped every frame as "too late". Wire pacing
        // accuracy comes from `target_ns` driving SO_TXTIME (sub-µs)
        // or `clock_nanosleep` (~100 µs); we trust the kernel to
        // place the packet on the wire at the right instant rather
        // than rewriting the PCR field.
        if let Releaser::ClockNanosleep = releaser
            && target_ns > now_ns {
                let before = monotonic_now_ns();
                sleep_until_monotonic_ns(target_ns);
                diag_sleep_ns = diag_sleep_ns.saturating_add(monotonic_now_ns().saturating_sub(before));
            }
        if pcr_27mhz.is_some() { diag_pcr_events += 1; }

        // ── ClockNanosleep tier: batch send via sendmmsg ────────────
        //
        // Per-packet `socket.send_to` is the bottleneck under SCHED_OTHER:
        // ~30 µs syscall cost × 20 datagrams between two PCR-bearing
        // datagrams = 600 µs out of the 33 ms pacing budget for a 30 fps
        // 6 Mbps TS. That margin lost per cycle accumulates into the
        // `wire_tx` channel; a long run grows the channel to the cap →
        // drop-on-full. The fix: after sleeping for the anchor's target,
        // greedily drain the channel for follow-on datagrams that are
        // also ready NOW, and ship them all in one `sendmmsg`.
        //
        // Only meaningful for `Pcr` + `ClockNanosleep`. ST 2110 raster
        // anchor has per-packet target tx times and the existing v1
        // per-packet `send_with_txtime` path is fine at the rates we
        // currently drive it. SO_TXTIME path leaves kernel pacing in
        // place; batching would need `send_batch_with_txtime` (already
        // implemented but separate wire-up).
        let use_batch =
            matches!(releaser, Releaser::ClockNanosleep) && matches!(anchor, AnchorSource::Pcr);
        if use_batch {
            batch.clear();
            batch.push(BatchEntry { dg, pcr_27mhz });
            // Greedily pull more datagrams that are already ready to
            // send (target ≤ now). Stop when:
            //   - channel is empty (most common — burst already drained)
            //   - next datagram has a future target (defer to next loop)
            //   - we hit NANOSLEEP_BATCH_MAX (cap collection latency)
            //   - channel disconnected (return)
            // Track Disconnected separately — we must still ship the
            // accumulated batch before exiting, otherwise teardown drops
            // up to NANOSLEEP_BATCH_MAX in-flight datagrams on the floor.
            let mut channel_disconnected = false;
            while batch.len() < NANOSLEEP_BATCH_MAX {
                match rx.try_recv() {
                    Ok(next_dg) => {
                        let now_ns = monotonic_now_ns();
                        let arrival_ns = next_dg.arrival_ns(now_ns);
                        let (next_target, next_pcr_27mhz) = derive_release(
                            &mut state, &mut rx, &next_dg, now_ns, arrival_ns, &dejitter, &stats, &id,
                        );
                        if next_target <= now_ns {
                            batch.push(BatchEntry {
                                dg: next_dg,
                                pcr_27mhz: next_pcr_27mhz,
                            });
                        } else {
                            // Future target — defer to next iteration.
                            // We've already advanced `state` via
                            // `derive_target`, so the next iteration MUST
                            // skip the derive call. Stash the resolved
                            // target_ns and pcr_27mhz alongside the dg so
                            // the next loop's main path picks them up via
                            // the `pending.take()` arm and skips the
                            // re-derive that would double-advance state.
                            pending = Some(PendingDatagram {
                                dg: next_dg,
                                target_ns: next_target,
                                pcr_27mhz: next_pcr_27mhz,
                            });
                            break;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        channel_disconnected = true;
                        break;
                    }
                }
            }

            // Send the batch in a single sendmmsg syscall (or per-packet
            // on non-Linux, or if the batch is size 1).
            let bufs: Vec<&[u8]> = batch.iter().map(|e| e.dg.bytes.as_ref()).collect();
            let send_result =
                crate::engine::wire_emit_txtime::send_batch_simple(&socket, dest, &bufs);
            let now_us = crate::util::time::now_us();
            match send_result {
                Ok(n_sent) => {
                    let mut bytes_total: u64 = 0;
                    for entry in batch.iter().take(n_sent) {
                        bytes_total =
                            bytes_total.saturating_add(entry.dg.bytes.len() as u64);
                        stats.record_latency(entry.dg.recv_time_us);
                        if let Some(pcr) = entry.pcr_27mhz {
                            stats.record_pcr_egress(pcr, now_us);
                        }
                        // A/V interleave: feed every TS packet. Skipped
                        // entirely on non-TS outputs — see
                        // `EmitterCfg::carries_ts`.
                        if carries_ts {
                            let ts_start = entry.dg.ts_offset.min(entry.dg.bytes.len());
                            let ts_data = &entry.dg.bytes[ts_start..];
                            let mut off = 0;
                            while off + 188 <= ts_data.len() {
                                stats.observe_av_interleave_packet(&ts_data[off..off + 188]);
                                off += 188;
                            }
                        }
                    }
                    stats
                        .packets_sent
                        .fetch_add(n_sent as u64, Ordering::Relaxed);
                    stats.bytes_sent.fetch_add(bytes_total, Ordering::Relaxed);
                    // `sendmmsg` can short-write (ENOBUFS/EINTR after >=1 msg):
                    // the un-sent tail is dropped when `batch` is cleared next
                    // iteration. Account for it so a partial send is visible in
                    // OutputStats instead of silently pixelating the receiver on
                    // the lossless (no-ARQ) path.
                    let shortfall = batch.len().saturating_sub(n_sent);
                    if shortfall > 0 {
                        // Use the dedicated short-write counter, NOT
                        // wire_pacing_late — the latter is a SO_TXTIME-path
                        // signal documented as always 0 on this default
                        // clock_nanosleep path, so overloading it would trip a
                        // false PCR/pacing alarm in broadcast-quality monitoring.
                        stats
                            .wire_short_write
                            .fetch_add(shortfall as u64, Ordering::Relaxed);
                        // debug, not warn: a short-write happens under transient
                        // socket-buffer pressure (ENOBUFS) and could recur per
                        // batch — the operational signal is the wire_short_write
                        // counter in OutputStats, not a per-batch log line.
                        tracing::debug!(
                            "wire-emit '{}' partial sendmmsg: {} of {} datagrams unsent \
                             (kernel short-write) — counted as late/dropped",
                            id,
                            shortfall,
                            batch.len()
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "wire-emit '{}' batch send error ({} dgms): {}",
                        id,
                        batch.len(),
                        e
                    );
                }
            }
            // Diagnostic accounting — running average batch size over a
            // 5 s window, emitted at INFO every 5 s on this batch path
            // (clock_nanosleep tier, PCR anchor) so operators can confirm
            // the sendmmsg optimisation is firing on bursty TS outputs,
            // with the cumulative rebase / ceil / floor counters.
            diag_dgms = diag_dgms.saturating_add(batch.len() as u64);
            diag_bytes = diag_bytes.saturating_add(batch.iter().map(|e| e.dg.bytes.len() as u64).sum());
            batch_count = batch_count.saturating_add(1);
            batch_dgms_total = batch_dgms_total.saturating_add(batch.len() as u64);
            let now = monotonic_now_ns();
            if now >= batch_log_next_ns && batch_count > 0 {
                let avg = batch_dgms_total as f64 / batch_count as f64;
                let dt_s = (now.saturating_sub(diag_last_ns)) as f64 / 1e9;
                let dgms_per_s = diag_dgms as f64 / dt_s.max(0.001);
                let mbps = diag_bytes as f64 * 8.0 / dt_s.max(0.001) / 1e6;
                let sleep_pct = diag_sleep_ns as f64 / (now.saturating_sub(diag_last_ns)) as f64 * 100.0;
                let depth = rx.depth.load(std::sync::atomic::Ordering::Relaxed);
                // `rebase` / `ceil` / `floor` are cumulative. Only the first
                // two move the pacing anchor; `floor` moves nothing (see
                // `TargetState::derive_target`, edge#157).
                tracing::info!(
                    "wire-emit '{}' diag: {:.0} dgm/s ({:.2} Mbps)  pcr={}/5s  sleep={:.1}%  batch_avg={:.1}  depth={}  rebase={}  ceil={}  floor={}",
                    id, dgms_per_s, mbps, diag_pcr_events, sleep_pct, avg, depth,
                    state.late_rebases, state.ceiling_clamps, state.order_floors
                );
                batch_count = 0;
                batch_dgms_total = 0;
                diag_dgms = 0;
                diag_bytes = 0;
                diag_pcr_events = 0;
                diag_sleep_ns = 0;
                diag_last_ns = now;
                batch_log_next_ns = now.saturating_add(5_000_000_000);
            }
            // Honor a Disconnect that happened during batch collection
            // — exit AFTER shipping the batch above.
            if channel_disconnected {
                return;
            }
        } else {
            // Non-batched path: ST 2110 raster anchor or SO_TXTIME releaser.
            let send_result = match releaser {
                Releaser::ClockNanosleep => socket.send_to(&dg.bytes, dest),
                Releaser::SoTxtime => {
                    // Kernel handles the wallclock target via ETF qdisc.
                    // No userspace sleep — the thread loops at producer
                    // rate with bounded recvmsg + sendmsg cost.
                    //
                    // Floor the launch time to `now + ETF_LATE_FLOOR_NS` so a
                    // target that has fallen at/behind real time (late-rebase,
                    // discontinuity, bursty catch-up) is emitted ~1 ms out
                    // rather than DROPPED by the etf qdisc as "too late". The
                    // floor is monotonic with the derived target, so ordering
                    // is preserved; on-time targets are unaffected.
                    let floor = monotonic_now_ns().saturating_add(ETF_LATE_FLOOR_NS);
                    crate::engine::wire_emit_txtime::send_with_txtime(
                        &socket, dest, &dg.bytes, target_ns.max(floor),
                    )
                }
            };
            match send_result {
                Ok(sent) => {
                    stats.packets_sent.fetch_add(1, Ordering::Relaxed);
                    stats.bytes_sent.fetch_add(sent as u64, Ordering::Relaxed);
                    stats.record_latency(dg.recv_time_us);
                    if let Some(pcr) = pcr_27mhz {
                        stats.record_pcr_egress(pcr, crate::util::time::now_us());
                    }
                    // A/V interleave: feed every TS packet.
                    if carries_ts {
                        let ts_start = dg.ts_offset.min(dg.bytes.len());
                        let ts_data = &dg.bytes[ts_start..];
                        let mut off = 0;
                        while off + 188 <= ts_data.len() {
                            stats.observe_av_interleave_packet(&ts_data[off..off + 188]);
                            off += 188;
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("wire-emit '{}' send error: {}", id, e);
                }
            }
        }

        // Periodic errqueue drain on the SO_TXTIME path. Cheap when
        // empty (one non-blocking recvmsg returning EAGAIN).
        if let Releaser::SoTxtime = releaser {
            packets_since_drain = packets_since_drain.wrapping_add(1);
            if packets_since_drain >= SO_TXTIME_ERRQUEUE_DRAIN_EVERY {
                let late = crate::engine::wire_emit_txtime::drain_errqueue_late_count(&socket);
                if late > 0 {
                    stats.wire_pacing_late.fetch_add(late, Ordering::Relaxed);
                }
                packets_since_drain = 0;
            }
        }
    }
}

// ── Platform: clock_nanosleep + SCHED_FIFO ──────────────────────────────

/// Wire-emit's reference clock. CLOCK_TAI on Linux: PTP-disciplined when
/// `ptp4l` + `phc2sys` are running (broadcast-grade, sub-µs PCR_AC against
/// a grandmaster); equivalent to system clock + leap seconds otherwise
/// (still ms-jittery but at least the kernel etf qdisc accepts it). The
/// kernel etf qdisc on Intel ice/igc drivers REJECTS CLOCK_MONOTONIC, so
/// SO_TXTIME with MONOTONIC silently degrades to "kernel ignores cmsg" —
/// using TAI keeps the path live and gains free PTP-discipline when the
/// operator wires up ptp4l. Non-Linux falls back to a generic monotonic
/// clock — production paths are Linux-only.
#[cfg(target_os = "linux")]
pub(super) fn monotonic_now_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe {
        libc::clock_gettime(libc::CLOCK_TAI, &mut ts);
    }
    (ts.tv_sec as u64).saturating_mul(1_000_000_000) + (ts.tv_nsec as u64)
}

#[cfg(target_os = "linux")]
pub(super) fn sleep_until_monotonic_ns(target_ns: u64) {
    let ts = libc::timespec {
        tv_sec: (target_ns / 1_000_000_000) as libc::time_t,
        tv_nsec: (target_ns % 1_000_000_000) as i64,
    };
    // EINTR returns: re-arm with the same absolute deadline.
    loop {
        let rc = unsafe {
            libc::clock_nanosleep(
                libc::CLOCK_TAI,
                libc::TIMER_ABSTIME,
                &ts,
                std::ptr::null_mut(),
            )
        };
        if rc != libc::EINTR {
            break;
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn monotonic_now_ns() -> u64 {
    use std::time::Instant;
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let epoch = EPOCH.get_or_init(Instant::now);
    epoch.elapsed().as_nanos() as u64
}

#[cfg(not(target_os = "linux"))]
pub(super) fn sleep_until_monotonic_ns(target_ns: u64) {
    let now = monotonic_now_ns();
    if target_ns > now {
        std::thread::sleep(Duration::from_nanos(target_ns - now));
    }
}

// ── Tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A datagram that arrives as the emitter reaches it, carrying at most
    /// one PCR, with nothing queued behind it.
    fn just_arrived(now_ns: u64, pcr: Option<u64>, bytes: usize) -> Paced {
        Paced {
            arrival_ns: now_ns,
            bytes,
            pcr: pcr.map(|p| PcrSpan { pid: 0x100, first: p, last: p }),
            next_pcr: None,
        }
    }

    impl TargetState {
        /// [`Self::derive_target`] for a [`just_arrived`] datagram.
        fn derive_now(&mut self, now_ns: u64, pcr: Option<u64>, bytes: usize) -> u64 {
            self.derive_target(now_ns, just_arrived(now_ns, pcr, bytes))
        }
    }

    /// 27 MHz ticks per millisecond.
    const TICK_PER_MS: u64 = 27_000;

    #[test]
    fn first_datagram_anchors_at_now_plus_preroll() {
        let mut s = TargetState::default();
        let target = s.derive_now(1_000_000_000, Some(900_000), 1316);
        assert_eq!(target, 1_000_000_000 + PREROLL_NS);
        assert!(s.initialised);
        assert_eq!(s.pcr_anchor, Some(900_000));
    }

    #[test]
    fn pcr_to_pcr_delta_drives_target() {
        let mut s = TargetState::default();
        // Init with first datagram at t=0, PCR=27 000 (1 ms).
        let _ = s.derive_now(0, Some(TICK_PER_MS), 1316);
        let anchor_wall = s.wall_anchor_ns;

        // Next PCR datagram, 40 ms later in PCR space.
        let target = s.derive_now(
            anchor_wall + 100_000, // wall isn't used for PCR-driven targets
            Some(TICK_PER_MS + 40 * TICK_PER_MS),
            1316,
        );
        // Expected: anchor_wall + 40 ms in ns.
        assert_eq!(target, anchor_wall + 40_000_000);
        // Re-anchor: bytes_since_anchor reset, wall advanced.
        assert_eq!(s.bytes_since_anchor, 0);
        assert_eq!(s.wall_anchor_ns, target);
    }

    #[test]
    fn between_pcrs_interpolate_across_interval() {
        let mut s = TargetState::default();
        // First datagram, PCR=0. wall_anchor = preroll into the future.
        let _ = s.derive_now(0, Some(0), 1316);
        // Second PCR 40 ms later with 50 000 bytes accumulated in between
        // → completes one interval, so prev_interval_{bytes,ns} are seeded.
        s.bytes_since_anchor = 50_000;
        let _ = s.derive_now(0, Some(40 * TICK_PER_MS), 1316);
        assert_eq!(s.observed_rate_bps, 10_000_000); // 50 KB / 40 ms = 10 Mbps (telemetry only)
        assert_eq!(s.prev_interval_bytes, 50_000);
        assert_eq!(s.prev_interval_ns, 40 * 1_000_000);
        let anchor = s.wall_anchor_ns;

        // Non-PCR datagrams now LINEARLY INTERPOLATE across the completed
        // interval instead of all clumping at `wall_anchor` and bursting out
        // together. target = wall_anchor + bytes_since_anchor/prev_interval_bytes × prev_interval_ns.
        // First (1316 bytes): 1316/50000 × 40 ms = 1.0528 ms past the anchor.
        let t1 = s.derive_now(anchor + 1, None, 1316);
        assert_eq!(s.bytes_since_anchor, 1316);
        assert_eq!(t1, anchor + 1316 * 40_000_000 / 50_000);

        // Second (cumulative 2632 bytes): 2632/50000 × 40 ms = 2.1056 ms.
        let t2 = s.derive_now(anchor + 100_000, None, 1316);
        assert_eq!(s.bytes_since_anchor, 2632);
        assert_eq!(t2, anchor + 2632 * 40_000_000 / 50_000);

        // The whole point of the fix: consecutive non-PCR datagrams get
        // strictly-increasing, spread-out targets — NOT the same clumped
        // `wall_anchor` value they had before.
        assert!(t2 > t1, "between-PCR datagrams must spread across the interval, not clump");
        assert!(t1 > anchor, "first non-PCR datagram must be paced past the anchor, not emitted at it");
    }

    /// The PCR wraps every 26.5 h (2^33 × 300 ticks); the wrap is no
    /// discontinuity. The step was a plain u64 difference, so the wrap read
    /// as a backward jump: the classic path reset its pacing anchor to now,
    /// and every path dropped the interval the next datagrams interpolate
    /// across (the servo's and the epoch path's rate measurement too).
    #[test]
    fn a_pcr_wrap_keeps_the_pacing_anchor() {
        let m = crate::engine::ts_parse::PCR_MODULUS_27MHZ;
        let before = m - 20 * TICK_PER_MS;
        let after = 20 * TICK_PER_MS; // 40 ms on, across the wrap
        // Classic.
        let mut s = TargetState::default();
        let _ = s.derive_now(0, Some(before), 1316);
        let anchor = s.wall_anchor_ns;
        s.bytes_since_anchor = 50_000;
        let target = s.derive_now(anchor + 100_000, Some(after), 1316);
        assert_eq!(target, anchor + 40_000_000, "paced on across the wrap");
        assert_eq!((s.prev_interval_bytes, s.prev_interval_ns), (50_000, 40_000_000));
        // Servo: the interval across the wrap is measured.
        let cfg = DejitterConfig::servo();
        let mut v = warmed_servo_state(6_000_000, 1_000_000_000);
        v.pcr_anchor = Some(before);
        v.bytes_since_anchor = 50_000;
        v.derive_target_servo(1_000_000_000, Some(after), 1316, 34, &cfg);
        assert_eq!(v.observed_rate_bps, (3 * 6_000_000 + 10_000_000) / 4);
        // Epoch lock: likewise.
        let (_, mut group, now) = source_timeline();
        group.pcr_27mhz = before;
        let mut e = epoch_state(400, group);
        let _ = e.derive_now(now, Some(before), 1316);
        e.bytes_since_anchor = 50_000;
        let _ = e.derive_now(now + 40_000_000, Some(after), 1316);
        assert_eq!((e.prev_interval_bytes, e.prev_interval_ns), (50_000, 40_000_000));
    }

    #[test]
    fn discontinuity_backwards_resets_anchor() {
        let mut s = TargetState::default();
        let _ = s.derive_now(0, Some(100 * TICK_PER_MS), 1316);
        let now = 5_000_000_000u64;
        // Backwards PCR: restarts here, behind a preroll (the queue is dry).
        let target = s.derive_now(now, Some(50 * TICK_PER_MS), 1316);
        assert_eq!(target, now + PREROLL_NS);
        assert_eq!(s.wall_anchor_ns, now + PREROLL_NS);
        assert_eq!(s.pcr_anchor, Some(50 * TICK_PER_MS));
    }

    #[test]
    fn discontinuity_forward_jump_resets_anchor() {
        let mut s = TargetState::default();
        let _ = s.derive_now(0, Some(TICK_PER_MS), 1316);
        let now = 5_000_000_000u64;
        // 600 ms forward jump > 500 ms threshold.
        let target = s.derive_now(now, Some(601 * TICK_PER_MS), 1316);
        assert_eq!(target, now + PREROLL_NS);
        assert_eq!(s.pcr_anchor, Some(601 * TICK_PER_MS));
    }

    /// A PCR discontinuity must restart pacing from here — both the
    /// `wall_anchor_ns` AND the `last_returned_ns` (the outer monotonic
    /// guard's reference). The discontinuity branch already sets
    /// `wall_anchor`; if we don't ALSO reset `last_returned`,
    /// the outer guard lifts the returned target back to
    /// `last_returned + ε` (= the previously-queued future value), and
    /// keeps the new input's returns at `last_returned + N·ε` until its
    /// own timeline passes that target. Before edge#157 the guard also
    /// moved the anchor there, which was the documented "wire pacer
    /// collapses to ~0.5 Mbps after 4-5 input switches" regression —
    /// the new input paced from that future anchor, every subsequent
    /// natural-paced packet targeted further out, and the wire-emit
    /// channel drowned in drops.
    #[test]
    fn a_discontinuity_restarts_pacing_from_here() {
        let mut s = TargetState::default();
        // Prime the state so `last_returned_ns` is far in the future.
        let _ = s.derive_now(1_000_000_000, Some(0), 1316);
        s.bytes_since_anchor = 100_000;
        let _ = s.derive_now(1_000_000_000, Some(100 * TICK_PER_MS), 1316);
        // Now a discontinuity. now_ns is well BEFORE last_returned (residue
        // queue effect from the previously paced-ahead state).
        let now = s.last_returned_ns - 10_000_000;
        s.last_returned_ns += SECOND;
        // It has waited in the queue longer than the preroll: due one PCR
        // interval (the 100 ms just closed) after the last PCR.
        let pcr = Paced {
            arrival_ns: now - 2 * PREROLL_NS,
            ..just_arrived(now, Some(10 * TICK_PER_MS), 1316)
        };
        let due = s.wall_anchor_ns + 100_000_000;
        let target = s.derive_target(now, pcr);
        // The discontinuity resets last_returned as well, so the outer
        // guard's `raw < last_returned` check uses raw — no fast-forward.
        assert_eq!(target, due);
        assert_eq!(s.wall_anchor_ns, due);
        assert_eq!(s.last_returned_ns, due);
        assert_eq!(s.observed_rate_bps, 0, "discontinuity must clear stale observed rate");
    }

    #[test]
    fn small_forward_jump_under_threshold_keeps_anchor() {
        let mut s = TargetState::default();
        let _ = s.derive_now(0, Some(TICK_PER_MS), 1316);
        let anchor = s.wall_anchor_ns;
        // 400 ms forward — well under the 500 ms discontinuity bound.
        // Use a `now_ns` far enough in the future so the 200 ms
        // lookahead cap doesn't trip (the cap is only meant to catch
        // pacer-runaway scenarios where `wall_anchor` outraces
        // wallclock; here we're emulating the real case where
        // wallclock has caught up to ~PCR time).
        let now = anchor + 350_000_000; // 350 ms past anchor
        let target = s.derive_now(now, Some(401 * TICK_PER_MS), 1316);
        assert_eq!(target, anchor + 400_000_000);
    }

    #[test]
    fn observed_rate_emas_from_inter_pcr_observations() {
        let mut s = TargetState::default();
        // First datagram, PCR.
        let _ = s.derive_now(0, Some(0), 1316);
        // Set bytes_since_anchor directly so the EMA fires on the next
        // PCR (the API has no way to add bytes without arrival, which
        // is the exact reason between-PCR pacing only kicks in after
        // an observation).
        s.bytes_since_anchor = 50_000;
        // Second PCR 40 ms later. Observed = 50 000 B / 40 ms = 10 Mbps.
        let _ = s.derive_now(0, Some(40 * TICK_PER_MS), 1316);
        assert_eq!(s.observed_rate_bps, 10_000_000);

        // Third PCR 40 ms later, observed = 60 000 B / 40 ms = 12 Mbps.
        // EMA: (3*10 + 12) / 4 = 10.5 Mbps.
        s.bytes_since_anchor = 60_000;
        let _ = s.derive_now(0, Some(80 * TICK_PER_MS), 1316);
        assert_eq!(s.observed_rate_bps, 10_500_000);
    }

    #[test]
    fn cold_start_targets_wall_anchor_until_first_inter_pcr_pair() {
        let mut s = TargetState::default();
        // First datagram has PCR — anchors at now+preroll.
        let _ = s.derive_now(0, Some(0), 1316);
        let anchor = s.wall_anchor_ns;
        // Subsequent non-PCR datagrams arrive before the second PCR
        // lands. With no observed rate yet (= 0), they fall back to
        // wall_anchor.max(now) — preserves FIFO order through preroll.
        let now = anchor - 1_000_000; // pretend we're inside preroll
        let target = s.derive_now(now, None, 1316);
        assert_eq!(target, anchor, "cold-start non-PCR must target wall_anchor during preroll");
        let target2 = s.derive_now(now, None, 1316);
        assert_eq!(target2, anchor);

        // After two PCRs land, the EMA seeds and interpolation activates.
        s.bytes_since_anchor = 50_000;
        let _ = s.derive_now(now, Some(40 * TICK_PER_MS), 1316);
        assert!(s.observed_rate_bps > 0);
        // Now an interval is complete, so non-PCR datagrams interpolate
        // across it (spread) instead of clumping at wall_anchor:
        // wall_anchor + 1316/50000 × 40 ms.
        let wa = s.wall_anchor_ns;
        let post = s.derive_now(now + 1, None, 1316);
        assert_eq!(post, wa + 1316 * 40_000_000 / 50_000);
    }

    #[test]
    fn cold_start_after_preroll_targets_now() {
        // Same as above but `now_ns` is past `wall_anchor`. The fallback
        // `wall_anchor.max(now_ns)` should return now to keep emit
        // current with real time once preroll is over.
        let mut s = TargetState::default();
        let _ = s.derive_now(0, Some(0), 1316);
        let after_preroll = s.wall_anchor_ns + 1_000_000_000;
        let target = s.derive_now(after_preroll, None, 1316);
        assert_eq!(target, after_preroll);
    }

    #[test]
    fn monotonic_now_advances() {
        let a = monotonic_now_ns();
        std::thread::sleep(Duration::from_millis(2));
        let b = monotonic_now_ns();
        assert!(b > a);
        assert!(b - a >= 1_000_000); // ≥ 1 ms
    }

    #[test]
    fn sleep_until_monotonic_returns_at_or_after_target() {
        let target = monotonic_now_ns() + 2_000_000; // +2 ms
        sleep_until_monotonic_ns(target);
        let after = monotonic_now_ns();
        assert!(after >= target, "after={} target={}", after, target);
    }

    /// End-to-end smoke: spawn the emitter, push three TS datagrams,
    /// observe monotonic emit pacing. UDP send target is loopback :0
    /// (kernel allocated port that no one's listening on — kernel
    /// still drops the datagram cleanly without erroring on
    /// Linux/macOS).
    #[test]
    fn emitter_paces_and_sends_pcr_anchor() {
        use std::net::Ipv4Addr;
        let bind = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let dest = bind.local_addr().unwrap();
        let send = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        send.set_nonblocking(false).unwrap();

        let stats = Arc::new(OutputStatsAccumulator::new(
            "test".to_string(),
            "test".to_string(),
            "udp".to_string(),
        ));
        let cancel = CancellationToken::new();
        let tx = spawn_wire_emitter(
            "test".to_string(),
            send,
            dest,
            AnchorSource::Pcr,
            WirePacingClass::Lossless,
            EgressPacingMode::Forward,
            None,
            None, // epoch_lock: raster-anchored, N/A
            stats.clone(),
            cancel.clone(),
        );

        let mut bytes = vec![0u8; 1316];
        // Build a TS packet with PCR so first_pcr_in_ts_buffer finds it.
        bytes[0] = 0x47; // sync
        bytes[3] = 0x20; // adaptation-field only, no payload
        bytes[4] = 7; // af_len
        bytes[5] = 0x10; // PCR flag
        // PCR base = 0 → emit at first wall_anchor.
        for _ in 0..3 {
            tx.try_send(WireDatagram {
                bytes: Bytes::from(bytes.clone()),
                recv_time_us: 0,
                enqueue_us: 0,
                target_tx_time_ns: None,
                ts_offset: 0,
            })
            .unwrap();
        }
        drop(tx);

        // Wait for emitter to drain past PREROLL_NS + a margin.
        std::thread::sleep(Duration::from_millis(200));
        cancel.cancel();

        let sent = stats.packets_sent.load(Ordering::Relaxed);
        assert!(sent >= 1, "expected at least one packet sent, got {}", sent);
    }

    /// St2110Raster anchor: caller-supplied target_tx_time_ns drives
    /// emission. PCR parsing is skipped.
    #[test]
    fn emitter_honours_st2110_raster_target() {
        use std::net::Ipv4Addr;
        let bind = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let dest = bind.local_addr().unwrap();
        let send = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        send.set_nonblocking(false).unwrap();

        let stats = Arc::new(OutputStatsAccumulator::new(
            "test-2110".to_string(),
            "test-2110".to_string(),
            "st2110_20".to_string(),
        ));
        let cancel = CancellationToken::new();
        let tx = spawn_wire_emitter(
            "test-2110".to_string(),
            send,
            dest,
            AnchorSource::St2110Raster,
            WirePacingClass::EtfEligible,
            EgressPacingMode::Forward,
            None,
            None, // epoch_lock: raster-anchored, N/A
            stats.clone(),
            cancel.clone(),
        );

        let now = monotonic_now_ns();
        for i in 0..3 {
            tx.try_send(WireDatagram {
                bytes: Bytes::from_static(b"st2110-raster-test"),
                recv_time_us: 0,
                enqueue_us: 0,
                target_tx_time_ns: Some(now + i * 100_000),
                ts_offset: 0,
            })
            .unwrap();
        }
        drop(tx);

        std::thread::sleep(Duration::from_millis(50));
        cancel.cancel();
        let sent = stats.packets_sent.load(Ordering::Relaxed);
        assert_eq!(sent, 3);
    }

    /// Regression — RTP outputs prepend a 12-byte header before the TS
    /// stream. Before the `ts_offset` field landed, `wire_emit`'s PCR
    /// scan walked the buffer from byte 0 and never found a `0x47`
    /// sync at any 188-byte boundary; PCR-pacing therefore never fired
    /// and RTP outputs collapsed to producer cadence. This test pins
    /// the contract: scanning at `ts_offset` recovers the same PCR an
    /// equivalent raw-TS datagram would have produced.
    #[test]
    fn pcr_extracted_from_rtp_wrapped_datagram() {
        let pcr_27mhz: u64 = 1_234_567 * 300; // arbitrary 27 MHz value
        let mut ts = vec![0u8; 188];
        ts[0] = 0x47;
        ts[1] = 0x01; // PID upper 5 bits = 0, then 0x100
        ts[2] = 0x00;
        ts[3] = 0x20; // adaptation-field only
        ts[4] = 7;    // af_len
        ts[5] = 0x10; // PCR flag set
        let base = pcr_27mhz / 300;
        let ext = pcr_27mhz % 300;
        ts[6]  = ((base >> 25) & 0xFF) as u8;
        ts[7]  = ((base >> 17) & 0xFF) as u8;
        ts[8]  = ((base >> 9) & 0xFF) as u8;
        ts[9]  = ((base >> 1) & 0xFF) as u8;
        ts[10] = (((base & 0x01) << 7) as u8) | 0x7E | (((ext >> 8) & 0x01) as u8);
        ts[11] = (ext & 0xFF) as u8;
        // Sanity: extract_pcr on the raw 188 should round-trip.
        assert_eq!(
            crate::engine::ts_parse::extract_pcr(&ts),
            Some(pcr_27mhz),
            "fixture extract_pcr round-trip failed"
        );

        // Build the exact buffer shape output_rtp.rs hands to wire_emit.
        let mut buf = vec![0u8; 12]; // RTP header bytes (content irrelevant)
        buf[0] = 0x80; // RTP V=2, P=0, X=0, CC=0
        buf[1] = 33;   // PT = MP2T
        buf.extend_from_slice(&ts);

        let dg = WireDatagram {
            bytes: Bytes::from(buf),
            recv_time_us: 0,
            enqueue_us: 0,
            target_tx_time_ns: None,
            ts_offset: 12,
        };

        // Mirror the exact slice expression used by run_emitter.
        let off = dg.ts_offset.min(dg.bytes.len());
        let found = crate::engine::ts_parse::first_pcr_in_ts_buffer_pid(
            &dg.bytes[off..],
            None,
        );
        assert_eq!(
            found.map(|(p, _pid)| p),
            Some(pcr_27mhz),
            "PCR scan must recover the source PCR through the RTP-header offset; \
             the previous code scanned from byte 0 and silently returned None, \
             collapsing every RTP output to producer cadence"
        );

        // And confirm the broken pre-fix path: scanning the whole buffer
        // (offset 0) misses the PCR — that's the regression we just
        // fixed. Document it here so a future change that restores
        // offset-0 scanning is caught immediately.
        let broken = crate::engine::ts_parse::first_pcr_in_ts_buffer_pid(
            &dg.bytes[..],
            None,
        );
        assert!(
            broken.is_none(),
            "control: scanning the RTP-wrapped buffer from byte 0 must \
             miss the PCR (this is what justified the ts_offset field); \
             if this assertion ever fails the fixture has changed"
        );
    }

    // ── Epoch-locked egress ─────────────────────────────────────────────

    /// A `TargetState` with epoch lock armed at `offset_ms`, under a
    /// group-shared anchor.
    ///
    /// Skew is pinned to zero and the refresh timer parked, so the harness
    /// can treat TAI and realtime as one domain — without that these tests
    /// would depend on whether the build host has leap-second data loaded
    /// (a 37 s difference).
    fn epoch_state(offset_ms: u64, anchor: crate::engine::epoch_lock::SourceAnchor) -> TargetState {
        TargetState {
            epoch_offset_ns: Some(offset_ms * 1_000_000),
            epoch_anchor: Some(anchor),
            epoch_tai_skew_ns: 0,
            epoch_skew_refresh_at_ns: u64::MAX,
            ..TargetState::default()
        }
    }

    /// A source timeline: an arbitrary free-running PCR (the realistic
    /// case — a contribution encoder's PCR has no relationship to the UNIX
    /// epoch), plus the group anchor that labels it, plus "now".
    fn source_timeline() -> (u64, crate::engine::epoch_lock::SourceAnchor, u64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is after the UNIX epoch")
            .as_nanos();
        // Deliberately unrelated to wall time — inverting this with the
        // closed form would land ~hours away.
        let pcr_now = 4_242_424_242u64;
        let anchor = crate::engine::epoch_lock::SourceAnchor {
            pcr_27mhz: pcr_now,
            unix_ns: now as i128,
            generation: 1,
            effective_from_pcr: None,
        };
        (pcr_now, anchor, now as u64)
    }

    fn pcr_plus_ms(pcr: u64, ms: i64) -> u64 {
        let d = ms * 27_000;
        ((pcr as i128 + d as i128)
            .rem_euclid(crate::engine::epoch_lock::PCR_MODULUS_27MHZ as i128)) as u64
    }

    /// **The property the whole feature exists for**, asserted through the
    /// production entry point.
    ///
    /// Two nodes whose emitters are at completely different phases — they
    /// started at different times and their ingest paths differ by 300 ms —
    /// must derive the *same* release instant for the same content.
    ///
    /// Deliberately `derive_target`, not `derive_target_raw`. Every epoch
    /// test in PR #83 called the raw inner function, which is the one entry
    /// point production never uses: `derive_target_paced` -> `derive_target`
    /// is the only path for `egress_pacing: "pcr"`. That single omission is
    /// why a 200 ms ceiling that truncated every target above it shipped
    /// unexamined.
    #[test]
    fn two_nodes_derive_the_same_release_instant_through_the_production_path() {
        let (pcr_now, anchor, now) = source_timeline();
        // 400 ms of offset: comfortably above the 80 ms PCR pre-roll and
        // well inside the residence cap.
        let mut node_a = epoch_state(400, anchor);
        let mut node_b = epoch_state(400, anchor);

        // Node A's emitter dequeues this content 20 ms after the anchor
        // instant; node B's is 300 ms behind it on a slower path.
        let pcr = pcr_plus_ms(pcr_now, 0);
        let t_a = node_a.derive_now(now + 20_000_000, Some(pcr), 1316);
        let t_b = node_b.derive_now(now + 320_000_000, Some(pcr), 1316);

        assert_eq!(
            t_a, t_b,
            "same content + same anchor must give the same instant, whatever \
             each node's own phase is"
        );
        // And that instant is the anchor plus the operator's offset.
        assert_eq!(t_a, now + 400_000_000);
        assert_eq!(node_a.epoch_deficit_ns, 0);
        assert_eq!(node_b.epoch_deficit_ns, 0);
        assert_eq!(node_a.epoch_clamped, 0, "target must survive the ceiling");
        assert_eq!(node_b.epoch_clamped, 0);
    }

    /// The ceiling must not truncate a legitimate epoch target. This is the
    /// regression test for the defect that made PR #83 a no-op above
    /// ~200 ms of offset while reporting `deficit = 0`.
    #[test]
    fn the_future_ceiling_does_not_truncate_an_epoch_target() {
        for offset_ms in [150u64, 250, 400, 600, 800] {
            let (pcr_now, anchor, now) = source_timeline();
            let mut s = epoch_state(offset_ms, anchor);
            let t = s.derive_now(now, Some(pcr_now), 1316);
            assert_eq!(
                t,
                now + offset_ms * 1_000_000,
                "offset {offset_ms} ms was truncated by the lookahead ceiling"
            );
            assert_eq!(s.epoch_clamped, 0, "offset {offset_ms} ms hit the ceiling");
        }
    }

    /// A node that cannot meet the offset emits immediately and *says so*.
    /// Both nodes still name the same instant; they differ only in ability
    /// to meet it.
    #[test]
    fn epoch_reports_a_deficit_when_the_offset_cannot_be_met() {
        let (pcr_now, anchor, now) = source_timeline();
        let mut s = epoch_state(200, anchor);
        // Content arrives at the emitter 500 ms after its anchor instant,
        // against a 200 ms budget.
        let t = s.derive_now(now + 500_000_000, Some(pcr_now), 1316);
        assert_eq!(t, now + 500_000_000, "a missed target must emit immediately");
        assert!(s.epoch_engaged);
        let deficit_ms = s.epoch_deficit_ns / 1_000_000;
        assert!(
            (290..=310).contains(&deficit_ms),
            "expected a ~300 ms deficit, got {deficit_ms} ms"
        );
    }

    /// A PCR with no relationship to the group timeline must take the
    /// output OFF the analytic anchor rather than pace it off a garbage
    /// instant — and must be re-enterable, so a transient does not disable
    /// alignment for the life of the flow.
    #[test]
    fn implausible_pcr_disengages_and_then_recovers() {
        let (pcr_now, anchor, now) = source_timeline();
        let mut s = epoch_state(400, anchor);
        let good = s.derive_now(now, Some(pcr_now), 1316);
        assert_eq!(good, now + 400_000_000);
        assert!(!s.epoch_disengaged);

        // A foreign PCR — an hour off the group timeline.
        let foreign = pcr_plus_ms(pcr_now, 3_600_000);
        for _ in 0..EPOCH_DISENGAGE_AFTER {
            let _ = s.derive_now(now, Some(foreign), 1316);
        }
        assert!(s.epoch_disengaged, "must disengage on sustained implausibility");
        assert!(!s.epoch_engaged, "telemetry must stop claiming alignment");
        assert!(s.epoch_implausible >= EPOCH_DISENGAGE_AFTER as u64);

        // Recovery: enough consecutive good derivations re-engages it.
        let mut t = now;
        for i in 0..EPOCH_REENGAGE_AFTER {
            t = now + (i as u64 + 1) * 40_000_000;
            let _ = s.derive_now(t, Some(pcr_plus_ms(pcr_now, 40 * (i as i64 + 1))), 1316);
        }
        assert!(!s.epoch_disengaged, "must re-engage once the source is sane again");
        let _ = t;
    }

    /// A re-mint must land on the same *packet* on every member, not at the
    /// same moment on each member's own clock — otherwise the switch opens
    /// a divergence window equal to the whole anchor step.
    #[test]
    fn a_remint_takes_effect_on_a_content_coordinate() {
        let (pcr_now, anchor, now) = source_timeline();
        let mut s = epoch_state(400, anchor);
        let _ = s.derive_now(now, Some(pcr_now), 1316);

        // New anchor, shifted 50 ms later, effective from 1 s of source time.
        let trigger = pcr_plus_ms(pcr_now, 1_000);
        s.epoch_pending_anchor = Some(crate::engine::epoch_lock::SourceAnchor {
            pcr_27mhz: anchor.pcr_27mhz,
            unix_ns: anchor.unix_ns + 50_000_000,
            generation: 2,
            effective_from_pcr: Some(trigger),
        });

        // Before the trigger: still on generation 1.
        let before = s.derive_now(now + 500_000_000, Some(pcr_plus_ms(pcr_now, 500)), 1316);
        assert_eq!(before, now + 900_000_000, "old anchor still in force");
        assert_eq!(s.epoch_anchor.unwrap().generation, 1);

        // At the trigger: generation 2, and the 50 ms step is applied.
        let after = s.derive_now(now + 1_000_000_000, Some(trigger), 1316);
        assert_eq!(s.epoch_anchor.unwrap().generation, 2);
        assert_eq!(after, now + 1_000_000_000 + 400_000_000 + 50_000_000);
    }

    /// Under epoch lock a PCR discontinuity is not a special case — the
    /// target depends only on the PCR in hand — so both members compute the
    /// *same* new instant. Note this asserts the opposite of PR #83's test
    /// of the same name, which only checked that the relative "reset to
    /// now" branch was avoided, and did so through the raw path.
    ///
    /// Also pins the operational consequence, which is easy to miss: after
    /// a **backward** source discontinuity the group anchor still labels
    /// the old timeline, so the content is "late" by the size of the step
    /// and every member falls into deficit and emits on arrival. Members
    /// still agree on the target; they are all simply unable to meet it.
    /// Recovering alignment needs a manager re-mint, not a longer offset.
    #[test]
    fn a_source_discontinuity_is_followed_identically_by_both_nodes() {
        let (pcr_now, anchor, now) = source_timeline();
        let mut a = epoch_state(400, anchor);
        let mut b = epoch_state(400, anchor);
        let _ = a.derive_now(now, Some(pcr_now), 1316);
        let _ = b.derive_now(now + 250_000_000, Some(pcr_now), 1316);

        // A forward step inside the offset budget is followed exactly.
        let stepped = pcr_plus_ms(pcr_now, 120);
        let now_a = now + 40_000_000;
        let now_b = now + 290_000_000;
        let t_a = a.derive_now(now_a, Some(stepped), 1316);
        let t_b = b.derive_now(now_b, Some(stepped), 1316);
        assert_eq!(t_a, t_b, "both members must land on the same new instant");
        assert_eq!(t_a, now + 120_000_000 + 400_000_000);

        // A large backward step: the anchor now labels a stale timeline, so
        // both members are in deficit and release on arrival — at their own
        // phase, because that is what "cannot meet the target" means.
        let restarted = pcr_plus_ms(pcr_now, -10_000);
        let e_a = a.derive_now(now_a, Some(restarted), 1316);
        let e_b = b.derive_now(now_b, Some(restarted), 1316);
        assert_eq!(e_a, now_a, "deficit releases on arrival");
        assert_eq!(e_b, now_b);
        // The agreed target is still identical — recover it from each
        // node's own reported shortfall.
        let target_a = now_a as i128 - a.epoch_deficit_ns as i128;
        let target_b = now_b as i128 - b.epoch_deficit_ns as i128;
        assert_eq!(
            target_a, target_b,
            "members must still agree on the instant, even when neither can meet it"
        );
        assert!(a.epoch_deficit_ns > 9_000_000_000, "deficit reflects the 10 s step");
    }

    /// Epoch lock off must leave the existing pacing byte-for-byte
    /// unchanged — the classic path is load-bearing for every output that
    /// does not opt in.
    #[test]
    fn epoch_disabled_leaves_classic_anchoring_untouched() {
        let mut classic = TargetState::default();
        let mut also_classic = TargetState {
            epoch_offset_ns: None,
            ..TargetState::default()
        };
        let now = 1_000_000_000u64;
        for (i, pcr) in [900_000u64, 1_800_000, 2_700_000].iter().enumerate() {
            let step = now + i as u64 * 33_000_000;
            assert_eq!(
                classic.derive_now(step, Some(*pcr), 1316),
                also_classic.derive_now(step, Some(*pcr), 1316),
            );
        }
        assert!(!classic.epoch_engaged);
        assert_eq!(classic.epoch_deficit_ns, 0);
    }

    /// A published withdrawal takes the emitter off the group timeline and
    /// back onto the closed form, without restarting the output.
    ///
    /// This is the half that makes a manager re-mint real: while armed, a
    /// member publishes no mint observation, so the manager cannot derive a
    /// fresh anchor until every member has been disarmed.
    #[test]
    fn a_published_withdrawal_drops_the_group_anchor() {
        use crate::engine::epoch_lock::{EpochAnchorCell, DISARM_GENERATION};

        let (pcr_now, anchor, now) = source_timeline();
        let cell = Arc::new(EpochAnchorCell::new());
        cell.store(anchor);

        let mut state = TargetState {
            epoch_anchor_cell: Some(cell.clone()),
            ..epoch_state(400, anchor)
        };

        // Armed: the target is the anchored one, i.e. a pure function of
        // (pcr, anchor) with no local clock in it.
        let armed = state.epoch_anchor_ns(pcr_now, now).expect("armed target");
        assert_eq!(state.epoch_anchor.map(|a| a.generation), Some(1));
        assert_eq!(
            armed as i128,
            crate::engine::epoch_lock::target_tai_ns_anchored(pcr_now, 0, 400_000_000, &anchor),
            "armed egress rides the group anchor"
        );

        // Withdraw.
        cell.store_disarm();
        let _ = state.epoch_anchor_ns(pcr_now, now);
        assert!(
            state.epoch_anchor.is_none() && state.epoch_pending_anchor.is_none(),
            "the withdrawal must clear both the live and the staged anchor"
        );

        // Idempotent — a level-triggered cell re-reads the same withdrawal
        // on every subsequent datagram and must not thrash.
        let _ = state.epoch_anchor_ns(pcr_now, now);
        assert!(state.epoch_anchor.is_none());
        assert_eq!(
            cell.load().map(|a| a.generation),
            Some(DISARM_GENERATION),
            "the withdrawal stays published; it is not consumed by being read"
        );

        // A fresh anchor after a withdrawal is adopted normally.
        let regen = crate::engine::epoch_lock::SourceAnchor {
            generation: 2,
            ..anchor
        };
        cell.store(regen);
        let _ = state.epoch_anchor_ns(pcr_now, now);
        assert_eq!(state.epoch_anchor.map(|a| a.generation), Some(2));
    }

    // ── Egress de-jitter: residence-cap shed (Phase 1) ──────────────────

    /// Build a connected wire channel pre-filled with `n` datagrams so the
    /// shared depth counter reads `n` — mirrors the real spawn-time wiring.
    fn filled_wire_channel(n: usize) -> (WireTxHandle, WireTxReceiver) {
        let (tx_raw, rx_raw) = sync_channel::<WireDatagram>(WIRE_CHANNEL_CAP);
        let depth = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tx = WireTxHandle {
            tx: tx_raw,
            depth: Arc::clone(&depth),
        };
        let rx = WireTxReceiver::new(rx_raw, depth);
        for _ in 0..n {
            tx.try_send(WireDatagram {
                bytes: Bytes::from_static(&[0u8; 188]),
                recv_time_us: 0,
                enqueue_us: 0,
                target_tx_time_ns: None,
                ts_offset: 0,
            })
            .expect("channel has capacity for the test fill");
        }
        assert_eq!(tx.depth.load(Ordering::Relaxed), n);
        (tx, rx)
    }

    #[test]
    fn shed_drains_backlog_down_to_floor_and_reanchors() {
        // 100 datagrams queued, drain floor 32: the caller already pulled the
        // anchor (counts as 1), then we drop 100 → 32 = 68 more = 69 total,
        // leaving exactly `floor` in the channel.
        let (tx, mut rx) = filled_wire_channel(100);
        // Simulate a runaway: pacing anchored far in the future.
        let mut state = TargetState {
            initialised: true,
            ..Default::default()
        };
        state.pcr_anchor = Some(123_456);
        state.bytes_since_anchor = 9_999;
        state.last_returned_ns = 50_000_000_000;
        let now_ns = 1_000_000_000;

        let shed = shed_stale_backlog(&mut state, &mut rx, 32, now_ns);

        assert_eq!(shed, 69, "1 anchor + (100-32) drained");
        assert_eq!(
            tx.depth.load(Ordering::Relaxed),
            32,
            "channel drained to the floor, not emptied"
        );
        // Re-anchored exactly like a PCR discontinuity reset.
        assert!(!state.initialised, "next datagram takes the cold-start path");
        assert_eq!(state.pcr_anchor, None);
        assert_eq!(state.bytes_since_anchor, 0);
        assert_eq!(
            state.last_returned_ns, now_ns,
            "last_returned reset so the ordering floor can't hold the fresh \
             anchor at the stale future target"
        );
    }

    #[test]
    fn shed_with_floor_zero_empties_channel() {
        let (tx, mut rx) = filled_wire_channel(50);
        let mut state = TargetState::default();
        let shed = shed_stale_backlog(&mut state, &mut rx, 0, 7);
        assert_eq!(shed, 51, "1 anchor + all 50 drained");
        assert_eq!(tx.depth.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn shed_below_floor_only_drops_the_anchor() {
        // Depth already at/under the floor: nothing to drain, only the anchor
        // datagram (already pulled by the caller) is shed; the buffer the
        // receiver still needs is left intact.
        let (tx, mut rx) = filled_wire_channel(10);
        let mut state = TargetState::default();
        let shed = shed_stale_backlog(&mut state, &mut rx, 32, 7);
        assert_eq!(shed, 1, "floor not reached → only the anchor is shed");
        assert_eq!(tx.depth.load(Ordering::Relaxed), 10, "backlog untouched");
        assert!(!state.initialised, "still re-anchors even with no drain");
    }

    #[test]
    fn dejitter_policy_matches_pacing_class() {
        // The spawn-time derivation: compressed gets the cap, ST 2110 doesn't.
        assert!(DejitterConfig::servo().enabled);
        assert!(!DejitterConfig::disabled().enabled);
        assert!(!DejitterConfig::default().enabled);
        // Residence cap default raised to 1000 ms (must clear the 200 ms servo
        // lookahead + the contribution burst envelope so the cap is a runaway
        // bound, not a normal-operation shedder).
        assert_eq!(DejitterConfig::servo().shed_residence_us(), 1_000_000);
        // Default pacer is FORWARD-cadence (no re-pacing; receiver re-clocks);
        // open-loop PCR-delta and the rate servo are both opt-in via the
        // per-output `egress_pacing` config field.
        let def = DejitterConfig::lossless(EgressPacingMode::default(), None);
        assert!(def.forward_cadence, "compressed default = forward cadence");
        assert!(!def.use_servo);
        let pcr = DejitterConfig::lossless(EgressPacingMode::Pcr, None);
        assert!(!pcr.forward_cadence && !pcr.use_servo, "pcr = open-loop");
        assert!(DejitterConfig::servo().use_servo, "test helper forces servo on");
        assert!(!DejitterConfig::servo().forward_cadence, "servo helper not forward");
        // Forward mode dispatches to emit-now (no re-pace), regardless of PCR.
        let mut s = warmed_servo_state(6_000_000, 1_000_000_000);
        let fwd = DejitterConfig::lossless(EgressPacingMode::Forward, None);
        assert_eq!(
            s.derive_target_paced(2_000_000_000, just_arrived(2_000_000_000, Some(900_000), 1316), 50, &fwd),
            2_000_000_000,
            "forward cadence emits at now, not a re-paced target"
        );
    }

    // ── Egress de-jitter: release-rate servo (Phase 2) ──────────────────

    /// A warmed servo state: rate already recovered, leaky-bucket cursor at
    /// `last_returned_ns`. Mirrors steady-state after a few inter-PCR pairs.
    fn warmed_servo_state(rate_bps: u64, last_returned_ns: u64) -> TargetState {
        TargetState {
            observed_rate_bps: rate_bps,
            initialised: true,
            pcr_anchor: Some(1_000_000),
            last_returned_ns,
            ..Default::default()
        }
    }

    #[test]
    fn servo_pacing_responds_to_buffer_fill() {
        // Over setpoint → release faster (shorter interval); under setpoint →
        // slower. This IS the feedback the open-loop pacer lacked.
        let cfg = DejitterConfig::servo();
        let bytes = 1316;
        let now = 1_000_000_000;
        let mut mid = warmed_servo_state(6_000_000, now);
        let int_mid = mid.derive_target_servo(now, None, bytes, 34, &cfg) - now;
        let mut hi = warmed_servo_state(6_000_000, now);
        let int_hi = hi.derive_target_servo(now, None, bytes, 340, &cfg) - now;
        let mut lo = warmed_servo_state(6_000_000, now);
        let int_lo = lo.derive_target_servo(now, None, bytes, 5, &cfg) - now;
        assert!(int_hi < int_mid, "buffer over setpoint must drain faster");
        assert!(int_lo > int_mid, "buffer under setpoint must slow down");
    }

    #[test]
    fn servo_rate_authority_is_bounded() {
        // No matter how full or empty, the trim stays within ±authority
        // (default ±5 %) — the induced PCR_OJ must stay inside the receiver
        // T-STD. A bounded trim is what makes the runaway impossible:
        // sustained overflow can't push release past +5 %, so a burst beyond
        // that is handled by the residence-cap shed, not by unbounded speedup.
        let cfg = DejitterConfig::servo();
        let bytes = 1316;
        // Pathologically full → release capped at nominal · 1.05.
        let mut full = warmed_servo_state(6_000_000, 0);
        let t_full = full.derive_target_servo(0, None, bytes, 1_000_000, &cfg);
        let min_interval = bytes as u64 * 8_000_000_000 / (6_000_000 * 1050 / 1000);
        assert_eq!(t_full, min_interval, "+authority bound (fastest release)");
        // Empty → release floored at nominal · 0.95.
        let mut empty = warmed_servo_state(6_000_000, 2_000_000_000);
        let t_empty = empty.derive_target_servo(2_000_000_000, None, bytes, 0, &cfg);
        let max_interval = bytes as u64 * 8_000_000_000 / (6_000_000 * 950 / 1000);
        assert_eq!(
            t_empty - 2_000_000_000,
            max_interval,
            "-authority bound (slowest release)"
        );
    }

    #[test]
    fn servo_holds_nominal_rate_at_setpoint_no_drift() {
        // The crux: with the buffer held at setpoint, the servo paces at the
        // recovered nominal rate with NO accumulating drift — a steady source
        // offset is absorbed by the trim, not integrated into latency. 100
        // datagrams at depth≈setpoint must land within 1 % of the ideal span.
        let cfg = DejitterConfig::servo();
        let bytes = 1316u64;
        let nominal = 6_000_000u64;
        let mut s = warmed_servo_state(nominal, 0);
        let mut last = 0u64;
        for _ in 0..100 {
            // now=0 so the underflow floor never clamps (targets grow freely).
            last = s.derive_target_servo(0, None, bytes as usize, 34, &cfg);
        }
        let ideal = 100 * bytes * 8_000_000_000 / nominal;
        let diff = (last as i64 - ideal as i64).abs();
        assert!(
            diff < ideal as i64 / 100,
            "paced span {last} drifted from ideal {ideal} by {diff} (> 1%)"
        );
    }

    #[test]
    fn servo_cold_start_seeds_cushion_and_drain_floors() {
        let cfg = DejitterConfig::lossless(EgressPacingMode::Servo, Some(60)); // de-jitter mode, 60 ms
        let cushion_ns = 60_000_000u64;
        // Cold start → BUILD the cushion: hold the first datagram one setpoint
        // into the future so a bursty source's arrival jitter is absorbed.
        // (The old code seeded at `now`, so no cushion ever formed and the
        // output tracked the bursty arrival — the de-jitter gap.)
        let mut cold = TargetState::default();
        let t0 = cold.derive_target_servo(5_000, Some(1000), 1316, 0, &cfg);
        assert_eq!(t0, 5_000 + cushion_ns, "first datagram held one cushion");
        assert_eq!(cold.last_returned_ns, 5_000 + cushion_ns);
        assert!(cold.initialised);
        assert_eq!(cold.pcr_anchor, Some(1000));
        // Genuine underrun (fell a full 4 s behind the cursor) → floor to now,
        // never the past.
        let mut behind = warmed_servo_state(6_000_000, 1_000_000_000);
        let t1 = behind.derive_target_servo(5_000_000_000, None, 1316, 0, &cfg);
        assert_eq!(t1, 5_000_000_000, "target floored to now, not the past");
        assert_eq!(behind.last_returned_ns, 5_000_000_000);
    }

    #[test]
    fn servo_discontinuity_preserves_cushion_and_rate() {
        // Input switch / loop seam: source PCR jumps. The wallclock leaky
        // bucket must KEEP its cushion (cursor stays ahead of now) — it must
        // NOT collapse to `now`, which dumped the de-jitter buffer at every
        // loop seam in the old code (the steady-state jitter the user saw).
        // The rate is preserved; only the rate MEASUREMENT re-anchors.
        let cfg = DejitterConfig::lossless(EgressPacingMode::Servo, Some(60));
        let now = 2_000_000_000u64;
        // Steady state: cursor held one cushion (60 ms) ahead of now.
        let mut s = warmed_servo_state(6_000_000, now + 60_000_000);
        let t = s.derive_target_servo(now, Some(500_000), 1316, 60, &cfg);
        assert!(t > now, "cushion preserved across the seam (not collapsed to now)");
        assert!(t >= now + 60_000_000, "target still ~one cushion ahead");
        assert_eq!(s.observed_rate_bps, 6_000_000, "rate preserved across seam");
        assert_eq!(s.pcr_anchor, Some(500_000), "rate measurement re-anchored");
    }

    #[test]
    fn servo_holds_cushion_across_a_burst() {
        // The crux property the old emit-on-arrival servo lacked: a bursty
        // arrival (many datagrams handed at the same `now`) must be metered
        // out into the future cushion paced to the recovered rate, NOT dumped
        // at `now`. That is what turns ~130 ms input jitter into a smooth
        // output.
        let cfg = DejitterConfig::lossless(EgressPacingMode::Servo, Some(60));
        let bytes = 1316usize;
        let now = 1_000_000_000u64;
        let mut s = TargetState::default();
        s.derive_target_servo(now, Some(0), bytes, 0, &cfg); // cold → seed cushion
        // Second PCR 40 ms later recovers a rate.
        s.derive_target_servo(now, Some(40 * 27_000), bytes, 0, &cfg);
        assert!(s.observed_rate_bps > 0, "rate recovered from the 40 ms PCR gap");
        // Hand 20 datagrams in an instantaneous burst (same `now`).
        let mut prev = 0u64;
        let mut all_future = true;
        for _ in 0..20 {
            let t = s.derive_target_servo(now, None, bytes, 10, &cfg);
            if t <= now {
                all_future = false;
            }
            assert!(t >= prev, "targets monotonic");
            prev = t;
        }
        assert!(all_future, "burst metered into the future cushion, not dumped at now");
        assert!(prev > now, "cursor stays ahead of now (cushion held)");
    }

    #[test]
    fn servo_default_no_egress_buffer_is_legacy_emit_asap() {
        // ZERO-REGRESSION GUARANTEE: with egress_buffer_ms UNSET (plain servo()),
        // seed_cushion is false → cold start AND discontinuity emit ASAP at
        // `now`, byte-for-byte the pre-fix behaviour. The de-jitter cushion is
        // strictly opt-in via egress_buffer_ms — a default deploy adds no
        // latency and changes nothing.
        let cfg = DejitterConfig::servo();
        assert!(!cfg.seed_cushion, "default servo must NOT seed a cushion");
        let mut cold = TargetState::default();
        assert_eq!(
            cold.derive_target_servo(5_000, Some(1000), 1316, 0, &cfg),
            5_000,
            "default cold start emits ASAP (no cushion)"
        );
        let mut s = warmed_servo_state(6_000_000, 1_000_000_000);
        assert_eq!(
            s.derive_target_servo(2_000_000_000, Some(500_000), 1316, 50, &cfg),
            2_000_000_000,
            "default discontinuity emits ASAP at now"
        );
        assert_eq!(s.observed_rate_bps, 6_000_000, "rate preserved across seam");
        // Opt-in path flips the flag.
        assert!(DejitterConfig::lossless(EgressPacingMode::Servo, Some(120)).seed_cushion);
    }

    #[test]
    fn servo_target_is_capped_at_max_future_lookahead() {
        // The servo's target must be bounded like derive_target — else a
        // sustained source overrun walks the clock_nanosleep wake time
        // arbitrarily far ahead, parking datagrams in the queue. Cursor
        // parked 10 s in the future → next target must clamp to now+lookahead.
        let cfg = DejitterConfig::lossless(EgressPacingMode::Servo, Some(60));
        let now = 1_000_000_000u64;
        let mut s = warmed_servo_state(6_000_000, now + 10_000_000_000);
        let t = s.derive_target_servo(now, None, 1316, 34, &cfg);
        assert_eq!(
            t,
            now + MAX_FUTURE_LOOKAHEAD_NS,
            "servo target must clamp to now + MAX_FUTURE_LOOKAHEAD_NS"
        );
        assert_eq!(s.last_returned_ns, t, "cursor stored at the capped value");
    }

    #[test]
    fn paced_dispatch_routes_by_enabled_flag() {
        // disabled → byte-identical to the open-loop derive_target (ST 2110
        // path untouched). enabled → the servo (different value).
        let now = 1_000_000_000;
        let mut a = TargetState::default();
        let mut b = TargetState::default();
        let raw = a.derive_now(now, Some(900_000), 1316);
        let disabled =
            b.derive_target_paced(now, just_arrived(now, Some(900_000), 1316), 0, &DejitterConfig::disabled());
        assert_eq!(raw, disabled, "disabled dispatch must equal derive_target");
        // Both fresh states warmed identically, servo path diverges from raw.
        let mut c = warmed_servo_state(6_000_000, now);
        let servo = c.derive_target_paced(now, just_arrived(now, None, 1316), 200, &DejitterConfig::servo());
        assert!(servo >= now, "servo target is sane");
    }

    // ── edge#157: the ordering floor never moves the pacing anchor ───────
    //
    // `derive_target`'s ordering floor used to write the floored instant
    // into `wall_anchor_ns`. On the clock_nanosleep tier it only fires on a
    // target already in the past, so every late wake was folded into the
    // anchor for good: `egress_pacing: "pcr"` released ~1 ms/s further
    // behind its own PCR until the residence cap shed. Every test in this
    // section fails with that write put back, except where its doc says
    // it pins unchanged behaviour.

    /// What deriving one datagram costs on the virtual clock below. Not a
    /// measurement — just non-zero, so the datagrams of one batch derive at
    /// distinct, increasing instants, as they do on a real thread.
    const VIRTUAL_DERIVE_COST_NS: u64 = 1_000;

    /// PCR interval of the synthetic feeds: 40 ms, 25 PCRs/s.
    const FEED_PCR_INTERVAL_NS: u64 = 40_000_000;

    /// One datagram of a synthetic feed.
    #[derive(Clone, Copy)]
    struct FeedDatagram {
        /// When it enters the wire thread's channel (ns, emitter clock).
        arrival_ns: u64,
        pcr: Option<u64>,
        bytes: usize,
    }

    /// `run_emitter`'s clock_nanosleep discipline, replayed on a virtual
    /// clock. It models the two invariants the edge#157 argument rests on
    /// and nothing else: a datagram is derived only once it has arrived and
    /// the previous one has left; a future target is then slept to
    /// (`clock_nanosleep` returns at or after it — `slop_ns` after), and a
    /// target not in the future leaves at once (the batch path).
    struct VirtualEmitter {
        now_ns: u64,
        slop_ns: u64,
    }

    impl VirtualEmitter {
        /// Derive and send one datagram; returns the instant it left.
        fn emit(&mut self, s: &mut TargetState, d: FeedDatagram) -> u64 {
            self.now_ns = self.now_ns.max(d.arrival_ns) + VIRTUAL_DERIVE_COST_NS;
            let floors_before = s.order_floors;
            let target = s.derive_target(
                self.now_ns,
                Paced { arrival_ns: d.arrival_ns, ..just_arrived(self.now_ns, d.pcr, d.bytes) },
            );
            if s.order_floors > floors_before {
                // The fix's central claim: on this tier the floor fires only
                // on a target already in the past, so the instant it returns
                // holds nothing back.
                assert!(
                    target <= self.now_ns + MONOTONIC_TARGET_EPSILON_NS,
                    "the ordering floor delayed an emission: target {target}, now {}",
                    self.now_ns
                );
            }
            if target > self.now_ns {
                self.now_ns = target + self.slop_ns;
            }
            self.now_ns
        }
    }

    /// A PCR-synchronous feed: a PCR-bearing datagram opens each 40 ms PCR
    /// interval, then `counts[k % counts.len()]` non-PCR datagrams follow,
    /// spread evenly across interval `k` at source time; every datagram is
    /// 1316 B.
    struct Feed<'a> {
        /// Arrival of the first datagram (emitter clock).
        start_ns: u64,
        /// The first datagram's PCR (27 MHz); later ones wrap modularly.
        pcr_origin: u64,
        counts: &'a [u64],
        /// The source's 27 MHz clock against the emitter's, in ppm.
        /// Positive: the source runs fast, so its content — PCR and all —
        /// arrives that much faster than the emitter's clock advances.
        source_ppm: i64,
        /// Every datagram of an interval is held by the same delay, drawn
        /// per interval from a fixed LCG in `[0, jitter_max_ns)`, and
        /// released in order behind the interval before it (a bonded
        /// input's reassembly). Interval 0 is never held, so the cold
        /// start's cushion is the preroll alone. 0 = no jitter.
        jitter_max_ns: u64,
    }

    impl<'a> Feed<'a> {
        fn steady(counts: &'a [u64]) -> Self {
            Self {
                start_ns: 1_000_000_000,
                pcr_origin: 0,
                counts,
                source_ppm: 0,
                jitter_max_ns: 0,
            }
        }

        /// Hand each datagram of the first `intervals` intervals, in order,
        /// to `f` with its interval index.
        fn run(&self, intervals: u64, mut f: impl FnMut(u64, FeedDatagram)) {
            let mut lcg: u64 = 0x2545_F491_4F6C_DD1D;
            let mut last_arrival = 0u64;
            for k in 0..intervals {
                let hold = if self.jitter_max_ns == 0 {
                    0
                } else {
                    lcg = lcg
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    // Interval 0 is drawn (so the sequence after it is
                    // fixed) but never held: the cold start anchors on its
                    // arrival, and a held first interval would hand every
                    // later one its hold as extra cushion over the preroll.
                    if k == 0 { 0 } else { (lcg >> 33) % self.jitter_max_ns }
                };
                let n = self.counts[(k % self.counts.len() as u64) as usize];
                for j in 0..=n {
                    let src_ns = k * FEED_PCR_INTERVAL_NS + j * FEED_PCR_INTERVAL_NS / (n + 1);
                    let local_ns =
                        src_ns as i128 - src_ns as i128 * self.source_ppm as i128 / 1_000_000;
                    let arrival_ns = (self.start_ns + local_ns as u64 + hold).max(last_arrival);
                    last_arrival = arrival_ns;
                    let pcr = (j == 0).then(|| {
                        (self.pcr_origin + src_ns * 27 / 1_000)
                            % crate::engine::ts_parse::PCR_MODULUS_27MHZ
                    });
                    f(k, FeedDatagram { arrival_ns, pcr, bytes: 1316 });
                }
            }
        }
    }

    /// What one replay showed.
    struct Run {
        /// Per interval, the instant its PCR-bearing datagram left.
        pcr_emit_ns: Vec<u64>,
        /// Per interval, that datagram's dwell (left − arrived).
        pcr_dwell_ns: Vec<u64>,
        /// Per interval, its residual against the output's own PCR
        /// timeline: left − (first PCR left + PCR delta). Flat while the
        /// output tracks its PCR; the edge#157 ratchet made it climb.
        pcr_residual_ns: Vec<i64>,
        /// Largest dwell of any datagram in each tenth of the run.
        dwell_max_by_decile: [u64; 10],
        /// Largest PCR residual in each tenth of the run.
        residual_max_by_decile: [i64; 10],
        /// Interval of the first late-rebase, if any.
        first_rebase_interval: Option<u64>,
        /// Every datagram left no earlier than the one before it.
        monotone: bool,
    }

    impl Run {
        /// Growth of the worst dwell from the second tenth (past warm-up)
        /// to the last.
        fn dwell_trend_ns(&self) -> i64 {
            self.dwell_max_by_decile[9] as i64 - self.dwell_max_by_decile[1] as i64
        }

        /// Growth of the worst PCR residual over the same span.
        fn residual_trend_ns(&self) -> i64 {
            self.residual_max_by_decile[9] - self.residual_max_by_decile[1]
        }

        fn residual_abs_max_ns(&self) -> u64 {
            self.pcr_residual_ns.iter().map(|r| r.unsigned_abs()).max().unwrap_or(0)
        }

        fn dwell_max_ns(&self) -> u64 {
            *self.dwell_max_by_decile.iter().max().unwrap()
        }
    }

    /// Replay `intervals` of `feed` through `s` on a virtual emitter that
    /// wakes `slop_ns` late from every sleep.
    fn replay(s: &mut TargetState, feed: &Feed<'_>, intervals: u64, slop_ns: u64) -> Run {
        let mut emitter = VirtualEmitter { now_ns: 0, slop_ns };
        let mut run = Run {
            pcr_emit_ns: Vec::with_capacity(intervals as usize),
            pcr_dwell_ns: Vec::with_capacity(intervals as usize),
            pcr_residual_ns: Vec::with_capacity(intervals as usize),
            dwell_max_by_decile: [0; 10],
            residual_max_by_decile: [i64::MIN; 10],
            first_rebase_interval: None,
            monotone: true,
        };
        let mut first_pcr: Option<(u64, u64)> = None;
        let mut last_emit = 0u64;
        feed.run(intervals, |k, d| {
            let rebases_before = s.late_rebases;
            let emit = emitter.emit(s, d);
            if s.late_rebases > rebases_before && run.first_rebase_interval.is_none() {
                run.first_rebase_interval = Some(k);
            }
            run.monotone &= emit >= last_emit;
            last_emit = emit;
            let decile = (k * 10 / intervals) as usize;
            let dwell = emit - d.arrival_ns;
            run.dwell_max_by_decile[decile] = run.dwell_max_by_decile[decile].max(dwell);
            if let Some(pcr) = d.pcr {
                let (emit0, pcr0) = *first_pcr.get_or_insert((emit, pcr));
                let delta_ns = crate::engine::ts_parse::pcr_diff_27mhz(pcr, pcr0) * 1000 / 27;
                let residual = emit as i64 - emit0 as i64 - delta_ns;
                run.residual_max_by_decile[decile] = run.residual_max_by_decile[decile].max(residual);
                run.pcr_emit_ns.push(emit);
                run.pcr_dwell_ns.push(dwell);
                run.pcr_residual_ns.push(residual);
            }
        });
        run
    }

    /// The defect, pinned step by step. A VBR interval that carries more
    /// bytes than the one before caps its tail at the next PCR's instant;
    /// the emitter wakes for it late, sends the rest of the tail at its
    /// wake, and so reaches that PCR after its instant. The floor must keep
    /// the return ordered without moving the anchor off the PCR timeline.
    #[test]
    fn the_ordering_floor_never_moves_the_pcr_anchor() {
        let mut s = TargetState::default();
        // Cold start on PCR 0: anchored 50 ms out.
        assert_eq!(s.derive_now(0, Some(0), 1316), 50_000_000);
        // Interval 0: 20 datagrams, derived after the emitter woke at 50 ms.
        for i in 0..20u64 {
            let now = 50_000_000 + (i + 1) * 1_000;
            assert_eq!(s.derive_now(now, None, 1316), now);
        }
        // PCR at 40 ms closes interval 0 (20 x 1316 B over 40 ms): T1 = 90 ms.
        assert_eq!(s.derive_now(50_100_000, Some(40 * TICK_PER_MS), 1316), 90_000_000);
        // Interval 1 carries 24 datagrams, paced 2 ms apart off interval 0.
        // Each is derived after waking 60 us late from the previous target.
        for i in 1..=20u64 {
            let now = 90_000_000 + (i - 1) * 2_000_000 + 60_000;
            assert_eq!(s.derive_now(now, None, 1316), 90_000_000 + i * 2_000_000);
        }
        // Datagrams 21-24 cap at T1 + 40 ms = 130 ms, already past at the
        // late wake, so each leaves at its derive instant.
        for i in 0..4u64 {
            let now = 130_060_000 + i * 1_000;
            assert_eq!(s.derive_now(now, None, 1316), now);
        }
        assert_eq!(s.order_floors, 0);
        // The PCR at 80 ms: its instant (130 ms) is behind what was just
        // returned (130.063 ms), so the floor fires. Ordering is kept and
        // the datagram leaves now, exactly as the raw target would have.
        let now = 130_064_000;
        let t = s.derive_now(now, Some(80 * TICK_PER_MS), 1316);
        assert_eq!(t, 130_064_000, "ordering kept: last returned + 1 us");
        assert_eq!(s.order_floors, 1);
        assert_eq!(
            s.wall_anchor_ns, 130_000_000,
            "the anchor stays on the PCR timeline; the floor must not carry \
             the emitter's lateness into it"
        );
        // The next datagram interpolates from the PCR instant (interval 1:
        // 24 x 1316 B over 40 ms), not from the floored one.
        let next = s.derive_now(130_200_000, None, 1316);
        assert_eq!(next, 130_000_000 + 1316 * 40_000_000 / (24 * 1316));
        // And the PCR after (derived once the emitter has slept to `next`)
        // lands exactly one interval on. Before the fix it was 170.064 ms,
        // and every late wake added to it for good.
        assert_eq!(s.derive_now(131_700_000, Some(120 * TICK_PER_MS), 1316), 170_000_000);
        assert_eq!(s.late_rebases, 0);
        assert_eq!(s.ceiling_clamps, 0);
    }

    /// A PCR interval shorter than the one before (37 ms after 40) leaves
    /// the previous interval's spacing running past the new PCR's instant.
    /// The 3 ms overshoot is under the late-rebase threshold, so the floor
    /// takes it — and the timeline must catch up, not carry it.
    #[test]
    fn a_shorter_pcr_interval_is_caught_up_not_carried() {
        let mut s = TargetState::default();
        assert_eq!(s.derive_now(0, Some(0), 1316), 50_000_000);
        for i in 0..20u64 {
            let _ = s.derive_now(50_000_000 + (i + 1) * 1_000, None, 1316);
        }
        assert_eq!(s.derive_now(50_100_000, Some(40 * TICK_PER_MS), 1316), 90_000_000);
        // Interval 1: 20 datagrams paced 2 ms apart, the last at 130 ms.
        for i in 1..=20u64 {
            let now = 90_000_000 + (i - 1) * 2_000_000 + 60_000;
            assert_eq!(s.derive_now(now, None, 1316), 90_000_000 + i * 2_000_000);
        }
        // But the PCR comes 37 ms on: its instant, 127 ms, is past.
        let now = 130_060_000;
        let t = s.derive_now(now, Some(77 * TICK_PER_MS), 1316);
        assert_eq!(t, 130_001_000, "ordering kept: last returned + 1 us");
        assert!(t <= now + MONOTONIC_TARGET_EPSILON_NS, "the floor held nothing back");
        assert_eq!(s.late_rebases, 0, "3 ms of overshoot is not a rebase");
        assert_eq!(s.wall_anchor_ns, 127_000_000, "the anchor is the PCR's instant");
        // Interval 2 interpolates over the 37 ms interval from 127 ms: the
        // first datagram's 1.85 ms is past and leaves at once, the second's
        // 3.7 ms lands on the PCR timeline — not 3 ms behind it.
        let first = s.derive_now(130_070_000, None, 1316);
        assert_eq!(first, 130_070_000);
        let second = s.derive_now(130_080_000, None, 1316);
        assert_eq!(second, 127_000_000 + 2 * 37_000_000 / 20);
    }

    /// A PCR that arrives more than 5 ms after its instant re-seats the
    /// anchor at its arrival (a step later, kept), and is counted. One that
    /// arrived in time does not, however late the emitter reaches it.
    #[test]
    fn a_pcr_that_arrives_over_5ms_late_rebases_the_anchor() {
        let mut s = TargetState::default();
        assert_eq!(s.derive_now(0, Some(0), 1316), 50_000_000);
        assert_eq!(s.derive_now(50_100_000, Some(40 * TICK_PER_MS), 1316), 90_000_000);
        // The 80 ms PCR's instant is 130 ms. It was there at 135; the emitter
        // reaches it at 400, sends it at once and keeps the timeline.
        let mut held_up = Paced { arrival_ns: 135_000_000, ..just_arrived(0, None, 1316) };
        held_up.pcr = just_arrived(0, Some(80 * TICK_PER_MS), 1316).pcr;
        let mut late_emitter = TargetState {
            pcr_anchor: s.pcr_anchor,
            wall_anchor_ns: s.wall_anchor_ns,
            last_returned_ns: s.last_returned_ns,
            initialised: true,
            ..Default::default()
        };
        assert_eq!(late_emitter.derive_target(400_000_000, held_up), 130_000_000);
        assert_eq!((late_emitter.wall_anchor_ns, late_emitter.late_rebases), (130_000_000, 0));
        // It arrives at 136 instead.
        let t = s.derive_now(136_000_000, Some(80 * TICK_PER_MS), 1316);
        assert_eq!(t, 136_000_000);
        assert_eq!(s.wall_anchor_ns, 136_000_000);
        assert_eq!(s.last_returned_ns, 136_000_000);
        assert_eq!(s.late_rebases, 1);
        assert_eq!(s.order_floors, 0, "a rebase is not a floor");
        assert_eq!(s.derive_now(136_100_000, Some(120 * TICK_PER_MS), 1316), 176_000_000);
    }

    /// Unchanged behaviour, pinned: the future-lookahead ceiling still pulls
    /// the anchor in, and is counted.
    #[test]
    fn the_future_ceiling_still_reseats_the_anchor_and_is_counted() {
        let mut s = TargetState::default();
        assert_eq!(s.derive_now(0, Some(0), 1316), 50_000_000);
        // 450 ms of PCR inside 1 ms of wall time: 200 ms of lookahead caps it.
        let t = s.derive_now(1_000_000, Some(450 * TICK_PER_MS), 1316);
        assert_eq!(t, 1_000_000 + MAX_FUTURE_LOOKAHEAD_NS);
        assert_eq!(s.wall_anchor_ns, t);
        assert_eq!(s.ceiling_clamps, 1);
        assert_eq!((s.late_rebases, s.order_floors), (0, 0));
    }

    /// Five minutes of PCR-synchronous feed through the emitter discipline,
    /// on a ±2-datagram VBR mux and on an I-frame-burst pattern, at a
    /// perfect wake, a SCHED_FIFO-like 60 us and a SCHED_OTHER-like 500 us.
    /// Before the fix the PCR residual climbed 18.7 / 243.7 / 1893 ms on the
    /// first pattern and 271 / 361 / 1021 ms on the second.
    #[test]
    fn pcr_paced_release_does_not_drift_under_wake_slop() {
        for counts in [&[20u64, 24][..], &[20, 20, 20, 20, 200][..]] {
            let burst = *counts.iter().max().unwrap();
            for slop in [0u64, 60_000, 500_000] {
                let ctx = format!("counts {counts:?}, wake slop {slop} ns");
                let mut s = TargetState::default();
                let run = replay(&mut s, &Feed::steady(counts), 7_500, slop);
                assert!(run.monotone, "{ctx}: emissions out of order");
                // The trigger is live, and nothing else re-seated the anchor.
                assert!(s.order_floors > 0, "{ctx}: the floor never engaged");
                assert_eq!((s.late_rebases, s.ceiling_clamps), (0, 0), "{ctx}");
                // Every PCR leaves on its own timeline: off it by at most the
                // wake slop plus the time to derive one interval's batch.
                let residual_bound = slop + burst * VIRTUAL_DERIVE_COST_NS + 50_000;
                assert!(
                    run.residual_abs_max_ns() <= residual_bound,
                    "{ctx}: PCR residual {} ns > {residual_bound}",
                    run.residual_abs_max_ns()
                );
                assert!(
                    run.residual_trend_ns() <= 20_000,
                    "{ctx}: PCR residual grew {} ns",
                    run.residual_trend_ns()
                );
                // Dwell: the preroll, plus up to one PCR interval of VBR tail
                // capped at the next PCR's instant, plus the wake slop.
                let dwell_bound = PREROLL_NS + FEED_PCR_INTERVAL_NS + slop + 1_000_000;
                assert!(
                    run.dwell_max_ns() <= dwell_bound,
                    "{ctx}: dwell {} ns > {dwell_bound}",
                    run.dwell_max_ns()
                );
                assert!(
                    run.dwell_trend_ns() <= 100_000,
                    "{ctx}: worst dwell grew {} ns over the run",
                    run.dwell_trend_ns()
                );
            }
        }
    }

    /// Datagrams spaced closer than the wake slop (200 per 40 ms at 500 us)
    /// put the emitter past the next PCR's instant by phase alone. Before the
    /// fix that drifted 452 ms in a minute.
    #[test]
    fn dense_stream_wake_slop_does_not_ratchet() {
        let slop = 500_000;
        let mut s = TargetState::default();
        let run = replay(&mut s, &Feed::steady(&[200]), 1_500, slop);
        assert!(run.monotone);
        assert!(s.order_floors > 0, "the trigger must stay live");
        assert_eq!((s.late_rebases, s.ceiling_clamps), (0, 0));
        assert!(run.residual_abs_max_ns() <= slop + 200 * VIRTUAL_DERIVE_COST_NS + 50_000);
        assert!(run.residual_trend_ns() <= 20_000, "grew {}", run.residual_trend_ns());
        assert!(run.dwell_max_ns() <= PREROLL_NS + FEED_PCR_INTERVAL_NS + slop + 1_000_000);
        assert!(run.dwell_trend_ns() <= 100_000, "grew {}", run.dwell_trend_ns());
    }

    /// 2022-7: two legs, two emitters, one feed. Each leg has its own pacing
    /// state, so before the fix each ratcheted by its own wake slop and the
    /// legs walked apart (~225 ms in 5 min at 20 vs 80 us). Now both track
    /// the same PCR timeline and differ by the slop difference.
    #[test]
    fn two_2022_7_legs_stay_coherent_under_different_wake_slop() {
        let feed = Feed::steady(&[20, 24]);
        let mut red = TargetState::default();
        let mut blue = TargetState::default();
        let r = replay(&mut red, &feed, 7_500, 20_000);
        let b = replay(&mut blue, &feed, 7_500, 80_000);
        let worst = r
            .pcr_emit_ns
            .iter()
            .zip(&b.pcr_emit_ns)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap();
        assert!(worst <= 100_000, "legs {worst} ns apart");
        assert!(red.order_floors > 0 && blue.order_floors > 0);
    }

    /// The epoch-lock fallback: with the analytic anchor disengaged (the
    /// source's PCR is an hour off the group timeline), every PCR is paced
    /// by the classic path — and must not drift either.
    #[test]
    fn the_disengaged_epoch_fallback_does_not_drift() {
        let (pcr_now, anchor, now) = source_timeline();
        let mut s = epoch_state(400, anchor);
        // Already disengaged — `implausible_pcr_disengages_and_then_recovers`
        // pins how it gets there.
        s.epoch_disengaged = true;
        s.epoch_implausible_run = EPOCH_DISENGAGE_AFTER;
        let feed = Feed {
            start_ns: now,
            pcr_origin: pcr_plus_ms(pcr_now, 3_600_000),
            ..Feed::steady(&[20, 24])
        };
        let slop = 60_000;
        let run = replay(&mut s, &feed, 7_500, slop);
        assert!(s.epoch_disengaged && !s.epoch_engaged, "stayed on the classic path");
        assert!(s.order_floors > 0, "the trigger must stay live");
        assert_eq!((s.late_rebases, s.ceiling_clamps), (0, 0));
        assert!(run.residual_abs_max_ns() <= slop + 24 * VIRTUAL_DERIVE_COST_NS + 50_000);
        assert!(run.residual_trend_ns() <= 20_000, "grew {}", run.residual_trend_ns());
        assert!(run.dwell_max_ns() <= PREROLL_NS + FEED_PCR_INTERVAL_NS + slop + 1_000_000);
    }

    /// A source clock 30 ppm SLOW against the emitter's (the in-spec
    /// extreme of ISO/IEC 13818-1): residence stays bounded. The PCR
    /// timeline falls behind arrival, so the 50 ms preroll is consumed
    /// (~28 min at 30 ppm); after that the output leaves on arrival (PCR_AC
    /// becomes the input's PDV) and late-rebases about every 5 ms / 30 ppm
    /// (~167 s). Those rebases are data-late, not an emitter stall. Before
    /// the fix the ratchet outran the offset and dwell grew without bound.
    #[test]
    fn a_slow_source_clock_keeps_residence_bounded() {
        let slop = 60_000;
        let feed = Feed { source_ppm: -30, ..Feed::steady(&[20, 24]) };
        let mut s = TargetState::default();
        // 40 min.
        let run = replay(&mut s, &feed, 60_000, slop);
        assert!(run.monotone);
        let dwell_bound = PREROLL_NS + FEED_PCR_INTERVAL_NS + slop + 1_000_000;
        assert!(run.dwell_max_ns() <= dwell_bound, "dwell {} ns", run.dwell_max_ns());
        // The preroll is used up: by the end PCRs leave on arrival.
        let last = *run.pcr_dwell_ns.last().unwrap();
        assert!(last <= 1_000_000, "end dwell {last} ns");
        // No rebase while the preroll lasts (lag > 5 ms needs 55 ms / 30 ppm
        // = 1833 s = interval ~45 833), then one every ~167 s.
        let first = run.first_rebase_interval.expect("a 40 min slow source rebases");
        assert!((45_000..=47_000).contains(&first), "first rebase at interval {first}");
        assert!((3..=5).contains(&s.late_rebases), "{} rebases", s.late_rebases);
        assert_eq!(s.ceiling_clamps, 0);
    }

    /// A source clock 30 ppm FAST against the emitter's. Residence is NOT
    /// bounded by the pacer in this direction, before or after edge#157:
    /// `pcr` mode releases on the source's PCR timeline, which outruns
    /// arrival, so the egress queue grows at exactly the offset — 30 us/s,
    /// ~108 ms/h. The bound is the residence cap in `run_emitter` (1000 ms
    /// by default), reached after (1000 − 50) ms / 30 ppm ≈ 8.8 h, where it
    /// sheds the backlog and re-anchors. That is the documented open-loop
    /// limit (`servo` meters rate instead). What the fix guarantees, and
    /// this pins, is that the queue grows at the source's offset and no
    /// faster: before it, the ratchet added ~0.8 ms/s on top (at 60 us of
    /// wake slop), which reaches the 1000 ms cap in ~20 min.
    #[test]
    fn a_fast_source_clock_grows_residence_at_its_own_offset_only() {
        let slop = 60_000;
        let feed = Feed { source_ppm: 30, ..Feed::steady(&[20, 24]) };
        let mut s = TargetState::default();
        // 30 min.
        let intervals = 45_000;
        let run = replay(&mut s, &feed, intervals, slop);
        assert!(run.monotone);
        // Every PCR still leaves on its own timeline...
        assert!(run.residual_abs_max_ns() <= slop + 24 * VIRTUAL_DERIVE_COST_NS + 50_000);
        assert_eq!((s.late_rebases, s.ceiling_clamps), (0, 0));
        // ...and the PCR dwell grows by the offset times the source time
        // elapsed: 30 ppm of 1799 s ≈ 54 ms.
        let from = 25usize;
        let to = intervals as usize - 1;
        let growth = run.pcr_dwell_ns[to] as i64 - run.pcr_dwell_ns[from] as i64;
        let expected = ((to - from) as i64 * FEED_PCR_INTERVAL_NS as i64) * 30 / 1_000_000;
        assert!(
            (growth - expected).abs() <= slop as i64 + 100_000,
            "dwell grew {growth} ns over the run, expected {expected} ns (30 ppm)"
        );
    }

    /// Arrival jitter (a bonded input's reassembly holds, per PCR interval).
    /// Inside the 50 ms preroll it is absorbed: no rebase, no residual.
    /// Beyond it, the late-rebase steps the anchor to the worst lateness
    /// seen and holds it there — bounded steps, never a ratchet (3 steps,
    /// ~30 ms of residual here). Before the fix the PCR residual reached
    /// ~244 ms (inside) and ~270 ms (beyond) in 5 min.
    #[test]
    fn arrival_jitter_is_absorbed_or_stepped_never_ratcheted() {
        let slop = 60_000;
        let inside = Feed { jitter_max_ns: 40_000_000, ..Feed::steady(&[20, 24]) };
        let mut s = TargetState::default();
        let run = replay(&mut s, &inside, 7_500, slop);
        assert_eq!(s.late_rebases, 0, "jitter inside the preroll needs no rebase");
        assert!(run.residual_abs_max_ns() <= slop + 24 * VIRTUAL_DERIVE_COST_NS + 50_000);
        assert!(run.residual_trend_ns() <= 20_000);
        let jitter = 80_000_000u64;
        let beyond = Feed { jitter_max_ns: jitter, ..Feed::steady(&[20, 24]) };
        let mut s = TargetState::default();
        let run = replay(&mut s, &beyond, 7_500, slop);
        // Holds beyond the preroll must actually make PCRs late — without
        // this the case can quietly collapse into the one above.
        assert!(s.late_rebases > 0, "jitter beyond the preroll never rebased");
        // Each rebase is a step of more than 5 ms toward the worst lateness,
        // which is at most the jitter less the preroll.
        let max_rebases = (jitter - PREROLL_NS) / LATE_REBASE_THRESHOLD_NS + 1;
        assert!(s.late_rebases <= max_rebases, "{} rebases", s.late_rebases);
        let residual_bound = jitter - PREROLL_NS + slop + 1_000_000;
        assert!(
            run.residual_abs_max_ns() <= residual_bound,
            "residual {} ns > {residual_bound}",
            run.residual_abs_max_ns()
        );
        assert!(run.dwell_max_ns() <= PREROLL_NS + jitter + FEED_PCR_INTERVAL_NS + slop + 1_000_000);
    }

    // ── edge#209: pacing never keeps a delay the emitter made itself ─────
    //
    // `egress_pacing: "pcr"` on an output that re-encodes video held its
    // latency under 100 ms for a second or two, then climbed ~60 ms/s until
    // the residence cap shed a second of programme, every 15-19 s. The
    // emitter timed an interval's datagrams from the wrong PCR and over the
    // wrong length, so it reached the next PCR up to 20 ms late, and the
    // late-rebase kept that for good. These tests run whole TS datagrams
    // through the real queue, PCR scan and derivation; each names what it
    // fails without.

    const TEST_PCR_PID: u16 = 0x100;

    /// One 188-byte packet on `TEST_PCR_PID`, carrying `pcr` if given.
    fn ts_packet(pcr: Option<u64>) -> [u8; 188] {
        let mut p = [0xFFu8; 188];
        p[0] = 0x47;
        p[1] = (TEST_PCR_PID >> 8) as u8;
        p[2] = TEST_PCR_PID as u8;
        let Some(pcr) = pcr else {
            p[3] = 0x10; // payload only
            return p;
        };
        p[3] = 0x20; // adaptation field only
        p[4] = 183;
        p[5] = 0x10; // PCR_flag
        let (base, ext) = (pcr / 300, pcr % 300);
        p[6] = (base >> 25) as u8;
        p[7] = (base >> 17) as u8;
        p[8] = (base >> 9) as u8;
        p[9] = (base >> 1) as u8;
        p[10] = ((base << 7) as u8) | 0x7E | ((ext >> 8) as u8);
        p[11] = ext as u8;
        p
    }

    /// A datagram on its way to the wire queue: when it gets there, and the
    /// TS packets it holds.
    #[derive(Clone)]
    struct Queued {
        arrival_ns: u64,
        bytes: Bytes,
    }

    /// Packs TS packets seven to a datagram, as the outputs do; each datagram
    /// reaches the queue with its last packet.
    #[derive(Default)]
    struct Packer {
        out: Vec<Queued>,
        partial: Vec<u8>,
    }

    impl Packer {
        fn push(&mut self, arrival_ns: u64, pcr: Option<u64>) {
            self.partial.extend_from_slice(&ts_packet(pcr));
            if self.partial.len() == 7 * 188 {
                let bytes = Bytes::from(std::mem::take(&mut self.partial));
                self.out.push(Queued { arrival_ns, bytes });
            }
        }
    }

    /// What the transcode chain hands an output: a coded frame of
    /// `frame_packets[k]` packets every 40 ms, all at once, and between two
    /// frames nothing but the source's PCRs, one every 20 ms, and a packet or
    /// two of audio. So two PCRs often share a datagram.
    fn re_encoded_feed(start_ns: u64, frames: u64, frame_packets: &[u64]) -> Vec<Queued> {
        let mut p = Packer::default();
        re_encode(&mut p, start_ns, frames, frame_packets);
        p.out
    }

    fn re_encode(p: &mut Packer, start_ns: u64, frames: u64, frame_packets: &[u64]) {
        const FRAME_NS: u64 = 40_000_000;
        for k in 0..frames {
            let t = start_ns + k * FRAME_NS;
            let pcr = |ms: u64| Some((k * 40 + ms) * TICK_PER_MS);
            p.push(t, pcr(0));
            for _ in 0..frame_packets[(k % frame_packets.len() as u64) as usize] {
                p.push(t, None);
            }
            let mid = t + FRAME_NS / 2;
            p.push(mid, pcr(20));
            p.push(mid, None);
            p.push(mid, None);
        }
    }

    /// `loops` runs of the same 4 s re-encode, each starting its PCRs again,
    /// `lead_ns` before the one before it is out (which then holds its head
    /// back). Packed right through, so many a seam falls inside a datagram.
    fn looped_feed(loops: u64, lead_ns: u64, frame_packets: &[u64]) -> Vec<Queued> {
        let mut p = Packer::default();
        for k in 0..loops {
            re_encode(&mut p, SECOND + k * (4 * SECOND - lead_ns), 100, frame_packets);
        }
        in_order(p.out)
    }

    /// A datagram held up holds up those behind it.
    fn in_order(mut feed: Vec<Queued>) -> Vec<Queued> {
        let mut last = 0;
        for d in &mut feed {
            d.arrival_ns = d.arrival_ns.max(last);
            last = d.arrival_ns;
        }
        feed
    }

    /// Hold up whatever arrives in the first `held_ns` of each `every_ns`.
    fn with_arrival_stalls(mut feed: Vec<Queued>, every_ns: u64, held_ns: u64) -> Vec<Queued> {
        for d in &mut feed {
            let into = d.arrival_ns % every_ns;
            if d.arrival_ns > every_ns && into < held_ns {
                d.arrival_ns += held_ns - into;
            }
        }
        in_order(feed)
    }

    /// `run_emitter`'s clock_nanosleep loop on a virtual clock, over the real
    /// queue, [`derive_release`] and [`shed_stale_backlog`]. Only the clock,
    /// the sleep and the send are stand-ins.
    struct QueueRun {
        state: TargetState,
        tx: WireTxHandle,
        rx: WireTxReceiver,
        cfg: DejitterConfig,
        stats: OutputStatsAccumulator,
        /// How late each sleep returns.
        slop_ns: u64,
        /// The emitter is held up for `.1` ns every `.0` ns.
        stall: Option<(u64, u64)>,
        /// Arrivals of the datagrams in the queue, oldest first.
        waiting: VecDeque<u64>,
        shed: u64,
        /// Every datagram sent: when it arrived, when it left, its bytes.
        sent: Vec<(u64, u64, Bytes)>,
    }

    impl QueueRun {
        fn new() -> Self {
            let (tx_raw, rx_raw) = sync_channel::<WireDatagram>(WIRE_CHANNEL_CAP);
            let depth = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            Self {
                state: TargetState::default(),
                tx: WireTxHandle { tx: tx_raw, depth: Arc::clone(&depth) },
                rx: WireTxReceiver::new(rx_raw, depth),
                cfg: DejitterConfig::lossless(EgressPacingMode::Pcr, None),
                stats: OutputStatsAccumulator::new("t".into(), "t".into(), "udp".into()),
                slop_ns: 60_000,
                stall: None,
                waiting: VecDeque::new(),
                shed: 0,
                sent: Vec::new(),
            }
        }

        fn run(mut self, feed: &[Queued]) -> Self {
            let mut feed = feed.iter().peekable();
            let mut now = feed.peek().expect("a feed").arrival_ns;
            let mut next_stall = self.stall.map(|(every, _)| now + every);
            let mut pending: Option<(WireDatagram, u64, u64)> = None;
            loop {
                if let (Some(at), Some((every, held))) = (next_stall, self.stall)
                    && now >= at
                {
                    now += held;
                    next_stall = Some(at + every);
                }
                self.arrive(&mut feed, now);
                let (dg, arrival, target) = match pending.take() {
                    Some(p) => p,
                    None => {
                        if self.waiting.is_empty() {
                            match feed.peek() {
                                Some(d) => now = now.max(d.arrival_ns),
                                None => return self,
                            }
                            self.arrive(&mut feed, now);
                        }
                        self.take(now).expect("a datagram is waiting")
                    }
                };
                if now.saturating_sub(arrival) / 1_000 > self.cfg.shed_residence_us() {
                    let floor = self.cfg.drain_floor_dgms;
                    let shed = shed_stale_backlog(&mut self.state, &mut self.rx, floor, now);
                    self.waiting.drain(..shed as usize - 1);
                    self.shed += shed;
                    continue;
                }
                if target > now {
                    now = target + self.slop_ns;
                }
                let mut batch = vec![(arrival, dg.bytes)];
                while batch.len() < NANOSLEEP_BATCH_MAX {
                    now += VIRTUAL_DERIVE_COST_NS;
                    self.arrive(&mut feed, now);
                    let Some((dg, arrival, target)) = self.take(now) else { break };
                    if target > now {
                        pending = Some((dg, arrival, target));
                        break;
                    }
                    batch.push((arrival, dg.bytes));
                }
                self.sent.extend(batch.into_iter().map(|(arrival, b)| (arrival, now, b)));
            }
        }

        /// Put what has arrived by `now` on the queue.
        fn arrive(&mut self, feed: &mut std::iter::Peekable<std::slice::Iter<'_, Queued>>, now: u64) {
            while let Some(d) = feed.next_if(|d| d.arrival_ns <= now) {
                self.waiting.push_back(d.arrival_ns);
                let dg = WireDatagram {
                    bytes: d.bytes.clone(),
                    recv_time_us: 0,
                    enqueue_us: 0,
                    target_tx_time_ns: None,
                    ts_offset: 0,
                };
                self.tx.try_send(dg).expect("the queue has room");
            }
        }

        /// Take the next datagram and derive it: it, its arrival, its target.
        fn take(&mut self, now: u64) -> Option<(WireDatagram, u64, u64)> {
            let dg = self.rx.try_recv().ok()?;
            let arrival = self.waiting.pop_front().expect("one arrival per datagram");
            let (target, _) = derive_release(
                &mut self.state, &mut self.rx, &dg, now, arrival, &self.cfg, &self.stats, "t",
            );
            Some((dg, arrival, target))
        }

        /// Worst time in the queue of a datagram sent after `from_ns`.
        fn worst_latency_ns(&self, from_ns: u64) -> u64 {
            let after = self.sent.iter().filter(|(_, left, _)| *left >= from_ns);
            after.map(|(arrived, left, _)| left - arrived).max().expect("something was sent")
        }

        /// The most datagrams to leave within any 5 ms, after `from_ns`.
        fn worst_burst(&self, from_ns: u64) -> usize {
            let left: Vec<u64> =
                self.sent.iter().map(|(_, left, _)| *left).filter(|l| *l >= from_ns).collect();
            let mut first = 0;
            let mut worst = 0;
            for (i, l) in left.iter().enumerate() {
                while l - left[first] > 5_000_000 {
                    first += 1;
                }
                worst = worst.max(i + 1 - first);
            }
            worst
        }

        /// How far each datagram's first PCR left from the instant its own
        /// timeline gives it, against the first one sent after `from_ns`.
        fn worst_pcr_error_ns(&self, from_ns: u64) -> u64 {
            let mut first: Option<(u64, u64)> = None;
            let mut worst = 0;
            for (_, left, bytes) in self.sent.iter().filter(|(_, left, _)| *left >= from_ns) {
                let span = crate::engine::ts_parse::pcr_span_in_ts_buffer_pid(bytes, None);
                let Some(PcrSpan { first: pcr, .. }) = span else { continue };
                let (left0, pcr0) = *first.get_or_insert((*left, pcr));
                let due = left0 as i64
                    + crate::engine::ts_parse::pcr_diff_27mhz(pcr, pcr0) * 1000 / 27;
                worst = worst.max(due.abs_diff(*left as i64));
            }
            worst
        }
    }

    const SECOND: u64 = 1_000_000_000;

    /// The defect itself: ten minutes of a 5.7 Mbps re-encode. Before the
    /// fix the shed took 5.8 % of it, about 1 s of programme every 17 s.
    /// Fails without both the last PCR of a datagram and the search for the
    /// next one (the emitter reaches PCRs late), whether the late-rebase
    /// keeps that lateness (it sheds) or not (PCRs up to 20 ms late).
    #[test]
    fn a_video_re_encode_keeps_its_latency_and_loses_nothing() {
        let feed = re_encoded_feed(SECOND, 15_000, &[600, 40, 120, 60, 90, 45, 150, 70]);
        let run = QueueRun::new().run(&feed);
        assert_eq!(run.shed, 0, "nothing shed");
        assert_eq!(run.sent.len(), feed.len());
        assert_eq!(run.state.late_rebases, 0, "every PCR was there in time");
        // The preroll, and up to one 20 ms PCR interval at its end.
        assert!(
            run.worst_latency_ns(0) <= PREROLL_NS + 25_000_000,
            "latency {} ns",
            run.worst_latency_ns(0)
        );
        // Every PCR leaves on its own timeline.
        assert!(
            run.worst_pcr_error_ns(0) <= 1_500_000,
            "PCR {} ns off its instant",
            run.worst_pcr_error_ns(0)
        );
    }

    /// A datagram's last PCR times what follows it, and the PCR waiting
    /// behind an interval sets its length.
    #[test]
    fn an_interval_is_timed_from_the_last_pcr_to_the_next_one() {
        let span = |first_ms: u64, last_ms: u64| PcrSpan {
            pid: TEST_PCR_PID,
            first: first_ms * TICK_PER_MS,
            last: last_ms * TICK_PER_MS,
        };
        let at = |arrival_ns, pcr, next: Option<(u64, u64)>| Paced {
            arrival_ns,
            bytes: 1316,
            pcr,
            next_pcr: next.map(|(ms, bytes)| QueuedPcr { pcr_27mhz: ms * TICK_PER_MS, bytes }),
        };
        const MS: u64 = 1_000_000;
        let mut s = TargetState::default();
        // PCRs 0 and 20 ms in one datagram: it leaves at the first's instant.
        assert_eq!(s.derive_target(0, at(0, Some(span(0, 20)), None)), 50 * MS);
        assert_eq!((s.wall_anchor_ns, s.pcr_anchor), (70 * MS, Some(20 * TICK_PER_MS)));
        // Three datagrams, then PCR 60 ms in the fourth: 10 ms apart from the
        // 70 ms instant of PCR 20.
        for k in 1..=3u64 {
            let next = Some((60, (4 - k) * 1316));
            assert_eq!(s.derive_target(50 * MS, at(0, None, next)), (70 + 10 * k) * MS);
        }
        assert_eq!(s.derive_target(100 * MS, at(0, Some(span(60, 60)), None)), 110 * MS);
        // With no PCR behind it, the last interval stands in (3 x 1316 B over
        // 40 ms). Across a discontinuity too.
        let estimate = 110 * MS + 40 * MS / 3;
        assert_eq!(s.derive_target(110 * MS, at(0, None, None)), estimate);
        s.bytes_since_anchor = 0;
        assert_eq!(s.derive_target(110 * MS, at(0, None, Some((5, 1316)))), estimate);
    }

    /// PCRs 15 to 35 ms apart, the bytes between them unrelated to how far.
    /// Each leaves on its instant, because the interval in front of it is
    /// spread over its own length. Fails without the search for the next PCR:
    /// after a long interval, the datagrams of a short one run up to 20 ms
    /// past the PCR that ends it.
    #[test]
    fn irregular_pcr_spacing_leaves_every_pcr_on_its_instant() {
        let mut p = Packer::default();
        let mut ms = 0;
        for k in 0..9_000usize {
            let at = |ms: u64| SECOND + ms * 1_000_000;
            p.push(at(ms), Some(ms * TICK_PER_MS));
            let length = [35, 15, 30, 20][k % 4];
            let packets = [60, 90, 20, 140, 45][k % 5];
            for n in 0..packets {
                p.push(at(ms) + n * length * 1_000_000 / packets, None);
            }
            ms += length;
        }
        let run = QueueRun::new().run(&p.out);
        assert_eq!((run.shed, run.state.late_rebases), (0, 0));
        let error = run.worst_pcr_error_ns(0);
        assert!(error <= 500_000, "PCR {error} ns off its instant");
    }

    /// A stream that starts before its first PCR anchors on that PCR, with a
    /// preroll of its own, so the next one is not already late.
    #[test]
    fn the_first_pcr_after_a_pcr_less_start_is_the_anchor() {
        let mut s = TargetState::default();
        assert_eq!(s.derive_now(0, None, 1316), 50_000_000);
        assert_eq!(s.derive_now(90_000_000, None, 1316), 90_000_000);
        // It arrives at 100 ms, 50 ms past the preroll; reached at 101.
        let pcr = Paced { arrival_ns: 100_000_000, ..just_arrived(0, Some(0), 1316) };
        assert_eq!(s.derive_target(101_000_000, pcr), 150_000_000);
        assert_eq!((s.wall_anchor_ns, s.bytes_since_anchor), (150_000_000, 0));
        assert_eq!(s.derive_now(151_000_000, Some(40 * TICK_PER_MS), 1316), 190_000_000);
        assert_eq!(s.late_rebases, 0);
    }

    /// Looking ahead takes nothing out of the queue: same order, same depth,
    /// and the byte count shrinks as datagrams leave.
    #[test]
    fn looking_for_the_next_pcr_leaves_the_queue_as_it_was() {
        let (tx, mut rx) = filled_wire_channel(0);
        let send = |tag: u8, pcr: Option<u64>| {
            let mut bytes = ts_packet(pcr).to_vec();
            bytes[187] = tag;
            let dg = WireDatagram {
                bytes: Bytes::from(bytes),
                recv_time_us: 0,
                enqueue_us: 0,
                target_tx_time_ns: None,
                ts_offset: 0,
            };
            tx.try_send(dg).unwrap();
        };
        assert_eq!(rx.next_pcr(TEST_PCR_PID), None, "empty queue");
        send(1, None);
        send(2, None);
        assert_eq!(rx.next_pcr(TEST_PCR_PID), None, "no PCR yet");
        send(3, Some(900));
        send(4, Some(1_800));
        let next = |bytes, pcr_27mhz| Some(QueuedPcr { pcr_27mhz, bytes });
        assert_eq!(rx.next_pcr(TEST_PCR_PID), next(3 * 188, 900));
        assert_eq!(rx.next_pcr(TEST_PCR_PID), next(3 * 188, 900), "asking again changes nothing");
        assert_eq!(rx.next_pcr(TEST_PCR_PID + 1), None, "another PID is another search");
        assert_eq!(rx.next_pcr(TEST_PCR_PID), next(3 * 188, 900));
        assert_eq!(tx.depth.load(Ordering::Relaxed), 4);
        for (tag, after) in [(1, next(2 * 188, 900)), (2, next(188, 900)), (3, next(188, 1_800))] {
            assert_eq!(rx.try_recv().unwrap().bytes[187], tag);
            assert_eq!(rx.next_pcr(TEST_PCR_PID), after, "after datagram {tag}");
        }
        assert_eq!(tx.depth.load(Ordering::Relaxed), 1);
        assert_eq!(rx.recv_timeout(RECV_POLL).unwrap().bytes[187], 4);
        assert_eq!(tx.depth.load(Ordering::Relaxed), 0);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        drop(tx);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
    }

    /// A stream with no PCR is searched no further than the bound, and the
    /// channel keeps its own capacity.
    #[test]
    fn the_search_for_the_next_pcr_is_bounded() {
        let (tx, mut rx) = filled_wire_channel(PCR_LOOKAHEAD_MAX + 100);
        assert_eq!(rx.next_pcr(TEST_PCR_PID), None);
        assert_eq!(rx.ahead.len(), PCR_LOOKAHEAD_MAX);
        assert_eq!(tx.depth.load(Ordering::Relaxed), PCR_LOOKAHEAD_MAX + 100);
        rx.try_recv().unwrap();
        assert_eq!(rx.next_pcr(TEST_PCR_PID), None);
        assert_eq!(rx.ahead.len(), PCR_LOOKAHEAD_MAX);
    }

    /// The residence shed drops what the search had taken off the channel
    /// first: it is the oldest.
    #[test]
    fn the_shed_takes_the_searched_datagrams_first() {
        let (tx, mut rx) = filled_wire_channel(100);
        assert_eq!(rx.next_pcr(TEST_PCR_PID), None);
        assert_eq!(rx.ahead.len(), 100);
        assert_eq!(shed_stale_backlog(&mut TargetState::default(), &mut rx, 32, 7), 69);
        assert_eq!((rx.ahead.len(), rx.scanned), (32, 32));
        assert_eq!(rx.scanned_bytes, 32 * 188);
        assert_eq!(tx.depth.load(Ordering::Relaxed), 32);
    }

    /// An emitter held up for 30 ms every 2 s, and one held up for 300 ms
    /// every 10 s, both catch up. Fails with the late-rebase judged on the
    /// instant the emitter reached the PCR (+30 ms each time), and, at 300 ms,
    /// with a PCR PID given up on the emitter's clock alone (+50 ms).
    #[test]
    fn an_emitter_stall_is_caught_up_not_kept() {
        let feed = re_encoded_feed(SECOND, 3_000, &[100, 60, 80]);
        for (every, held) in [(2 * SECOND, 30_000_000), (10 * SECOND, 300_000_000)] {
            let run = QueueRun { stall: Some((every, held)), ..QueueRun::new() }.run(&feed);
            assert_eq!((run.shed, run.state.late_rebases), (0, 0), "{held} ns stall");
            // While a stall is worked off a datagram has waited for it; once
            // it is, nothing of it is left. Look just before the last one.
            let last_stall = SECOND + every * (118 * SECOND / every);
            let quiet = run.sent.iter().filter(|(_, left, _)| {
                (last_stall - SECOND..last_stall).contains(left)
            });
            let worst = quiet.map(|(arrived, left, _)| left - arrived).max().unwrap();
            assert!(worst <= PREROLL_NS + 25_000_000, "{held} ns stall: {worst} ns kept");
        }
    }

    /// Arrivals held up for 80 ms every second: the first one steps the
    /// latency to what it takes to ride them out, and the rest fit in it.
    #[test]
    fn a_recurring_arrival_stall_costs_its_length_once() {
        let feed = re_encoded_feed(SECOND, 3_000, &[100, 60, 80]);
        let feed = with_arrival_stalls(feed, SECOND, 80_000_000);
        let run = QueueRun::new().run(&feed);
        assert_eq!(run.shed, 0);
        assert!((1..=3).contains(&run.state.late_rebases), "{} rebases", run.state.late_rebases);
        let worst = run.worst_latency_ns(0);
        assert!(worst <= PREROLL_NS + 80_000_000 + 25_000_000, "latency {worst} ns");
        // Settled: no PCR is off its instant after the first few stalls.
        let error = run.worst_pcr_error_ns(10 * SECOND);
        assert!(error <= 1_500_000, "PCR {error} ns off its instant");
    }

    /// The PCR PID is let go of only when both the arrivals and the emitter
    /// went 200 ms without a PCR on it: letting go re-prerolls the stream.
    #[test]
    fn a_pcr_pid_is_let_go_of_only_when_both_clocks_say_so() {
        let mut s = TargetState::default();
        let pcr = |k: u64| Some(PcrSpan { pid: 7, first: k, last: k });
        assert_eq!(s.track_pcr_pid(SECOND, SECOND, pcr(0)), None);
        assert_eq!(s.anchor_pid, Some(7));
        s.initialised = true;
        let ms = |n: u64| SECOND + n * 1_000_000;
        // 200 ms without one is allowed, on either clock.
        assert_eq!(s.track_pcr_pid(ms(200), ms(200), None), None);
        // The emitter was held up: the datagram had arrived long before.
        assert_eq!(s.track_pcr_pid(ms(900), ms(30), None), None);
        // The source was: the emitter reached the last PCR a moment ago.
        s.track_pcr_pid(ms(900), ms(30), pcr(1));
        assert_eq!(s.track_pcr_pid(ms(910), ms(905), None), None);
        assert!(s.initialised && s.anchor_pid == Some(7));
        // Neither: the PID is gone.
        assert_eq!(s.track_pcr_pid(ms(1_101), ms(1_100), None), Some(7));
        assert!(!s.initialised);
        assert_eq!((s.anchor_pid, s.pcr_anchor), (None, None));
        assert_eq!(s.track_pcr_pid(ms(1_102), ms(1_101), pcr(2)), None);
        assert_eq!(s.anchor_pid, Some(7));
    }

    /// A source that loops, each time handing its new time base over early,
    /// keeps a bounded latency. Fails with no latency given back at a seam
    /// (+30 ms per loop, shedding within two minutes), and at 100 ms early
    /// with never more than 50 ms given back.
    #[test]
    fn a_loop_that_starts_early_does_not_add_latency_each_time() {
        for (lead_ms, bound_ms) in [(30, 150), (100, 650)] {
            let feed = looped_feed(60, lead_ms * 1_000_000, &[100, 60, 80]);
            let run = QueueRun::new().run(&feed);
            assert_eq!(run.shed, 0, "{lead_ms} ms early");
            assert_eq!(run.sent.len(), feed.len());
            let worst = run.worst_latency_ns(0) / 1_000_000;
            assert!(worst <= bound_ms, "{lead_ms} ms early: latency {worst} ms");
        }
    }

    /// A loop leaves the pacing as good as it found it: the cushion is still
    /// there, so a coded frame is still spread out. Fails with a seam anchored
    /// on the instant the emitter reached it, and with one inside a datagram
    /// left there: each seam costs up to a PCR interval of cushion, and once
    /// that is gone whole frames leave at once for good.
    #[test]
    fn a_loop_does_not_use_up_the_cushion() {
        let frames = [600, 40, 120, 60, 90, 45, 150, 70];
        let straight = QueueRun::new().run(&re_encoded_feed(SECOND, 3_000, &frames));
        let looped = QueueRun::new().run(&looped_feed(30, 0, &frames));
        assert_eq!((looped.shed, looped.state.late_rebases), (0, 0));
        let (a, b) = (straight.worst_burst(0), looped.worst_burst(0));
        assert!(b <= a + a / 2, "{b} datagrams in 5 ms against {a} without loops");
    }

    /// The latency an arrival stall made the output keep survives a loop: it
    /// does not leave in one burst there, and the next stall still fits.
    /// Fails with a seam anchored a preroll past the arrival (the 250 ms above
    /// it, some 140 datagrams, leave at once, and every loop pays again).
    #[test]
    fn a_loop_keeps_the_latency_a_stall_needs() {
        let feed = with_arrival_stalls(looped_feed(30, 0, &[100, 60, 80]), 5 * SECOND, 300_000_000);
        let run = QueueRun::new().run(&feed);
        assert_eq!(run.shed, 0);
        assert!(run.state.late_rebases <= 3, "{} rebases", run.state.late_rebases);
        let worst = run.worst_latency_ns(0);
        assert!(worst <= 3 * PREROLL_NS + 300_000_000, "latency {worst} ns");
        // 100 packets a frame at most: 15 datagrams, over 20 ms.
        let burst = run.worst_burst(20 * SECOND);
        assert!(burst <= 20, "{burst} datagrams in 5 ms");
    }

    /// Latency nothing needs any more goes a part at a time, at the seams.
    #[test]
    fn a_seam_gives_back_part_of_the_unused_latency() {
        const MS: u64 = 1_000_000;
        // Every PCR since the last seam had waited `spare` ms or more, and the
        // new time base's first one has waited `waited`.
        for (spare, waited, latency) in [
            (0, 300, 300),   // a stall used all of it
            (50, 80, 80),    // the preroll's worth is not spare
            (80, 110, 80),   // what the last loop added
            (250, 250, 200), // 50 at a time
            (850, 850, 650), // or a quarter of it
            (300, 60, 50),   // never under the preroll
            (0, 10, 50),     // the queue had run dry
        ] {
            let mut s = TargetState { spare_ns: spare * MS, ..Default::default() };
            let start = s.seam_ns((1_000 + waited) * MS, 1_000 * MS);
            assert_eq!(start, (1_000 + latency) * MS, "spare {spare}, waited {waited}");
            assert_eq!(s.spare_ns, latency * MS);
        }
        // One PCR interval after the old time base's last PCR.
        for (last, before) in [(40, 0), (40, 160), (160, 40)] {
            let mut s = TargetState {
                prev_interval_ns: last * MS,
                interval_before_ns: before * MS,
                ..Default::default()
            };
            assert_eq!(s.seam_ns(1_295 * MS, 1_000 * MS), 1_335 * MS);
        }
    }

    /// PCRs further apart than the 200 ms a PID may go without: it is let go
    /// of and locked again at every one, and must not cost a preroll each
    /// time. Fails with the cold start behind the instant the emitter got
    /// there (a shed every 5 to 20 s).
    #[test]
    fn a_pcr_every_200_to_250_ms_does_not_add_latency_each_time() {
        for (interval_ms, packets) in [(205, 200), (210, 200), (225, 900), (240, 200), (250, 400)] {
            let mut p = Packer::default();
            for k in 0..500 {
                let t = SECOND + k * interval_ms * 1_000_000;
                p.push(t, Some(k * interval_ms * TICK_PER_MS));
                for n in 0..packets {
                    p.push(t + n * interval_ms * 1_000_000 / packets, None);
                }
            }
            let run = QueueRun::new().run(&p.out);
            assert_eq!(run.shed, 0, "every {interval_ms} ms");
            let worst = run.worst_latency_ns(0);
            assert!(worst <= 2 * PREROLL_NS, "every {interval_ms} ms: latency {worst} ns");
        }
    }

    /// Four frames a second, each all at once behind its PCR, audio between.
    #[test]
    fn a_pcr_per_frame_at_4_fps_does_not_add_latency_each_time() {
        let mut p = Packer::default();
        for k in 0..2_400u64 {
            let t = SECOND + k * 250_000_000;
            p.push(t, Some(k * 250 * TICK_PER_MS));
            (0..419).for_each(|_| p.push(t, None));
            (1..8).for_each(|n| (0..7).for_each(|_| p.push(t + n * 31_000_000, None)));
        }
        let run = QueueRun::new().run(&p.out);
        assert_eq!(run.shed, 0);
        let worst = run.worst_latency_ns(0);
        assert!(worst <= 250_000_000 + PREROLL_NS, "latency {worst} ns");
    }

    /// A datagram with two PCRs, pulled in to the lookahead ceiling, takes
    /// both PCRs' instants with it.
    #[test]
    fn the_future_ceiling_moves_a_datagrams_last_pcr_with_it() {
        let mut s = TargetState::default();
        assert_eq!(s.derive_now(0, Some(0), 1316), PREROLL_NS);
        let mut two = just_arrived(1_000_000, None, 1316);
        let ms = |n: u64| n * TICK_PER_MS;
        two.pcr = Some(PcrSpan { pid: TEST_PCR_PID, first: ms(450), last: ms(470) });
        let ceiling = 1_000_000 + MAX_FUTURE_LOOKAHEAD_NS;
        assert_eq!(s.derive_target(1_000_000, two), ceiling);
        assert_eq!(s.wall_anchor_ns, ceiling + 20_000_000);
        assert_eq!(s.derive_now(ceiling, Some(ms(490)), 1316), ceiling + 40_000_000);
    }

    /// The flow's keepalives go out before the source is there, and the first
    /// one takes the output's preroll. Fails with the first PCR anchored on
    /// its arrival: no cushion for the whole run, and frames leave at once.
    #[test]
    fn a_keepalive_before_the_stream_does_not_cost_it_its_cushion() {
        let frames = [600, 40, 120, 60, 90, 45, 150, 70];
        let feed = re_encoded_feed(SECOND, 1_500, &frames);
        let mut led = vec![Queued { arrival_ns: SECOND / 2, bytes: feed[1].bytes.clone() }];
        led.extend(feed.iter().map(|d| Queued { arrival_ns: d.arrival_ns, bytes: d.bytes.clone() }));
        let (a, b) = (QueueRun::new().run(&feed), QueueRun::new().run(&led));
        let (a, b) = (a.worst_burst(2 * SECOND), b.worst_burst(2 * SECOND));
        assert!(b <= a + a / 2, "{b} datagrams in 5 ms against {a} without the keepalive");
    }

    /// The emitter is held up just before each seam. Fails with the new time
    /// base started no earlier than when it got there: 100 ms more to give
    /// back at every loop.
    #[test]
    fn an_emitter_stall_before_a_seam_is_caught_up_not_kept() {
        let feed = looped_feed(30, 0, &[100, 60, 80]);
        let run = QueueRun { stall: Some((4 * SECOND, 100_000_000)), ..QueueRun::new() }.run(&feed);
        assert_eq!(run.shed, 0);
        let worst = run.worst_latency_ns(20 * SECOND);
        assert!(worst <= 100_000_000 + 2 * PREROLL_NS, "latency {worst} ns");
    }

    /// 10 Mbps, a PCR every `pcr_ms`, whose value `pcr_at` gives.
    fn cbr_feed(from_ms: u64, to_ms: u64, pcr_ms: u64, pcr_at: impl Fn(u64) -> u64) -> Vec<Queued> {
        const PACKETS_PER_MS: u64 = 7;
        let mut p = Packer::default();
        for ms in from_ms..to_ms {
            let pcr = ms.is_multiple_of(pcr_ms).then(|| pcr_at(ms) * TICK_PER_MS);
            p.push(ms * 1_000_000, pcr);
            for n in 1..PACKETS_PER_MS {
                p.push(ms * 1_000_000 + n * 1_000_000 / PACKETS_PER_MS, None);
            }
        }
        p.out
    }

    /// A clip whose last PCR gap is long loops at a steady latency. Fails with
    /// that gap standing in for the one across the seam (+120 ms per loop).
    #[test]
    fn a_long_last_pcr_gap_does_not_add_latency_at_each_loop() {
        // 10 s loops, a PCR every 40 ms, but none in the 160 ms before the last.
        let mut feed = Vec::new();
        for k in 0..40 {
            let start = 1_000 + k * 10_000;
            let mut p = Packer::default();
            for ms in 0..10_000 {
                let has = ms % 40 == 0 && !(9_801..9_960).contains(&ms);
                p.push((start + ms) * 1_000_000, has.then_some(ms * TICK_PER_MS));
                (0..6).for_each(|_| p.push((start + ms) * 1_000_000, None));
            }
            feed.append(&mut p.out);
        }
        let run = QueueRun::new().run(&feed);
        assert_eq!(run.shed, 0);
        let worst = run.worst_latency_ns(0);
        assert!(worst <= 2 * PREROLL_NS, "latency {worst} ns");
    }

    /// A PCR that steps forward by less than a discontinuity is clamped to
    /// the lookahead once. Fails with the anchor moved onto the clamped
    /// instant of a datagram between PCRs: every one after it is clamped
    /// again, 200 ms apart, until the residence cap sheds.
    #[test]
    fn a_forward_step_does_not_spiral_at_the_ceiling() {
        // The path gets longer at 3 s and takes that much of the cushion, so
        // the stepped PCR is only seen part-way through its interval.
        for longer_ms in (0..=50).step_by(10) {
            let step = |ms: u64| if ms >= 6_000 { ms + 390 } else { ms };
            let mut feed = cbr_feed(1_000, 12_000, 100, step);
            for d in feed.iter_mut().filter(|d| d.arrival_ns > 3 * SECOND) {
                d.arrival_ns += longer_ms * 1_000_000;
            }
            let run = QueueRun::new().run(&feed);
            assert_eq!(run.shed, 0, "path {longer_ms} ms longer");
            assert!(run.state.ceiling_clamps <= 1, "{} clamps", run.state.ceiling_clamps);
        }
    }

    /// A servo output with a buffer of its own keeps it through a Take to an
    /// input with another PCR PID. Fails with a cold start there (nothing
    /// sent for the length of the buffer, which is then held twice).
    #[test]
    fn a_servo_output_keeps_its_buffer_when_the_pcr_pid_changes() {
        const BUFFER_NS: u64 = 1_000_000_000;
        let mut feed = cbr_feed(1_000, 61_000, 40, |ms| ms);
        for d in feed.iter_mut().filter(|d| (d.arrival_ns / (5 * SECOND)) % 2 == 1) {
            let mut bytes = d.bytes.to_vec();
            bytes.chunks_exact_mut(188).for_each(|p| p[1] = 0x02);
            d.bytes = Bytes::from(bytes);
        }
        let cfg = DejitterConfig::lossless(EgressPacingMode::Servo, Some(1_000));
        let run = QueueRun { cfg, ..QueueRun::new() }.run(&feed);
        assert_eq!(run.shed, 0);
        let settled: Vec<_> = run.sent.iter().filter(|(_, left, _)| *left > 4 * SECOND).collect();
        let gap = settled.windows(2).map(|w| w[1].1 - w[0].1).max().unwrap();
        assert!(gap <= 20_000_000, "nothing sent for {gap} ns");
        let dwell = settled.iter().map(|(arrived, left, _)| left - arrived);
        let (low, high) = (dwell.clone().min().unwrap(), dwell.max().unwrap());
        assert!(low >= BUFFER_NS * 3 / 4 && high <= BUFFER_NS * 5 / 4, "held {low} to {high} ns");
    }

    /// The same output builds its buffer again after an outage emptied it,
    /// when the first datagram back carries no PCR. Fails with the buffer
    /// taken for held whenever the PCR PID is let go of.
    #[test]
    fn a_servo_output_fills_its_buffer_again_after_an_outage() {
        let mut feed = cbr_feed(1_000, 20_000, 40, |ms| ms);
        feed.retain(|d| !(8_000_000_000..10_010_000_000).contains(&d.arrival_ns));
        let cfg = DejitterConfig::lossless(EgressPacingMode::Servo, Some(1_000));
        let run = QueueRun { cfg, ..QueueRun::new() }.run(&feed);
        let after = run.sent.iter().filter(|(arrived, ..)| *arrived > 10 * SECOND);
        let low = after.map(|(arrived, left, _)| left - arrived).min().unwrap();
        assert!(low >= 750_000_000, "held only {low} ns");
    }

    /// The payload of an ST 2110 audio output that looks like a PCR stops
    /// nothing. Fails with those outputs searched for PCRs: 50 ms with
    /// nothing sent at the match, and again 200 ms later.
    #[test]
    fn an_output_without_ts_does_not_follow_a_stray_pcr() {
        let feed: Vec<_> = (0..4_000u64)
            .map(|ms| Queued {
                arrival_ns: SECOND + ms * 1_000_000,
                bytes: Bytes::from(ts_packet((ms % 700 == 300).then_some(ms * 12_345)).to_vec()),
            })
            .collect();
        let mut run = QueueRun { cfg: DejitterConfig::disabled(), ..QueueRun::new() };
        for d in &feed {
            run.arrive(&mut std::slice::from_ref(d).iter().peekable(), d.arrival_ns);
            let (_, _, target) = run.take(d.arrival_ns).unwrap();
            let started = d.arrival_ns >= SECOND + PREROLL_NS;
            assert!(!started || target <= d.arrival_ns, "held {} ns", target - d.arrival_ns);
        }
    }

    /// A target that is only an estimate is cut to the ceiling and leaves the
    /// timeline alone. Fails with the anchor moved for it: the PCRs after it
    /// are all late then, and the cushion is gone for good.
    #[test]
    fn an_estimate_past_the_ceiling_does_not_move_the_timeline() {
        let mut s = TargetState::default();
        let ms = |n: u64| n * TICK_PER_MS;
        assert_eq!(s.derive_now(0, Some(0), 1316), PREROLL_NS);
        // One datagram in an interval of 400 ms, whose PCR is on time.
        s.derive_now(PREROLL_NS, None, 1316);
        assert_eq!(s.derive_now(400_000_000, Some(ms(400)), 1316), 450_000_000);
        // So the next one is put 400 ms on, until its interval's PCR arrives.
        let now = 450_000_000;
        assert_eq!(s.derive_now(now, None, 1316), now + MAX_FUTURE_LOOKAHEAD_NS);
        assert_eq!((s.wall_anchor_ns, s.ceiling_clamps), (now, 1));
    }
}
