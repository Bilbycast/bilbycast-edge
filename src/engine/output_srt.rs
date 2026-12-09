// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use srt_protocol::error::SrtError;
use srt_transport::SrtSocket;
use srt_transport::SocketStatus;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::config::models::{SrtBondingMode, SrtMode, SrtOutputConfig, SrtRedundancyConfig};
use crate::manager::events::{EventSender, EventSeverity, category};
use crate::srt::bond_supervisor::{
    BondEventScope, BondEvents, BondHealthTracker, BondLatch, BondMemberPlan, BondSupervisor,
    degrade_after, final_member_report, member_sources_json, plan_bond_members,
};
use crate::srt::connection::{
    accept_srt_connection, acquire_redundant_leg, bind_srt_listener_for_bonded_output,
    bind_srt_listener_for_output, bind_srt_listener_for_redundancy, connect_srt_group_observed,
    connect_srt_output_observed, leg_release_bound, release_leg_acquire,
    spawn_srt_group_stats_poller, spawn_srt_socket_group_stats_poller, spawn_srt_stats_poller,
    LegAcquire, LegAcquired, SrtConnectionParams, LEG_REACQUIRE_DELAY,
};
use crate::stats::collector::OutputStatsAccumulator;
use crate::util::time::now_us;

use super::audio_302m::{S302mOutputPipeline, SRT_TS_DATAGRAM_BYTES};
use super::audio_transcode::InputFormat;
use super::delay_buffer::resolve_output_delay;
use super::packet::RtpPacket;
use super::ts_parse::{is_null_ts_only, TS_PACKET_SIZE};
use super::ts_pid_overrides_rewriter::TsPidOverridesRewriter;
use super::ts_pid_remapper::TsPidRemapper;
use super::ts_program_filter::TsProgramFilter;

/// Maximum SRT live-mode payload bytes per `srt_sendmsg` call.
///
/// SRT live mode delivers each `srt_sendmsg` as one logical message that the
/// receiver reassembles before returning from `srt_recvmsg`. The libsrt
/// receiver's default read buffer is 1456 bytes (one MSS minus headers); any
/// reassembled message larger than that is silently truncated. To stay
/// interoperable with `srt-live-transmit`, ffmpeg's libsrt input, hardware
/// decoders, and any other libsrt-based consumer, every outbound buffer is
/// chunked to ≤1316 bytes (= 7 × 188-byte MPEG-TS packets — the libsrt
/// recommended live-mode default).
///
/// Raw-TS broadcast packets are typically already 1316 bytes and pass
/// through unchanged. An RTP datagram cannot be cut here — its tail would
/// leave without a header — so an RTP-framed stream is fitted to this size
/// before it reaches the send path (`KeepaliveGate::fit`): an RTP/UDP
/// sender's seven-packet datagram is 1328 bytes. RTMP/RTSP-sourced packets can be much larger (a
/// TsMuxer-bundled I-frame can be tens of KB) and need to be split before
/// they hit the SRT socket. Nothing here joins *small* items: a source that
/// publishes fewer than seven TS packets per item leaves as that many small
/// SRT messages, so every source that muxes its own TS bundles before it
/// publishes (`packet::bundle_ts_packets`; SDI published one packet per item
/// until edge#166, 5,800 SRT datagrams a second at 8.5 Mbit/s).
const SRT_LIVE_MAX_MSG_BYTES: usize = SRT_TS_DATAGRAM_BYTES;

/// How long a SMPTE 2022-7 output leg may take to connect the first time
/// before a Warning says so. The leg keeps trying; the other leg carries
/// meanwhile.
const LEG_CONNECT_WARN_AFTER: Duration = Duration::from_secs(15);

/// Split `data` into ≤[`SRT_LIVE_MAX_MSG_BYTES`] chunks for SRT live-mode
/// transmission. Pure synchronous helper used by [`srt_send_chunked`] and
/// the unit tests so chunking behaviour can be verified without a real SRT
/// socket.
fn srt_chunk_for_live(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    data.chunks(SRT_LIVE_MAX_MSG_BYTES)
}

/// Send `data` over an SRT live-mode socket, splitting into ≤[`SRT_LIVE_MAX_MSG_BYTES`]
/// chunks if needed. Returns the total number of bytes accepted by the socket
/// or the first send error encountered.
///
/// Returns the raw [`SrtError`] so callers can distinguish transient
/// backpressure ([`SrtError::AsyncSend`], now rare given the libsrt wrapper's
/// awaiting send) from fatal connection errors that warrant a reconnect.
async fn srt_send_chunked(socket: &Arc<SrtSocket>, data: &[u8]) -> Result<usize, SrtError> {
    if data.is_empty() {
        return Ok(0);
    }
    let mut total = 0usize;
    for chunk in srt_chunk_for_live(data) {
        let n = socket.send(chunk).await?;
        total += n;
    }
    Ok(total)
}

/// Capacity of the bounded channel between an output's broadcast-subscriber
/// loop and its `srt-io` send task.
///
/// **This is a burst buffer, not a latency budget.** Compressed video is not
/// delivered at a constant rate: an H.264 IDR access unit routinely runs 3×
/// the median AU size (measured 123–144 KB against a ~39 KB baseline on live
/// 1080i50 SDI at 8 Mbps CBR). Sizing the queue against the *mean* rate
/// therefore guarantees periodic overflow on completely ordinary content.
///
/// **The bound is in items, not bytes, and item size is set by the publisher**
/// — so quoting one duration or one byte figure for this queue is wrong. The
/// item is a whole upstream `RtpPacket`, and the three publishing shapes in
/// the tree differ by ~800×:
///
/// - **UDP / RTP / SRT passthrough** publish ~1316 B (7 × 188), and so, since
///   edge#166, do the sources that mux their own TS — **SDI**
///   (`sdi_io::publish_ts`), **WebRTC**, **MXL** and **ST 2110-20/-23** video —
///   seven packets to an item (`packet::bundle_ts_packets`; a call with a
///   single packet, a lone audio frame or PCR, is one 188 B item). ~5.4 MB.
///   Until edge#166 SDI and WebRTC published **one 188-byte TS packet per
///   item**, when 4096 slots was ~770 KB / ~0.77 s at 8 Mbps.
/// - **RTMP** (`input_rtmp.rs`) and **RTSP** bundle a whole access unit into
///   one item, "tens of KB" as the chunking note above warns. 4096 slots is
///   then ~164 MB / ~164 s at the same bitrate. Those sources never overflowed
///   at 256 either, so they gain nothing here and pay the depth — bounding
///   this queue in bytes rather than slots is tracked in #98.
///
/// That granularity is what made the measured failure inevitable rather than
/// merely unlucky: on the SDI path as it then published, a single 123–144 KB
/// IDR was **654–766 items** (94–110 since edge#166), so it overran the old 256-slot queue roughly 3× *on its own*,
/// once per GOP. Hardware-measured on bilby-z440 feeding four SRT outputs:
/// 2149 discards in 60 s with **zero** broadcast-`Lagged` warnings, i.e. every
/// one came from `try_send` returning `Full` here. Halving the source's IDR
/// count (`gop_size` 50 → 100) halved the discards and restoring it restored
/// them, confirming the IDR burst as the driver rather than a coincidence.
///
/// 4096 left ~5 IDRs of headroom on that path at 188 B an item (~37 since
/// edge#166) while staying bounded. It
/// mirrors the fix already applied one layer down in the libsrt wrapper, where
/// the caller → `srt-io` channel was raised 256 → 8192 for this same class of
/// stall (`srt-transport::socket::SEND_CHANNEL_CAPACITY`, commit `7cce767`);
/// that layer awaits, so it backpressures, whereas this one drops — which is
/// why it needed the headroom more, not less.
const SRT_SEND_QUEUE_CAPACITY: usize = 4096;

/// Byte ceiling for the same queue, applied alongside the slot count.
///
/// The slot cap alone is not a memory bound, because **an item is a whole
/// upstream `RtpPacket` and its size is set by the publisher**, varying by
/// ~800× across source classes (#98):
///
/// | publisher | bytes per item |
/// |---|---|
/// | UDP / RTP / SRT passthrough; SDI, WebRTC, MXL / ST 2110-20 video (since edge#166) | ~1316 B (7 × 188); 188 B for a single-packet mux call |
/// | RTMP, RTSP | a **whole access unit** — measured IDRs 123–144 KB |
///
/// So 4096 slots is ~5.4 MB of TS-class traffic but up to ~164 MB of
/// RTMP/RTSP access units. Those sources never overflowed at the old 256
/// slots either, so they gain nothing from the depth and pay for all of it.
///
/// 8 MiB is chosen so the slot cap still binds first for the two item shapes
/// #95 actually measured (the second was SDI's before edge#166): 4096 ×
/// 1316 B ≈ 5.4 MB and 4096 × 188 B ≈ 0.8 MB
/// are both under it, so the TS-class behaviour measured there (0 drops
/// across 10.6 M packets) is preserved exactly. For whole-AU items the byte
/// cap binds first — at the 123–144 KB IDRs actually measured that is 56–66
/// access units (pinned by `the_byte_ceiling_is_reached_at_the_measured_idr_sizes`),
/// still an order of magnitude more burst absorption than the ~2 an IDR
/// needs, at 5 % of the memory.
///
/// **The crossover is 2048 B/item** (`8 MiB / 4096`), not "every class the
/// depth was raised for" — above that the byte cap binds first. That is
/// reachable from config, not just from RTMP/RTSP: `ts_packets_per_datagram`
/// on test-pattern and media-player inputs validates up to 348 (65 424 B),
/// where the effective depth is 128 items rather than 4096. Still ~8 MiB of
/// burst either way, which is the quantity that matters — but the *slot*
/// figure no longer describes those flows, so read the byte bound, not the
/// slot count, when reasoning about them.
///
/// Deliberately a fixed budget rather than one derived from
/// `BandwidthProfile`: the profile describes the *flow's* bitrate class,
/// while this queue's exposure is set by the publisher's item shape, and
/// the two are independent — an `Uncompressed` flow publishing 188 B items
/// needs less headroom here than a `Standard` flow publishing whole AUs.
const SRT_SEND_QUEUE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Release `n` reserved bytes without ever underflowing.
///
/// A plain `fetch_sub` would wrap on any double-release race (a producer
/// unwinding its reservation while [`SendQueueRx::drop`] drains the same
/// item), and a wrapped counter reads as permanently over the ceiling —
/// which is exactly the wedge this queue must not create.
fn release_queued_bytes(counter: &AtomicUsize, n: usize) {
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
        Some(v.saturating_sub(n))
    });
}

/// Sender half of the SRT egress queue, bounded in **both** slots and bytes.
///
/// Wraps `mpsc::Sender` rather than replacing it so the item shape and the
/// redundant loop's `Full`-versus-`Closed` leg verdicts are untouched —
/// `try_send` keeps returning `TrySendError` with the item handed back, and
/// every existing call site reads the same.
///
/// Deliberately **not** `Clone`: every queue in this file has exactly one
/// producer (the forward loop, or one redundancy leg). The single-producer
/// property is what makes the empty-queue admission rule in [`Self::try_send`]
/// a bound of `max(ceiling, one item)` rather than `slots × one item`.
struct SendQueueTx {
    tx: tokio::sync::mpsc::Sender<(Bytes, u64)>,
    queued_bytes: Arc<AtomicUsize>,
    /// Rejections attributable to the **byte** ceiling. Everything else in
    /// `packets_dropped` for this queue is the slot cap, and the two want
    /// opposite remedies — see the throttled warn in the forward loop.
    byte_bound_rejections: Arc<AtomicU64>,
}

impl SendQueueTx {
    /// Non-blocking enqueue. `Full` when either bound would be exceeded.
    ///
    /// Reserves the bytes before offering the item and releases them on any
    /// rejection, so the counter can transiently over-read but never
    /// under-read — an under-read would let the queue past its ceiling,
    /// which is the failure this bound exists to prevent.
    ///
    /// **An empty queue always admits one item, whatever its size.** Without
    /// that a publisher whose item exceeds the whole ceiling could never send
    /// anything at all: the reservation fails against an empty queue, so it is
    /// not transient fullness but permanent, total egress loss. That is not
    /// hypothetical — the media-player still-image path has produced ~9 MB
    /// frames (see `docs/sdi.md`, the 90 kHz PTS contract). Worse, in 2022-7
    /// mode both legs reject the same oversized item in lockstep, and the
    /// redundant loop reads "both legs `Full`" as *all legs lost*: it would
    /// close both healthy SRT sockets and reconnect, forever. The real bound
    /// is therefore `max(SRT_SEND_QUEUE_MAX_BYTES, largest single item)`.
    fn try_send(
        &self,
        item: (Bytes, u64),
    ) -> Result<(), tokio::sync::mpsc::error::TrySendError<(Bytes, u64)>> {
        let n = item.0.len();
        let prev = self.queued_bytes.fetch_add(n, Ordering::Relaxed);
        if prev > 0 && prev.saturating_add(n) > SRT_SEND_QUEUE_MAX_BYTES {
            release_queued_bytes(&self.queued_bytes, n);
            // Never let the byte ceiling mask a dead consumer. This check
            // runs *ahead* of `tx.try_send`, so on a closed channel it would
            // otherwise report `Full` where tokio would have said `Closed` —
            // and `Closed` is the reconnect trigger for a send task that died
            // while libsrt still reads the connection up, which
            // `peer_is_gone()` cannot see. Reporting fullness there wedges
            // the output into dropping every packet forever with no
            // reconnect.
            return Err(if self.tx.is_closed() {
                tokio::sync::mpsc::error::TrySendError::Closed(item)
            } else {
                self.byte_bound_rejections.fetch_add(1, Ordering::Relaxed);
                tokio::sync::mpsc::error::TrySendError::Full(item)
            });
        }
        match self.tx.try_send(item) {
            Ok(()) => Ok(()),
            Err(e) => {
                release_queued_bytes(&self.queued_bytes, n);
                Err(e)
            }
        }
    }

    /// Live depth in bytes, for logging. Advisory — it can be read between a
    /// producer's reservation and its release.
    fn queued_bytes(&self) -> usize {
        self.queued_bytes.load(Ordering::Relaxed)
    }

    /// How many rejections so far were the byte ceiling rather than the slots.
    fn byte_bound_rejections(&self) -> u64 {
        self.byte_bound_rejections.load(Ordering::Relaxed)
    }
}

/// Receiver half. Releases each item's bytes as it is dequeued.
struct SendQueueRx {
    rx: tokio::sync::mpsc::Receiver<(Bytes, u64)>,
    queued_bytes: Arc<AtomicUsize>,
}

impl SendQueueRx {
    async fn recv(&mut self) -> Option<(Bytes, u64)> {
        let item = self.rx.recv().await?;
        release_queued_bytes(&self.queued_bytes, item.0.len());
        Some(item)
    }
}

/// Releasing the reservation of everything still queued is **load-bearing**,
/// not tidiness: the send task `break`s out of its `while let` on a
/// non-transient send error, which drops this half with items still in the
/// channel. Their bytes would otherwise stay reserved for the life of the
/// connection, and once that residue reaches the ceiling every later
/// `try_send` short-circuits to `Full` — see [`SendQueueTx::try_send`] for
/// why a masked `Closed` is unrecoverable on a bonded output.
impl Drop for SendQueueRx {
    fn drop(&mut self) {
        // Close first so any concurrent producer sees `Closed` immediately
        // and unwinds its own reservation through the normal error path.
        self.rx.close();
        while let Ok(item) = self.rx.try_recv() {
            release_queued_bytes(&self.queued_bytes, item.0.len());
        }
    }
}

/// Build a queue bounded by [`SRT_SEND_QUEUE_CAPACITY`] slots **and**
/// [`SRT_SEND_QUEUE_MAX_BYTES`] bytes, whichever binds first.
fn send_queue() -> (SendQueueTx, SendQueueRx) {
    let (tx, rx) = tokio::sync::mpsc::channel::<(Bytes, u64)>(SRT_SEND_QUEUE_CAPACITY);
    let queued_bytes = Arc::new(AtomicUsize::new(0));
    (
        SendQueueTx {
            tx,
            queued_bytes: Arc::clone(&queued_bytes),
            byte_bound_rejections: Arc::new(AtomicU64::new(0)),
        },
        SendQueueRx { rx, queued_bytes },
    )
}

/// How often a saturated send queue may log. Discards arrive in bursts of
/// hundreds, so an unthrottled warning would itself become a load source.
const SEND_QUEUE_WARN_INTERVAL: Duration = Duration::from_secs(10);

/// `true` when `err` represents a transient Rust-side backpressure condition
/// on the Tokio → `srt-io` send channel rather than a genuine connection
/// failure. Callers should **not** tear the connection down on these — drop
/// the current packet, bump `packets_dropped`, and keep serving.
///
/// **Dead on both backends.** On libsrt, `SrtSocket::send` awaits its bounded
/// channel and can only fail with `ConnectionLost`; `AsyncSend` is constructed
/// but consumed entirely inside the wrapper's `epoll_bridge` (a would-block is
/// pushed onto its send backlog), so it has not reached a caller since the
/// 2026-04-20 fix. The pure-Rust `bilbycast-srt` backend — swappable in via
/// `Cargo.toml` — never constructs the variant at all: its `SrtSocket::send`
/// likewise awaits and maps every failure to `NoConnection`. Retained as
/// forward-compatibility scaffolding should either backend reintroduce a
/// non-awaiting send, which is the 2026-04-20 regression described below.
///
/// Do not read a zero `packets_dropped` at these call sites as evidence the
/// send path is healthy — the real discard sites are the `try_send` calls
/// below (three in the forward loop, and the redundant loop's
/// [`redundant_leg_takes`], once per attached leg).
///
/// Historically `SrtSocket::send` used `try_send` onto a 256-slot mpsc and
/// surfaced this error under bursty input (especially SRT + FEC on the send
/// side). The 2026-04-20 interop run traced the "SRT flapping" failure mode
/// to the forward loop treating this as fatal; the helper is retained as
/// belt-and-suspenders even after the libsrt wrapper was switched to an
/// awaiting send. See `testbed/test_reports/srt_full_interop_2026-04-20/`.
#[inline]
fn is_transient_backpressure(err: &SrtError) -> bool {
    matches!(err, SrtError::AsyncSend)
}

/// Send sink for an SRT output — either a single socket (plain or accepted
/// bonded-listener) or a native libsrt socket group (bonded caller).
///
/// Callers of [`srt_output_forward_loop`] hand one of these in and the
/// forward loop's send task fans chunks to whichever underlying handle
/// is present. Group send in live mode has the same live-message cap as
/// socket send, so we use the same chunking helper.
#[derive(Clone)]
enum SrtSendSink {
    Socket(Arc<SrtSocket>),
    Group(Arc<srt_transport::SrtGroup>),
}

impl SrtSendSink {
    async fn send_chunked(&self, data: &[u8]) -> Result<usize, SrtError> {
        if data.is_empty() {
            return Ok(0);
        }
        match self {
            SrtSendSink::Socket(s) => srt_send_chunked(s, data).await,
            SrtSendSink::Group(g) => {
                let mut total = 0usize;
                for chunk in srt_chunk_for_live(data) {
                    let n = g.send(chunk).await?;
                    total += n;
                }
                Ok(total)
            }
        }
    }

    /// `true` when the peer is gone and this sink will never carry data again.
    ///
    /// **Independent of the send path on purpose.** Until #100 the forward
    /// loop's only liveness signal was `try_send` returning `Closed`, which
    /// requires the `srt-io` send task to have errored first — so the whole
    /// output was staked on the contract "`send()` eventually errors when the
    /// peer is gone". It does now, but a single missed state transition in the
    /// backend was enough to park an output at `idle` indefinitely while its
    /// peer's listener sat waiting, recoverable only by recreating the output.
    /// A cheap poll of the socket's own status costs nothing per packet and
    /// does not depend on that contract holding.
    ///
    /// A group reads its own status, which a member breaking does not move:
    /// libsrt keeps a group connected while any member is Idle or Running,
    /// so ordinary bonding failover is not a gone peer. The bridge turns it
    /// terminal when libsrt reads the group as failed, at the same moment it
    /// drops the group's send channel, so this finds exactly what the next
    /// send would. It is needed when there is no next send: while the input
    /// is silent `KeepaliveGate` holds the flow's keepalives back, and a
    /// group with every member lost would otherwise sit unnoticed, never
    /// redialled, until the source delivers.
    fn peer_is_gone(&self) -> bool {
        status_is_gone(self.status())
    }

    fn status(&self) -> SocketStatus {
        match self {
            SrtSendSink::Socket(s) => s.status(),
            SrtSendSink::Group(g) => g.status(),
        }
    }
}

/// `true` once libsrt has given `socket` up: broken (its peer silent past
/// the idle timeout, or the connection refused) or closed. Also what a
/// 2022-7 input's listener leg skips at accept.
pub(crate) fn socket_is_gone(socket: &SrtSocket) -> bool {
    status_is_gone(socket.status())
}

/// `true` for every libsrt state from which no further I/O is possible.
fn status_is_gone(status: SocketStatus) -> bool {
    matches!(
        status,
        SocketStatus::Broken
            | SocketStatus::Closing
            | SocketStatus::Closed
            | SocketStatus::NonExist
    )
}

/// Resolve `interface_binding` → `local_addr` for the primary leg and the
/// 2022-7 redundancy leg, mutating `config` in place, and check every
/// bonding endpoint's binding. Bonding endpoints are checked only: their
/// NIC address is resolved again on every group connect and member re-add
/// (`srt::bond_supervisor`), so a member follows a NIC whose address
/// changes. Phase 1: loose only — strict requests are returned as Err.
fn apply_srt_output_interface_bindings(config: &mut SrtOutputConfig) -> anyhow::Result<()> {
    if let Some(addr) = crate::util::socket::srt_local_addr_from_binding(
        config.interface_binding.as_ref(),
        config.local_addr.as_deref(),
    )? {
        config.local_addr = Some(addr);
    }
    if let Some(red) = config.redundancy.as_mut()
        && let Some(addr) = crate::util::socket::srt_local_addr_from_binding(
            red.interface_binding.as_ref(),
            red.local_addr.as_deref(),
        )? {
            red.local_addr = Some(addr);
        }
    if let Some(bonding) = config.bonding.as_ref() {
        crate::srt::bond_supervisor::check_bond_endpoint_bindings(bonding)?;
    }
    Ok(())
}

/// Spawn a task that subscribes to the broadcast channel and sends
/// RTP packets over an SRT connection. If redundancy is configured,
/// packets are duplicated to both SRT legs via SrtDuplicator.
/// Per-flow context an SRT output needs beyond its own config: identity,
/// event sink, and the negotiated audio/clock state shared with the flow.
pub struct SrtOutputCtx {
    pub event_sender: EventSender,
    pub flow_id: String,
    pub input_format: Option<InputFormat>,
    pub compressed_audio_input: bool,
    pub frame_rate_rx: Option<tokio::sync::watch::Receiver<Option<f64>>>,
    pub active_input_rx: tokio::sync::watch::Receiver<String>,
}

pub fn spawn_srt_output(
    config: SrtOutputConfig,
    broadcast_tx: &broadcast::Sender<RtpPacket>,
    output_stats: Arc<OutputStatsAccumulator>,
    cancel: CancellationToken,
    params: SrtOutputCtx,
) -> JoinHandle<()> {
    // Destructured back into the original bindings so the body is unchanged.
    let SrtOutputCtx {
        event_sender,
        flow_id,
        input_format,
        compressed_audio_input,
        frame_rate_rx,
        active_input_rx,
    } = params;

    let broadcast_tx = broadcast_tx.clone();
    // Apply interface_binding (loose only on SRT in Phase 1) for the
    // primary leg, the 2022-7 redundancy leg, and every bonding endpoint.
    // Strict mode rejected at validation; spawn-time errors fire a
    // `srt_strict_binding_unsupported` event and abort start.
    let mut config = config;
    if let Err(e) = apply_srt_output_interface_bindings(&mut config) {
        tracing::error!("SRT output '{}': interface_binding failed: {e}", config.id);
        event_sender.emit_output_with_details(
            EventSeverity::Critical,
            crate::manager::events::category::SRT,
            format!("SRT output '{}': interface_binding rejected: {e}", config.id),
            &config.id,
            serde_json::json!({"error_code": "srt_strict_binding_unsupported"}),
        );
        return tokio::spawn(async {});
    }

    // Register the static portion of this output's egress media summary so
    // the manager UI can render the pipeline / format badges from the very
    // first stats snapshot. Audio-passthrough is `true` only when no
    // `audio_encode` block is present; video-passthrough mirrors `video_encode`.
    let mut egress_static = crate::stats::collector::EgressMediaSummaryStatic {
        transport_mode: Some(
            if matches!(config.transport_mode.as_deref(), Some("audio_302m")) {
                "audio_302m".to_string()
            } else {
                "ts".to_string()
            },
        ),
        video_passthrough: config.video_encode.is_none(),
        audio_passthrough: config.audio_encode.is_none()
            && !matches!(config.transport_mode.as_deref(), Some("audio_302m")),
        audio_only: matches!(config.transport_mode.as_deref(), Some("audio_302m")),
        ..Default::default()
    };
    if let Some(ve) = config.video_encode.as_ref() {
        egress_static = egress_static.with_video_encode_target(ve);
    }
    if let Some(ae) = config.audio_encode.as_ref() {
        egress_static = egress_static.with_audio_encode_target(ae);
    }
    output_stats.set_egress_static(egress_static);

    tokio::spawn(async move {
        let result = if config.bonding.is_some() {
            srt_output_bonded_loop(&config, &broadcast_tx, output_stats, cancel, &event_sender, &flow_id, input_format, compressed_audio_input, frame_rate_rx, active_input_rx).await
        } else if config.redundancy.is_some() {
            srt_output_redundant_loop(&config, &broadcast_tx, output_stats, cancel, &event_sender, &flow_id, frame_rate_rx, active_input_rx, LEG_CONNECT_WARN_AFTER).await
        } else {
            srt_output_loop(&config, &broadcast_tx, output_stats, cancel, &event_sender, &flow_id, input_format, compressed_audio_input, frame_rate_rx, active_input_rx).await
        };
        if let Err(e) = result {
            tracing::error!("SRT output '{}' exited with error: {e}", config.id);
        }
    })
}

// ---------------------------------------------------------------------------
// Single-leg SRT output (no redundancy)
// ---------------------------------------------------------------------------

/// Core send loop for a single-leg SRT output (no redundancy).
///
/// Dispatches to listener-specific or caller-specific loops based on the
/// SRT mode. Listener mode binds once and re-accepts on disconnect; caller
/// mode reconnects with exponential back-off.
#[allow(clippy::too_many_arguments)]
async fn srt_output_loop(
    config: &SrtOutputConfig,
    broadcast_tx: &broadcast::Sender<RtpPacket>,
    stats: Arc<OutputStatsAccumulator>,
    cancel: CancellationToken,
    events: &EventSender,
    flow_id: &str,
    input_format: Option<InputFormat>,
    compressed_audio_input: bool,
    frame_rate_rx: Option<tokio::sync::watch::Receiver<Option<f64>>>,
    active_input_rx: tokio::sync::watch::Receiver<String>,
) -> anyhow::Result<()> {
    match config.mode {
        SrtMode::Listener => srt_output_listener_loop(config, broadcast_tx, stats, cancel, events, flow_id, input_format, compressed_audio_input, frame_rate_rx, active_input_rx).await,
        _ => srt_output_caller_loop(config, broadcast_tx, stats, cancel, events, flow_id, input_format, compressed_audio_input, frame_rate_rx, active_input_rx).await,
    }
}

/// Listener-mode output: binds the listener once and re-accepts new callers
/// on disconnect, avoiding the port-rebind problem.
#[allow(clippy::too_many_arguments)]
async fn srt_output_listener_loop(
    config: &SrtOutputConfig,
    broadcast_tx: &broadcast::Sender<RtpPacket>,
    stats: Arc<OutputStatsAccumulator>,
    cancel: CancellationToken,
    events: &EventSender,
    _flow_id: &str,
    input_format: Option<InputFormat>,
    compressed_audio_input: bool,
    frame_rate_rx: Option<tokio::sync::watch::Receiver<Option<f64>>>,
    active_input_rx: tokio::sync::watch::Receiver<String>,
) -> anyhow::Result<()> {
    let mut listener = bind_srt_listener_for_output(config).await?;
    let mut program_filter = config.program_number.map(|n| {
        tracing::info!(
            "SRT output '{}' (listener): program filter enabled, target program_number = {}",
            config.id, n
        );
        TsProgramFilter::new(n)
    });
    let mut pid_remapper = build_pid_remapper(config);
    let mut pid_overrides_rewriter = build_pid_overrides_rewriter(config);
    let mut transcode_chain =
        build_transcode_chain_for_srt(config, events, &stats);
    spawn_replacer_switch_watcher(
        &config.id,
        transcode_chain.as_ref(),
        active_input_rx,
        cancel.clone(),
    );

    loop {
        let socket = match accept_srt_connection(&mut listener, &cancel).await {
            Ok(s) => s,
            Err(_) if cancel.is_cancelled() => {
                tracing::info!(
                    "SRT output '{}' stopping (cancelled during accept)",
                    config.id
                );
                let _ = listener.close().await;
                return Ok(());
            }
            Err(e) => {
                tracing::error!("SRT output '{}' accept failed: {e}", config.id);
                let _ = listener.close().await;
                return Err(e);
            }
        };

        tracing::info!(
            "SRT output '{}' connected: mode=listener local={}",
            config.id,
            config.local_addr.as_deref().unwrap_or("auto"),
        );
        events.emit_output_with_details(
            EventSeverity::Info, category::SRT,
            format!("SRT output '{}' connected", config.id), &config.id,
            serde_json::json!({
                "mode": "listener",
                "local_addr": config.local_addr.as_deref().unwrap_or("auto"),
                "stream_id": config.stream_id.as_deref().unwrap_or(""),
            }),
        );

        // Validate the connection is alive before committing to it.
        // Under high delay/loss, the listener may accept a stale connection
        // where the caller's handshake timed out and retried with a new socket ID.
        // Send a few packets and check for ACK responses within 3 seconds of
        // the first (`ProbeWindow`).
        //
        // The probe sends what the flow publishes as it came, so it runs only
        // on an output whose forward loop does too (`forwards_unchanged`).
        // On any other, the caller's first datagrams would be a stream the
        // one after them contradicts — an RTP-framed input's datagrams ahead
        // of the transcode chain's raw TS, which a receiver that settles its
        // framing on the first datagram then drops — so the forward loop
        // starts at once and the same verdict is drawn from its own first
        // sends (`forward_sends_unacknowledged`).
        //
        // The probe holds the flow's keepalives back as the forward loop
        // does, and the forward loop goes on from what it learnt of the
        // connection's framing.
        let mut keepalive_gate = KeepaliveGate::default();
        let probe = forwards_unchanged(
            config,
            program_filter.as_ref(),
            pid_remapper.as_ref(),
            pid_overrides_rewriter.as_ref(),
            transcode_chain.as_ref(),
        );
        let is_alive = if probe {
            let mut test_rx = broadcast_tx.subscribe();
            let mut sent = 0u32;
            let mut window = ProbeWindow::new(tokio::time::Instant::now());
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break false,
                    _ = tokio::time::sleep_until(window.deadline()) => {
                        // Check if we received any ACKs
                        let srt_stats = socket.stats().await;
                        if srt_stats.pkt_recv_ack_total > 0 {
                            break true;
                        }
                        // Nothing was offered — a silent input whose
                        // keepalives the gate held back — so no ACK could
                        // come: there is nothing to judge by. A stale
                        // connection then breaks on libsrt's idle timeout,
                        // which the forward loop checks every turn.
                        if !window.offered() {
                            break true;
                        }
                        tracing::warn!(
                            "SRT output '{}' no ACK received after 3s, connection likely stale",
                            config.id
                        );
                        break false;
                    }
                    result = test_rx.recv() => {
                        if let Ok(packet) = result {
                            if !keepalive_gate.admit(&packet, packet.is_raw_ts) {
                                continue;
                            }
                            window.offer(tokio::time::Instant::now());
                            let mut sends = Ok(0);
                            for (data, _) in keepalive_gate.fit(vec![(packet.data, 0)]) {
                                sends = srt_send_chunked(&socket, &data).await;
                                if sends.is_err() {
                                    break;
                                }
                            }
                            match sends {
                                Ok(_) => {
                                    sent += 1;
                                    // After sending some packets, check for ACKs periodically
                                    if sent.is_multiple_of(100) {
                                        let srt_stats = socket.stats().await;
                                        if srt_stats.pkt_recv_ack_total > 0 {
                                            break true;
                                        }
                                    }
                                }
                                Err(_) => {
                                    // Send channel may be full if the I/O thread hasn't
                                    // started draining yet. Yield briefly rather than
                                    // declaring the connection dead — the ACK deadline
                                    // is the real health check.
                                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                }
                            }
                        }
                    }
                }
            }
        } else {
            true
        };

        if !is_alive {
            tracing::info!(
                "SRT output '{}' stale connection detected, re-accepting...",
                config.id
            );
            events.emit_output(EventSeverity::Warning, category::SRT, format!("SRT output '{}' stale connection detected", config.id), &config.id);
            let _ = socket.close().await;
            continue;
        }

        // Subscribe AFTER the peer connects so no stale packets accumulate
        // during the accept() wait. The receiver is dropped and re-created
        // on each reconnect cycle.
        let mut rx = broadcast_tx.subscribe();

        let poller_cancel = cancel.child_token();
        spawn_srt_stats_poller(socket.clone(), stats.srt_stats_cache.clone(), None, poller_cancel.clone());

        let sink = SrtSendSink::Socket(socket.clone());
        let forward = srt_output_forward_loop(config, &mut rx, &stats, &cancel, events, &sink, &mut program_filter, &mut pid_remapper, &mut pid_overrides_rewriter, &mut transcode_chain, input_format, compressed_audio_input, frame_rate_rx.clone(), keepalive_gate);
        tokio::pin!(forward);
        // `None`: the caller left the forward loop's first sends
        // unacknowledged — the probe's stale verdict, on an output the
        // probe could not run on.
        let ended = if probe {
            Some(forward.as_mut().await)
        } else {
            tokio::select! {
                ended = forward.as_mut() => Some(ended),
                stale = forward_sends_unacknowledged(&socket, &stats) => {
                    if stale { None } else { Some(forward.as_mut().await) }
                }
            }
        };
        poller_cancel.cancel();
        let _ = socket.close().await;
        let Some(ended) = ended else {
            tracing::info!(
                "SRT output '{}' no ACK received 3s after its first send, stale connection, re-accepting...",
                config.id
            );
            events.emit_output(EventSeverity::Warning, category::SRT, format!("SRT output '{}' stale connection detected", config.id), &config.id);
            continue;
        };
        let disconnected = ended?;

        if !disconnected {
            let _ = listener.close().await;
            return Ok(());
        }

        // Brief delay before re-accepting
        tokio::select! {
            _ = cancel.cancelled() => {
                tracing::info!("SRT output '{}' stopping during reconnect delay", config.id);
                let _ = listener.close().await;
                return Ok(());
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
        }

        events.emit_output_with_details(
            EventSeverity::Warning, category::SRT,
            format!("SRT output '{}' disconnected", config.id), &config.id,
            serde_json::json!({
                "mode": "listener",
                "local_addr": config.local_addr.as_deref().unwrap_or("auto"),
            }),
        );
        tracing::info!("SRT output '{}' waiting for caller to reconnect...", config.id);
    }
}

/// Whether the `attempt`th consecutive failed connect of a caller-mode
/// output, or of a 2022-7 output's caller leg, raises
/// `srt_output_peer_unreachable`: once as the count reaches
/// [`CONNECT_FAILED_THRESHOLD`](crate::srt::connection::CONNECT_FAILED_THRESHOLD),
/// as the state flips to `connect_failed`, then every 20th attempt (~10 min
/// at the retry loop's 30 s cap), so a long outage leaves a trail without
/// flooding the events feed.
fn peer_unreachable_due(attempt: u32) -> bool {
    let threshold = crate::srt::connection::CONNECT_FAILED_THRESHOLD;
    attempt == threshold || (attempt > threshold && attempt.is_multiple_of(20))
}

/// The message of `srt_output_peer_unreachable`. `leg` names the leg of a
/// 2022-7 output, so each leg's events fold into rows of their own.
fn peer_unreachable_message(output_id: &str, leg: Option<u8>, attempt: u32) -> String {
    let output = match leg {
        Some(leg) => format!("SRT output '{output_id}' 2022-7 leg {leg}"),
        None => format!("SRT output '{output_id}'"),
    };
    format!(
        "{output} cannot reach its peer — {attempt} consecutive connection attempts failed, \
         still retrying"
    )
}

/// Caller-mode output: reconnects with exponential back-off on disconnect.
#[allow(clippy::too_many_arguments)]
async fn srt_output_caller_loop(
    config: &SrtOutputConfig,
    broadcast_tx: &broadcast::Sender<RtpPacket>,
    stats: Arc<OutputStatsAccumulator>,
    cancel: CancellationToken,
    events: &EventSender,
    _flow_id: &str,
    input_format: Option<InputFormat>,
    compressed_audio_input: bool,
    frame_rate_rx: Option<tokio::sync::watch::Receiver<Option<f64>>>,
    active_input_rx: tokio::sync::watch::Receiver<String>,
) -> anyhow::Result<()> {
    let mut program_filter = config.program_number.map(|n| {
        tracing::info!(
            "SRT output '{}' (caller): program filter enabled, target program_number = {}",
            config.id, n
        );
        TsProgramFilter::new(n)
    });
    let mut pid_remapper = build_pid_remapper(config);
    let mut pid_overrides_rewriter = build_pid_overrides_rewriter(config);
    let mut transcode_chain =
        build_transcode_chain_for_srt(config, events, &stats);
    spawn_replacer_switch_watcher(
        &config.id,
        transcode_chain.as_ref(),
        active_input_rx,
        cancel.clone(),
    );
    loop {
        // Feed the retry loop's per-attempt failures into the output's
        // `connect_failures` counter and a throttled event. `connect_srt_*`
        // retries forever, so without this a caller whose peer is gone goes
        // silent after its first event and reports `idle` — the same state the
        // manager shows for a stopped flow (#100).
        let attempt_stats = Arc::clone(&stats);
        let attempt_events = events.clone();
        let attempt_output_id = config.id.clone();
        let attempt_remote = config.remote_addr.clone().unwrap_or_default();
        let mut on_attempt_failed = move |attempt: u32, err: &anyhow::Error| {
            attempt_stats
                .connect_failures
                .store(attempt, std::sync::atomic::Ordering::Relaxed);
            if peer_unreachable_due(attempt) {
                attempt_events.emit_output_with_details(
                    EventSeverity::Critical,
                    category::SRT,
                    peer_unreachable_message(&attempt_output_id, None, attempt),
                    &attempt_output_id,
                    serde_json::json!({
                        "error_code": "srt_output_peer_unreachable",
                        "output_id": attempt_output_id,
                        "remote_addr": attempt_remote,
                        "attempts": attempt,
                        "error": err.to_string(),
                    }),
                );
            }
        };
        let socket = match connect_srt_output_observed(config, &cancel, &mut on_attempt_failed).await
        {
            Ok(s) => s,
            Err(e) => {
                if cancel.is_cancelled() {
                    tracing::info!(
                        "SRT output '{}' stopping (cancelled during connect)",
                        config.id
                    );
                    return Ok(());
                }
                tracing::error!("SRT output '{}' connection failed: {e}", config.id);
                events.emit_output_with_details(
                    EventSeverity::Critical, category::SRT,
                    format!("SRT output '{}' connection failed: {e}", config.id), &config.id,
                    serde_json::json!({
                        "mode": format!("{:?}", config.mode),
                        "remote_addr": config.remote_addr.as_deref().unwrap_or(""),
                        "stream_id": config.stream_id.as_deref().unwrap_or(""),
                        "error": e.to_string(),
                    }),
                );
                return Err(e);
            }
        };

        stats
            .connect_failures
            .store(0, std::sync::atomic::Ordering::Relaxed);
        tracing::info!(
            "SRT output '{}' connected: mode={:?} local={}",
            config.id,
            config.mode,
            config.local_addr.as_deref().unwrap_or("auto"),
        );
        events.emit_output_with_details(
            EventSeverity::Info, category::SRT,
            format!("SRT output '{}' connected", config.id), &config.id,
            serde_json::json!({
                "mode": format!("{:?}", config.mode),
                "local_addr": config.local_addr.as_deref().unwrap_or("auto"),
                "remote_addr": config.remote_addr.as_deref().unwrap_or(""),
                "stream_id": config.stream_id.as_deref().unwrap_or(""),
            }),
        );

        // Subscribe AFTER the peer connects so no stale packets accumulate
        let mut rx = broadcast_tx.subscribe();

        let poller_cancel = cancel.child_token();
        spawn_srt_stats_poller(socket.clone(), stats.srt_stats_cache.clone(), None, poller_cancel.clone());

        let sink = SrtSendSink::Socket(socket.clone());
        let disconnected = srt_output_forward_loop(config, &mut rx, &stats, &cancel, events, &sink, &mut program_filter, &mut pid_remapper, &mut pid_overrides_rewriter, &mut transcode_chain, input_format, compressed_audio_input, frame_rate_rx.clone(), KeepaliveGate::default()).await?;
        poller_cancel.cancel();
        let _ = socket.close().await;

        if !disconnected {
            break;
        }

        // Brief delay before reconnect attempt
        tokio::select! {
            _ = cancel.cancelled() => {
                tracing::info!("SRT output '{}' stopping during reconnect delay", config.id);
                return Ok(());
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
        }

        events.emit_output_with_details(
            EventSeverity::Warning, category::SRT,
            format!("SRT output '{}' disconnected", config.id), &config.id,
            serde_json::json!({
                "mode": format!("{:?}", config.mode),
                "remote_addr": config.remote_addr.as_deref().unwrap_or(""),
            }),
        );
        tracing::info!("SRT output '{}' attempting reconnection...", config.id);
    }

    Ok(())
}

/// Build a [`TsPidRemapper`] from `config.pid_map`. Returns `None` when
/// the map is absent or empty (no-op).
fn build_pid_remapper(config: &SrtOutputConfig) -> Option<TsPidRemapper> {
    let map = config.pid_map.as_ref()?;
    let r = TsPidRemapper::new(map);
    if r.is_active() {
        tracing::info!(
            "SRT output '{}': pid_map active ({} entries)",
            config.id,
            map.len()
        );
        Some(r)
    } else {
        None
    }
}

/// Build a [`TsPidOverridesRewriter`] from `config.pid_overrides`.
///
/// Single owner of PID remapping on both passthrough and transcoded paths —
/// the transcode replacers re-encode on the source audio / video PID and
/// let this rewriter rename PIDs afterwards, so the same stage works for
/// every program in `pid_overrides` regardless of whether
/// `audio_encode` / `video_encode` is set.
fn build_pid_overrides_rewriter(config: &SrtOutputConfig) -> Option<TsPidOverridesRewriter> {
    let map = config.pid_overrides.as_ref()?;
    let r = TsPidOverridesRewriter::new(map);
    if r.is_active() {
        tracing::info!(
            "SRT output '{}': pid_overrides rewriter active ({} programs)",
            config.id,
            map.len()
        );
        Some(r)
    } else {
        None
    }
}

/// Spawn the input-switch watcher for this SRT output's transcode
/// chain. See `engine::input_switch_watcher` for the rationale.
/// Skips spawning when there is no chain (passthrough output).
fn spawn_replacer_switch_watcher(
    output_id: &str,
    chain: Option<&crate::engine::transcode_chain::TranscodeChain>,
    active_input_rx: tokio::sync::watch::Receiver<String>,
    cancel: CancellationToken,
) {
    let mut handles: Vec<Arc<std::sync::atomic::AtomicBool>> = Vec::new();
    if let Some(c) = chain {
        if let Some(h) = c.audio_external_reset_handle() {
            handles.push(h);
        }
        if let Some(h) = c.video_external_reset_handle() {
            handles.push(h);
        }
    }
    crate::engine::input_switch_watcher::spawn(
        output_id.to_string(),
        active_input_rx,
        handles,
        cancel,
    );
}

/// Resolve `audio_encode` + `video_encode` configs into a
/// [`crate::engine::transcode_chain::TranscodeChain`]. Returns `None`
/// when neither is configured. Logs + emits manager events on partial
/// failure (one replacer rejected) so the SRT output behaviour matches
/// the pre-Stage-1 build_audio_replacer / build_video_replacer pair.
fn build_transcode_chain_for_srt(
    config: &SrtOutputConfig,
    events: &EventSender,
    stats: &Arc<OutputStatsAccumulator>,
) -> Option<crate::engine::transcode_chain::TranscodeChain> {
    match crate::engine::transcode_chain::build_for_output(
        &config.id,
        config.audio_encode.as_ref(),
        config.video_encode.as_ref(),
        config.transcode.clone(),
        stats,
        None, // SRT has its own protocol-layer pacing, no wire_emit
        Some(events),
    ) {
        Ok(chain) => {
            if let Some(ref c) = chain {
                tracing::info!(
                    "SRT output '{}': transcode chain active ({})",
                    config.id,
                    c.target_description()
                );
                if config.audio_encode.is_some() {
                    events.emit_output_with_details(
                        EventSeverity::Info,
                        category::AUDIO_ENCODE,
                        format!("TS audio encoder started: output '{}'", config.id),
                        &config.id,
                        serde_json::json!({
                            "codec": config.audio_encode.as_ref().map(|e| &e.codec)
                        }),
                    );
                }
                if config.video_encode.is_some() {
                    events.emit_output_with_details(
                        EventSeverity::Info,
                        category::VIDEO_ENCODE,
                        format!("Video encoder started: output '{}'", config.id),
                        &config.id,
                        serde_json::json!({
                            "codec": config.video_encode.as_ref().map(|e| &e.codec)
                        }),
                    );
                }
            }
            chain
        }
        Err(e) => {
            tracing::error!(
                "SRT output '{}': transcode chain rejected: {e}; transcoding disabled",
                config.id
            );
            let (cat, label) = match e {
                crate::engine::transcode_chain::TranscodeChainError::Audio(_) => {
                    (category::AUDIO_ENCODE, "TS audio encoder")
                }
                crate::engine::transcode_chain::TranscodeChainError::Video(_) => {
                    (category::VIDEO_ENCODE, "Video encoder")
                }
            };
            events.emit_output_with_details(
                EventSeverity::Critical,
                cat,
                format!("{label} failed: output '{}': {e}", config.id),
                &config.id,
                serde_json::json!({ "error": e.to_string() }),
            );
            None
        }
    }
}

/// Keeps the flow's idle keepalives out of an SRT stream sent RTP-framed.
///
/// While its active input is silent a flow publishes raw-TS NULL packets
/// (`flow::null_ts_packet`) — from its start until the input delivers, and
/// through any later gap — and an SRT output sends each packet in its own
/// framing, an RTP-framed input's with its RTP header, so one SRT stream
/// would carry both. A receiver that settles the framing on the first
/// datagram it gets (older bilbycast edges among them) then locks raw TS on
/// a keepalive and reads every RTP header after it as TS.
///
/// So a datagram of NULL packets alone goes out only once the last media
/// datagram this output sent went out raw TS. Before the first one the
/// stream's framing is unknown and they are held back: SRT keeps the
/// connection up with its own transport keepalive, and a NULL packet starts
/// no decoder, so a receiver loses nothing it could use. A raw-TS stream
/// still carries them through an input gap, for demuxers that give up on
/// silence; an RTP-framed one never does.
///
/// It also fits an RTP-framed stream to SRT's live message ([`Self::fit`]),
/// so it lives as long as the stream's numbering: per connection, and for
/// the output's life on a 2022-7 output, whose legs share it.
#[derive(Default)]
struct KeepaliveGate {
    /// Whether the last media datagram sent went out raw TS; `None` before
    /// the first.
    raw_ts: Option<bool>,
    /// This stream's own RTP header, from the first RTP datagram too large
    /// for one live message on ([`Self::fit`]).
    rewrap: Option<super::output_rtp::RtpWrapState>,
}

impl KeepaliveGate {
    /// Whether to send `packet`, which goes out raw TS when `raw_ts` and
    /// RTP-framed otherwise.
    fn admit(&mut self, packet: &RtpPacket, raw_ts: bool) -> bool {
        if packet.is_raw_ts && is_null_ts_only(&packet.data) {
            return self.raw_ts == Some(true);
        }
        self.raw_ts = Some(raw_ts);
        true
    }

    /// `payloads`, about to go out on an RTP-framed stream, each fitted to
    /// one SRT live message ([`SRT_LIVE_MAX_MSG_BYTES`]).
    ///
    /// The send path cuts anything longer into 1316-byte chunks, which
    /// suits raw TS (seven whole packets a chunk) but split an RTP datagram
    /// of seven TS packets — 1328 bytes, what an RTP/UDP SMPTE 2022-2
    /// sender sends — into 1316 bytes and a 12-byte tail with no header.
    /// So from the first RTP datagram that does not fit, the stream is
    /// numbered by this output: every RTP datagram after it, of whatever
    /// size, is cut on TS-packet boundaries into datagrams of up to
    /// `EDGE_RTP_TS_PACKETS` (six) packets under this output's own SSRC
    /// and contiguous sequence numbers, the payload type MP2T and the
    /// source's timestamp. Re-numbering only the datagrams that did not fit
    /// would interleave two sequence spaces; this changes the stream's SSRC
    /// once, as a switch between two RTP inputs does. Until then datagrams
    /// that fit go out as they came, upstream header and all, so an
    /// RTP-over-SRT stream of six-packet datagrams is relayed with its own
    /// numbers. Raw TS, and anything else not shaped as RTP, passes.
    fn fit(&mut self, payloads: Vec<(Bytes, u64)>) -> Vec<(Bytes, u64)> {
        let fits = |p: &Bytes| p.len() <= SRT_LIVE_MAX_MSG_BYTES;
        if self.raw_ts != Some(false)
            || (self.rewrap.is_none() && payloads.iter().all(|(p, _)| fits(p)))
        {
            return payloads;
        }
        let mut out = Vec::with_capacity(payloads.len() + 1);
        for (payload, recv_time_us) in payloads {
            let header_len = super::input_transcode::rtp_header_length(&payload)
                .filter(|_| crate::util::rtp_parse::is_likely_rtp(&payload));
            let Some(header_len) = header_len.filter(|_| self.rewrap.is_some() || !fits(&payload))
            else {
                out.push((payload, recv_time_us));
                continue;
            };
            let wrap = self.rewrap.get_or_insert_with(|| {
                tracing::info!(
                    "SRT output: an RTP datagram of {} bytes does not fit one live message; \
                     re-numbering the stream under this output's own SSRC",
                    payload.len()
                );
                super::output_rtp::RtpWrapState::new()
            });
            let timestamp = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
            let chunk = super::ts_continuity_fixer::EDGE_RTP_TS_PACKETS * TS_PACKET_SIZE;
            for ts in payload[header_len..].chunks(chunk) {
                let header = wrap.build_header(timestamp);
                let mut datagram = Vec::with_capacity(header.len() + ts.len());
                datagram.extend_from_slice(&header);
                datagram.extend_from_slice(ts);
                out.push((Bytes::from(datagram), recv_time_us));
            }
        }
        out
    }
}

/// How long a listener output's liveness probe waits for an ACK.
const PROBE_WINDOW: Duration = Duration::from_secs(3);

/// When a listener output's liveness probe gives its verdict on a caller.
///
/// It judges the connection by the ACKs to what it sends, so its 3 s run
/// from the first datagram it offers, not from the accept. While the input
/// is silent `KeepaliveGate` holds the flow's keepalives back and there is
/// nothing to send; run from the accept, the window would give media that
/// first comes near its end no time for an ACK to come back over a long
/// path, and a healthy caller would be dropped as stale. Offered nothing
/// within 3 s of the accept, the probe has nothing to judge by and keeps the
/// caller.
struct ProbeWindow {
    accepted: Instant,
    first_offer: Option<Instant>,
}

impl ProbeWindow {
    fn new(accepted: Instant) -> Self {
        Self { accepted, first_offer: None }
    }

    /// Note a datagram offered to the caller at `now`.
    fn offer(&mut self, now: Instant) {
        self.first_offer.get_or_insert(now);
    }

    fn offered(&self) -> bool {
        self.first_offer.is_some()
    }

    fn deadline(&self) -> Instant {
        self.first_offer.unwrap_or(self.accepted) + PROBE_WINDOW
    }
}

/// How often [`forward_sends_unacknowledged`] looks at the output's sends
/// and the caller's ACKs.
const SEND_LIVENESS_TICK: Duration = Duration::from_millis(100);

/// The liveness probe's verdict for a listener output it cannot run on
/// (`forwards_unchanged`), drawn from the forward loop's own sends: `true`
/// once [`PROBE_WINDOW`] has passed since the first datagram the loop sent
/// on this connection with no ACK from the caller — a stale accept, a caller
/// that timed out its handshake and retried — and `false` the moment one
/// comes. Never returns while the loop sends nothing: a stale connection
/// then breaks on libsrt's idle timeout, which the loop checks every turn.
/// Such outputs used to keep every accepted caller, so a stale accept held
/// the caller's retry off for the idle timeout (30 s by default) where the
/// probe caught it in about 3 s.
async fn forward_sends_unacknowledged(socket: &SrtSocket, stats: &OutputStatsAccumulator) -> bool {
    sends_unacknowledged(socket, &stats.packets_sent).await
}

/// [`forward_sends_unacknowledged`] over any count of what the connection
/// has sent: `sent` is the output's `packets_sent` on a single-leg output,
/// and on a 2022-7 output's listener leg that leg's own count, since only
/// one leg counts what the output sends ([`spawn_redundant_send_task`]).
async fn sends_unacknowledged(socket: &SrtSocket, sent: &AtomicU64) -> bool {
    let before = sent.load(Ordering::Relaxed);
    let mut window = ProbeWindow::new(Instant::now());
    let mut tick = tokio::time::interval(SEND_LIVENESS_TICK);
    loop {
        tick.tick().await;
        let now = Instant::now();
        if sent.load(Ordering::Relaxed) > before {
            window.offer(now);
        }
        if !window.offered() {
            continue;
        }
        if socket.stats().await.pkt_recv_ack_total > 0 {
            return false;
        }
        if now >= window.deadline() {
            return true;
        }
    }
}

/// Whether `srt_output_forward_loop` sends each datagram the flow publishes
/// as it came — the same bytes in the same framing, when they came. A
/// listener output's liveness probe sends them so, and may only where the
/// stream after it does too. Every stage the forward loop can run changes
/// that: SMPTE 302M re-muxes the audio (taken as running whenever
/// `transport_mode` asks for it), the program filter and the PID rewrites
/// (`pid_overrides`, `pid_map`) rewrite the TS, the transcode chain
/// re-encodes it and sends it raw TS whatever the input's framing (the CBR
/// padder runs on the chain's output alone), and the delay buffer holds it
/// back.
fn forwards_unchanged(
    config: &SrtOutputConfig,
    program_filter: Option<&TsProgramFilter>,
    pid_remapper: Option<&TsPidRemapper>,
    pid_overrides_rewriter: Option<&TsPidOverridesRewriter>,
    transcode_chain: Option<&crate::engine::transcode_chain::TranscodeChain>,
) -> bool {
    !matches!(config.transport_mode.as_deref(), Some("audio_302m"))
        && config.delay.is_none()
        && program_filter.is_none()
        && pid_remapper.is_none()
        && pid_overrides_rewriter.is_none()
        && transcode_chain.is_none()
}

/// Start a connection's stream for a single-connection SRT output, whose
/// stages outlive the connection. Nothing reaches them while no receiver is
/// connected, so the flow's stream has a gap of a second or more across a
/// reconnection, and the new receiver's stream must start from the flow as
/// it is now:
///
/// - the transcode chain restarts its stream
///   ([`TranscodeChain::restart_stream`](crate::engine::transcode_chain::TranscodeChain::restart_stream)).
///   Carried across, it handed the new receiver the TS the last one never
///   got, its PCR the whole gap behind the next one with no discontinuity
///   indicator, and the audio it held from before the gap restamped for
///   after it: a receiving edge bridged that PCR jump, and the audio PTS on
///   its output stepped by about a second (bench, 2026-10-31);
/// - the connection gets a CBR padder of its own, returned here: the
///   padder's budget runs on the wall clock, so one carried across owed the
///   gap's worth of NULL packets and sent them in bursts of up to 350
///   packets with the new connection's first chunks.
///
/// The program filter and the PID rewrites keep what they learnt of the
/// PSI, so a new connection is filtered from its first packet; nothing in
/// them runs on a clock or holds media back.
fn start_connection_stream(
    config: &SrtOutputConfig,
    transcode_chain: &mut Option<crate::engine::transcode_chain::TranscodeChain>,
) -> Option<crate::engine::ts_null_padder::TsNullPadder> {
    if let Some(chain) = transcode_chain.as_mut() {
        chain.restart_stream();
    }
    config
        .cbr_pad_to_kbps
        .map(crate::engine::ts_null_padder::TsNullPadder::new)
}

/// Inner packet forwarding loop shared by listener and caller output modes
/// (and the bonded one), run once per connection.
///
/// Bridges the broadcast receiver to the SRT socket via a bounded mpsc channel
/// and a dedicated Tokio send task. Returns `Ok(true)` if the connection was
/// lost (caller should reconnect), `Ok(false)` if the broadcast channel closed
/// (flow is shutting down).
///
/// The stages are owned by the caller and outlive the connection: the
/// program filter's PAT/PMT state survives reconnects, while the transcode
/// chain starts each connection's stream afresh and the CBR padder is the
/// connection's own ([`start_connection_stream`]).
#[allow(clippy::too_many_arguments)]
async fn srt_output_forward_loop(
    config: &SrtOutputConfig,
    rx: &mut broadcast::Receiver<RtpPacket>,
    stats: &Arc<OutputStatsAccumulator>,
    cancel: &CancellationToken,
    events: &EventSender,
    sink: &SrtSendSink,
    program_filter: &mut Option<TsProgramFilter>,
    pid_remapper: &mut Option<TsPidRemapper>,
    pid_overrides_rewriter: &mut Option<TsPidOverridesRewriter>,
    transcode_chain: &mut Option<crate::engine::transcode_chain::TranscodeChain>,
    input_format: Option<InputFormat>,
    compressed_audio_input: bool,
    frame_rate_rx: Option<tokio::sync::watch::Receiver<Option<f64>>>,
    // Per connection: a receiver that settles its framing does so on the
    // first datagram this connection brings it. Fresh on a new connection,
    // or what a listener output's liveness probe learnt on this one.
    mut keepalive_gate: KeepaliveGate,
) -> anyhow::Result<bool> {
    let mut null_padder = start_connection_stream(config, transcode_chain);
    let (send_tx, mut send_rx) = send_queue();
    let send_sink = sink.clone();
    let send_stats = stats.clone();
    let output_id = config.id.clone();
    let send_handle = tokio::spawn(async move {
        while let Some((data, recv_time_us)) = send_rx.recv().await {
            // Chunk every outbound buffer into ≤SRT_LIVE_MAX_MSG_BYTES messages
            // before handing them to the SRT sink. Protects every upstream
            // code path (passthrough TS, program-filtered TS, 302M datagram,
            // and the RTMP/RTSP/WebRTC TS-mux paths that bundle whole frames)
            // from emitting oversized SRT live-mode messages that would be
            // silently truncated by libsrt receivers. The sink transparently
            // routes to either a single socket or a bonded SrtGroup.
            match send_sink.send_chunked(&data).await {
                Ok(sent) => {
                    // Count one logical packet per upstream send call (the
                    // chunking is invisible to upstream stats consumers).
                    send_stats.packets_sent.fetch_add(1, Ordering::Relaxed);
                    send_stats.bytes_sent.fetch_add(sent as u64, Ordering::Relaxed);
                    send_stats.record_latency(recv_time_us);
                    // A/V interleave: feed every TS packet.
                    let mut off = 0;
                    while off + 188 <= data.len() {
                        send_stats.observe_av_interleave_packet(&data[off..off + 188]);
                        off += 188;
                    }
                }
                Err(e) if is_transient_backpressure(&e) => {
                    // Rust-side send-channel was briefly full. Drop this
                    // packet and continue — the connection is still healthy.
                    send_stats.packets_dropped.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => {
                    tracing::warn!("SRT output '{}' send error: {e}", output_id);
                    break;
                }
            }
        }
    });

    // Build the optional SMPTE 302M output pipeline. Active when:
    //   - `transport_mode == "audio_302m"`
    //   - upstream input is an audio essence (`input_format` is Some) OR
    //     the input is a TS-bearing source carrying AAC
    //     (`compressed_audio_input == true`).
    //
    // When active, the program filter is bypassed (the brief explicitly
    // rejects `program_number` for the 302M audio mode) and incoming RTP
    // audio packets are routed through Transcode → 302M → TsMuxer →
    // 1316-byte SRT datagrams. For the compressed-audio-input case, an
    // in-line TsDemuxer + AacDecoder runs ahead of the pipeline, which
    // is itself built lazily on the first decoded AAC frame (once the
    // sample rate / channel count is known).
    let is_302m_mode = matches!(config.transport_mode.as_deref(), Some("audio_302m"));
    let mut audio_302m: Option<S302mOutputPipeline> = None;
    if is_302m_mode && !compressed_audio_input {
        match input_format {
            Some(input) => {
                // Default to L24 / preserve channel count (rounded up to even)
                // / 4 ms packet time. Hardcoded for chunk 6; chunks 9 will let
                // the operator override via UI.
                let out_channels = match input.channels {
                    1 => 2,
                    n if n % 2 == 0 && n <= 8 => n,
                    n if n > 8 => 8,
                    _ => input.channels + 1,
                };
                match S302mOutputPipeline::new(input, out_channels, 24, 4_000, config.pid_overrides.as_ref()) {
                    Ok(p) => {
                        tracing::info!(
                            "SRT output '{}' transport_mode=audio_302m: \
                             {}Hz/{}bit/{}ch -> 48000/24/{} 302M-in-MPEG-TS",
                            config.id,
                            input.sample_rate,
                            input.bit_depth.as_u8(),
                            input.channels,
                            out_channels,
                        );
                        audio_302m = Some(p);
                    }
                    Err(e) => {
                        tracing::error!(
                            "SRT output '{}' could not build 302M pipeline: {e}; \
                             falling back to passthrough TS",
                            config.id
                        );
                    }
                }
            }
            None => {
                tracing::warn!(
                    "SRT output '{}' transport_mode=audio_302m but upstream input \
                     is not audio; falling back to passthrough TS",
                    config.id
                );
            }
        }
    }

    // Compressed-audio bridge state. Only initialised when the 302M mode
    // is selected AND the upstream input is a TS-bearing source. All three
    // pieces are built lazily: the demuxer is created eagerly so it can
    // start parsing the PAT/PMT/ADTS headers; the decoder and pipeline
    // wait for the first AAC frame so they can pick up the sample rate
    // and channel count from `cached_aac_config()`.
    let mut ts_demuxer_302m: Option<crate::engine::ts_demux::TsDemuxer> =
        if is_302m_mode && compressed_audio_input {
            Some(crate::engine::ts_demux::TsDemuxer::new(None))
        } else {
            None
        };
    let mut aac_decoder_302m: Option<crate::engine::audio_decode::AacDecoder> = None;
    let mut logged_302m_init_failure = false;
    let mut logged_302m_decode_error: Option<String> = None;
    // Lock-free decode counters shared with the per-output stats
    // accumulator. Registered lazily the first time the decoder is built.
    let decode_stats_302m =
        std::sync::Arc::new(crate::engine::audio_decode::DecodeStats::new());
    let mut decode_stats_302m_registered = false;

    let mut filter_scratch: Vec<u8> = Vec::new();
    let mut remap_scratch: Vec<u8> = Vec::new();
    let mut overrides_scratch: Vec<u8> = Vec::new();

    // Optional output delay buffer for stream synchronization.
    // Only active for the normal TS path (not 302M, which is blocked
    // by validation). The delay buffer queues filtered packets and
    // releases them after the configured delay.
    let resolved = if let Some(ref delay) = config.delay {
        resolve_output_delay(delay, &config.id, frame_rate_rx, cancel).await
    } else {
        None
    };
    let (mut delay_buf, _frame_rate_watch) = match resolved {
        Some((buf, watch)) => (Some(buf), watch),
        None => (None, None),
    };

    let delay_sleep = tokio::time::sleep(Duration::from_secs(86400));
    tokio::pin!(delay_sleep);

    // Saturation of the send queue below is a silent packet discard — it bumps
    // a counter and nothing else. That cost real diagnostic time: an operator
    // seeing macroblocking has no signal distinguishing "this node is dropping
    // egress packets" from a network or receiver fault, and the broadcast
    // `Lagged` path (which does log) stays quiet throughout. Warn, throttled.
    let mut send_queue_dropped: u64 = 0;
    let mut send_queue_warned_at: Option<Instant> = None;

    let connection_lost = loop {
        // Second, independent liveness check. The `Closed` arm below only
        // fires once the `srt-io` send task has itself errored; if the send
        // path ever stops surfacing a dead peer, this notices anyway. It is a
        // status read on a watch channel, so it costs nothing to do per turn.
        // Made at the top of every turn, so a turn that sends nothing checks
        // too: while the input is silent and `KeepaliveGate` holds its
        // keepalives back those are the only turns there are, and libsrt's
        // own keepalive is what moves the status.
        if sink.peer_is_gone() {
            tracing::warn!(
                "SRT output '{}' peer gone (socket status {:?}), will reconnect",
                config.id,
                sink.status()
            );
            break true;
        }

        if let Some(ref db) = delay_buf
            && let Some(release_us) = db.next_release_time() {
                let now = now_us();
                let wait = release_us.saturating_sub(now);
                delay_sleep.as_mut().reset(Instant::now() + Duration::from_micros(wait));
            }

        // Payloads to send via the SRT mpsc channel after the select.
        // Each entry carries (data, recv_time_us) for end-to-end latency tracking.
        let mut payloads_to_send: Vec<(Bytes, u64)> = Vec::new();
        let mut got_connection_lost = false;

        tokio::select! {
            _ = cancel.cancelled() => {
                tracing::info!("SRT output '{}' stopping (cancelled)", config.id);
                drop(send_tx);
                let _ = send_handle.await;
                return Ok(false);
            }
            result = rx.recv() => {
                match result {
                    Ok(packet) => {
                        // Compressed-audio bridge for the 302M mode takes
                        // precedence over both the PCM 302M path and the
                        // TS program filter. Drives a TsDemuxer + lazy
                        // AacDecoder + lazy S302mOutputPipeline and then
                        // drains the pipeline's ready datagrams into the
                        // same send queue as the PCM path.
                        if let Some(demuxer) = ts_demuxer_302m.as_mut() {
                            srt_run_compressed_302m_step(
                                &packet,
                                demuxer,
                                &mut aac_decoder_302m,
                                &mut audio_302m,
                                config,
                                &mut logged_302m_init_failure,
                                &mut logged_302m_decode_error,
                                &decode_stats_302m,
                            );
                            if !decode_stats_302m_registered
                                && let Some(dec) = aac_decoder_302m.as_ref() {
                                    stats.set_decode_stats(
                                        decode_stats_302m.clone(),
                                        dec.codec_name(),
                                        dec.sample_rate(),
                                        dec.channels(),
                                    );
                                    decode_stats_302m_registered = true;
                                }
                            if let Some(pipeline) = audio_302m.as_mut() {
                                for datagram in pipeline.take_ready_datagrams() {
                                    match send_tx.try_send((datagram, packet.recv_time_us)) {
                                        Ok(()) => {}
                                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                                            stats.packets_dropped.fetch_add(1, Ordering::Relaxed);
                                        }
                                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                                            tracing::warn!(
                                                "SRT output '{}' connection lost (302M compressed), will reconnect",
                                                config.id
                                            );
                                            break;
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                        // 302M path takes precedence over the TS program filter
                        // (the modes are mutually exclusive — see validator).
                        if let Some(pipeline) = audio_302m.as_mut() {
                            pipeline.process(&packet);
                            for datagram in pipeline.take_ready_datagrams() {
                                match send_tx.try_send((datagram, packet.recv_time_us)) {
                                    Ok(()) => {}
                                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                                        stats.packets_dropped.fetch_add(1, Ordering::Relaxed);
                                    }
                                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                                        tracing::warn!(
                                            "SRT output '{}' connection lost (302M), will reconnect",
                                            config.id
                                        );
                                        break;
                                    }
                                }
                            }
                            continue;
                        }
                        // Keepalives only into a raw-TS stream (see
                        // `KeepaliveGate`). The transcode chain sends raw TS.
                        let raw_ts = packet.is_raw_ts || transcode_chain.is_some();
                        if !keepalive_gate.admit(&packet, raw_ts) {
                            continue;
                        }
                        // Apply program filter if configured. Skip the packet
                        // entirely when the filter eats it (no target-program
                        // bytes in this datagram).
                        let payload = if let Some(filter) = program_filter.as_mut() {
                            match filter.filter_packet(&packet, &mut filter_scratch) {
                                Some(b) => b,
                                None => continue,
                            }
                        } else {
                            packet.data
                        };

                        // Hand to the transcode chain (codec thread) if
                        // configured, otherwise pass through to the
                        // downstream pipeline (CBR padder, PID rewrites,
                        // sink). The chain runs encoders off the Tokio
                        // runtime so heavy encode bursts don't leak
                        // scheduling jitter to other tasks; output
                        // arrives asynchronously and we drain it inline
                        // here.
                        let need_strip = transcode_chain.is_some();
                        let payload = if let Some(chain) = transcode_chain.as_ref() {
                            const RTP_HEADER_MIN: usize = 12;
                            let ts_in: &[u8] = if packet.is_raw_ts {
                                &payload[..]
                            } else if payload.len() > RTP_HEADER_MIN {
                                &payload[RTP_HEADER_MIN..]
                            } else {
                                continue;
                            };
                            if chain.try_submit(Bytes::copy_from_slice(ts_in)).is_err() {
                                stats.packets_dropped.fetch_add(1, Ordering::Relaxed);
                            }
                            // Drain whatever the codec thread has produced
                            // since last poll — all of it, as one payload
                            // (`TranscodeChain::try_recv_ready`). If
                            // nothing's ready yet, skip this iteration —
                            // encoded output will come on a later one.
                            let Some(transcoded) =
                                transcode_chain.as_mut().and_then(|c| c.try_recv_ready())
                            else {
                                continue;
                            };
                            // Apply CBR null padding to the transcoded
                            // bytes, then forward.
                            let final_bytes = match null_padder.as_mut() {
                                Some(padder) => {
                                    let mut pad_out: Vec<u8> = Vec::new();
                                    padder.process(&transcoded, &mut pad_out);
                                    Bytes::from(pad_out)
                                }
                                None => transcoded,
                            };
                            if final_bytes.is_empty() {
                                continue;
                            }
                            final_bytes
                        } else {
                            payload
                        };

                        // Per-program role-keyed PID rewrite (passthrough only).
                        let payload = if let Some(rw) = pid_overrides_rewriter.as_mut() {
                            let temp = RtpPacket {
                                data: payload,
                                sequence_number: packet.sequence_number,
                                rtp_timestamp: packet.rtp_timestamp,
                                recv_time_us: packet.recv_time_us,
                                is_raw_ts: packet.is_raw_ts || need_strip,
                                upstream_seq: None,
                                upstream_leg_id: None,
                                sender_timestamp_us: None,
                            };
                            match rw.process_packet(&temp, &mut overrides_scratch) {
                                Some(b) => b,
                                None => continue,
                            }
                        } else {
                            payload
                        };

                        // Apply PID remap last so audio/video replacers saw the
                        // original PIDs in the source PMT. need_strip implies
                        // the bytes are now raw TS (RTP header was discarded).
                        let payload = if let Some(remapper) = pid_remapper.as_mut() {
                            let temp = RtpPacket {
                                data: payload,
                                sequence_number: packet.sequence_number,
                                rtp_timestamp: packet.rtp_timestamp,
                                recv_time_us: packet.recv_time_us,
                                is_raw_ts: packet.is_raw_ts || need_strip,
                                upstream_seq: None,
                                upstream_leg_id: None,
                                sender_timestamp_us: None,
                            };
                            match remapper.process_packet(&temp, &mut remap_scratch) {
                                Some(b) => b,
                                None => continue,
                            }
                        } else {
                            payload
                        };

                        if let Some(ref mut db) = delay_buf {
                            db.push_for_output(
                                RtpPacket {
                                    data: payload,
                                    sequence_number: packet.sequence_number,
                                    rtp_timestamp: packet.rtp_timestamp,
                                    recv_time_us: packet.recv_time_us,
                                    is_raw_ts: packet.is_raw_ts,
                                    upstream_seq: None,
                                    upstream_leg_id: None,
                                    sender_timestamp_us: None,
                                },
                                now_us(),
                                stats,
                                events,
                                &config.id,
                            );
                        } else {
                            payloads_to_send.push((payload, packet.recv_time_us));
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        stats.packets_dropped.fetch_add(n, Ordering::Relaxed);
                        tracing::warn!(
                            "SRT output '{}' lagged, dropped {n} packets",
                            config.id
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        tracing::info!(
                            "SRT output '{}' broadcast channel closed",
                            config.id
                        );
                        drop(send_tx);
                        let _ = send_handle.await;
                        return Ok(false);
                    }
                }
            }
            _ = &mut delay_sleep, if delay_buf.as_ref().is_some_and(|db| db.len() > 0) => {
                let db = delay_buf.as_mut().unwrap();
                let now = now_us();
                for packet in db.drain_ready(now) {
                    payloads_to_send.push((packet.data, packet.recv_time_us));
                }
            }
        }

        // Send all collected payloads to the SRT send task, an RTP-framed
        // stream fitted to the live message first (`KeepaliveGate::fit`).
        for (payload, recv_time_us) in keepalive_gate.fit(payloads_to_send) {
            match send_tx.try_send((payload, recv_time_us)) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    stats.packets_dropped.fetch_add(1, Ordering::Relaxed);
                    send_queue_dropped += 1;
                    let now = Instant::now();
                    let due = send_queue_warned_at
                        .is_none_or(|t| now.duration_since(t) >= SEND_QUEUE_WARN_INTERVAL);
                    if due {
                        send_queue_warned_at = Some(now);
                        // Attribute the drop to the bound that actually
                        // rejected it. The two have opposite remedies —
                        // slots means the srt-io task is not draining fast
                        // enough, bytes means this publisher's items are
                        // large enough that 8 MiB is the binding constraint
                        // (crossover is 2048 B/item) — and the old wording
                        // asserted the first unconditionally, which a
                        // byte-bound rejection can contradict outright:
                        // that one fires with a nearly empty queue and a
                        // perfectly healthy io task.
                        let by_bytes = send_tx.byte_bound_rejections();
                        tracing::warn!(
                            output_id = %config.id,
                            dropped_total = send_queue_dropped,
                            dropped_by_byte_bound = by_bytes,
                            dropped_by_slot_bound =
                                send_queue_dropped.saturating_sub(by_bytes),
                            queued_bytes = send_tx.queued_bytes(),
                            capacity = SRT_SEND_QUEUE_CAPACITY,
                            max_bytes = SRT_SEND_QUEUE_MAX_BYTES,
                            "SRT output send queue full — discarding egress packets; \
                             compare dropped_by_slot_bound (the srt-io task is not \
                             draining fast enough to absorb the source's burst, a large \
                             IDR access unit being the usual cause) against \
                             dropped_by_byte_bound (this publisher's items are large \
                             enough that the 8 MiB ceiling binds before the slot count)"
                        );
                    }
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    tracing::warn!(
                        "SRT output '{}' connection lost, will reconnect",
                        config.id
                    );
                    got_connection_lost = true;
                    break;
                }
            }
        }
        if got_connection_lost {
            break true;
        }
    };

    drop(send_tx);
    let _ = send_handle.await;
    Ok(connection_lost)
}

// ---------------------------------------------------------------------------
// Dual-leg SRT output with SMPTE 2022-7 duplication
// ---------------------------------------------------------------------------

/// What the other leg of a 2022-7 SRT output pair is doing when one leg is
/// lost: `details.other_leg` on the leg-lost event.
///
/// `queued` is the other leg's verdict on the same payload that found this
/// leg gone ([`redundant_leg_takes`]): `Some(true)` queued, or shed on
/// backpressure (a full queue is a live leg); `Some(false)` its send task is
/// gone; `None` no socket attached, the leg being re-acquired. Only a leg
/// that took the payload is carrying.
///
/// Both legs' verdicts are taken before either loss is handled
/// ([`redundant_legs_lost`]). Handled leg by leg, a pair whose legs died
/// together — the receiving edge restarting, a shared uplink dropping —
/// would have its first leg's event say the other carries at exactly the
/// moment the output goes dark.
fn redundant_other_leg_state(queued: Option<bool>) -> &'static str {
    match queued {
        Some(true) => "carrying",
        Some(false) | None => "down",
    }
}

/// The legs one payload found lost, each with `details.other_leg` for its
/// event ([`redundant_other_leg_state`]), from both legs' verdicts on that
/// payload. A leg is lost when its send task is gone (`Some(false)`); an
/// absent leg (`None`) is already being re-acquired, and a full queue
/// (`Some(true)`) is backpressure, not a loss.
fn redundant_legs_lost(queued: [Option<bool>; 2]) -> [Option<&'static str>; 2] {
    [
        (queued[0] == Some(false)).then(|| redundant_other_leg_state(queued[1])),
        (queued[1] == Some(false)).then(|| redundant_other_leg_state(queued[0])),
    ]
}

/// One attached leg's verdict on a payload, for [`redundant_legs_lost`]:
/// `true` when its queue took the payload, or shed it because it was full;
/// `false` when its send task is gone.
///
/// `Full` and `Closed` are **different verdicts** and must not both mean
/// "this leg is lost". `Full` is backpressure — the queue doing exactly its
/// job, shedding a packet while the leg stays up, counted in
/// `packets_dropped` — and treating it as a lost leg violates the node-wide
/// rule that slow consumers see dropped packets, never cascading teardown.
/// Only `Closed` (the leg's send task has died) is a liveness verdict.
///
/// This mattered little while `Full` needed 4096 queued whole access units
/// (~164 MB, effectively unreachable). The 8 MiB ceiling makes it ~56-66
/// IDRs, which an ordinary burst against a briefly-stalled srt-io task
/// reaches — so a transient drain stall would otherwise become a lost leg
/// plus an operator alarm, on precisely the source class that ceiling was
/// written for.
fn redundant_leg_takes(
    tx: &SendQueueTx,
    item: (Bytes, u64),
    stats: &OutputStatsAccumulator,
) -> bool {
    match tx.try_send(item) {
        Ok(()) => true,
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
            stats.packets_dropped.fetch_add(1, Ordering::Relaxed);
            true
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// Raise the Warning for a lost leg of a 2022-7 SRT output. The leg is
/// re-acquired [`LEG_REACQUIRE_DELAY`] later while the other leg carries on.
///
/// The message is fixed per leg. The manager folds an unacknowledged event
/// into an existing row with the same message, and `details` are not part of
/// that key, so a message that varied with the other leg's state would split
/// one leg's losses across rows. The other leg's state rides in `details`.
///
/// The error code is distinct from the RTP input's flow-scoped
/// `redundancy_leg_dropped`, so a manager Routine filtered on that code does
/// not start firing on an output's legs as well.
fn emit_redundant_output_leg_lost(
    events: &EventSender,
    output_id: &str,
    leg: u8,
    mode: SrtMode,
    other_leg: &'static str,
) {
    events.emit_output_with_details(
        EventSeverity::Warning,
        category::REDUNDANCY,
        format!("SRT output '{output_id}' 2022-7 leg {leg} lost; reconnecting"),
        output_id,
        serde_json::json!({
            "error_code": "redundancy_output_leg_lost",
            "leg": leg,
            "mode": format!("{mode:?}"),
            "other_leg": other_leg,
        }),
    );
}

/// Spawn leg `leg`'s send task: it drains the leg's queue into the socket
/// and returns on the first send error that is not transient backpressure.
///
/// Both legs carry identical data, so only one counts what the output sends
/// (`packets_sent`, `bytes_sent`, latency). Leg 1 always counts; on a send
/// error it sets `leg1_lost` before it returns, so leg 2, which counts
/// whenever `leg1_lost` is set, takes over at once. Leg 2 counts a transient
/// drop only while it counts: until then leg 1 carries the duplicate.
///
/// `leg_sent` counts every item this leg's socket took, whichever leg counts
/// the output's: what a listener leg's stale-accept verdict judges the ACKs
/// against ([`sends_unacknowledged`]).
fn spawn_redundant_send_task(
    leg: u8,
    socket: Arc<SrtSocket>,
    stats: Arc<OutputStatsAccumulator>,
    leg1_lost: Arc<AtomicBool>,
    leg_sent: Arc<AtomicU64>,
    output_id: String,
) -> (SendQueueTx, JoinHandle<()>) {
    let (tx, mut rx) = send_queue();
    let task = tokio::spawn(async move {
        while let Some((data, recv_time_us)) = rx.recv().await {
            let counts = leg == 1 || leg1_lost.load(Ordering::Relaxed);
            match srt_send_chunked(&socket, &data).await {
                Ok(sent) => {
                    leg_sent.fetch_add(1, Ordering::Relaxed);
                    if counts {
                        stats.packets_sent.fetch_add(1, Ordering::Relaxed);
                        stats.bytes_sent.fetch_add(sent as u64, Ordering::Relaxed);
                        stats.record_latency(recv_time_us);
                    }
                }
                Err(e) if is_transient_backpressure(&e) => {
                    if counts {
                        stats.packets_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(e) => {
                    tracing::warn!("SRT output '{output_id}' leg{leg} send error: {e}");
                    if leg == 1 {
                        leg1_lost.store(true, Ordering::Relaxed);
                    }
                    break;
                }
            }
        }
    });
    (tx, task)
}

/// What arming and attaching a 2022-7 output's legs needs, borrowed for the
/// life of the output.
#[derive(Clone, Copy)]
struct RedundantOutputCtx<'a> {
    config: &'a SrtOutputConfig,
    redundancy: &'a SrtRedundancyConfig,
    /// The legs' own token, a child of the output's: it stops the
    /// acquisitions and the pollers, and is cancelled at teardown however
    /// the loop ended.
    cancel: &'a CancellationToken,
    events: &'a EventSender,
    /// The loop's own view of which legs are attached, for the slow-connect
    /// Warnings and the connect observers, which run inside the
    /// acquisitions.
    leg_up: &'a [AtomicBool; 2],
    /// The output's own `connect_failures`, which the stats read
    /// (`connect_failed` past the threshold): leg 1's count while leg 2 is
    /// not attached, and 0 while it is ([`Self::publish_connect_failures`]).
    connect_failures: &'a AtomicU32,
    /// Leg 1's consecutive failed connect attempts, stored 0 whenever leg 1
    /// attaches.
    leg1_attempts: &'a AtomicU32,
    /// Leg 2's, for its observer alone: nothing reads the count.
    leg2_attempts: &'a AtomicU32,
}

impl<'a> RedundantOutputCtx<'a> {
    fn params(&self, leg: u8) -> SrtConnectionParams<'a> {
        if leg == 1 {
            SrtConnectionParams::from(self.config)
        } else {
            SrtConnectionParams::from(self.redundancy)
        }
    }

    fn up(&self, leg: u8) -> &'a AtomicBool {
        &self.leg_up[if leg == 1 { 0 } else { 1 }]
    }

    /// Put leg 1's count of failed attempts on the output's own while leg 2
    /// is not attached, and 0 while it is: an output leg 2 carries is in
    /// service, and the stats put `connect_failed` ahead of `idle`, so with
    /// leg 1's count there it read CONNECT FAILED whenever its flow had
    /// nothing to send. Called on every change to either.
    fn publish_connect_failures(&self) {
        let count = if self.up(2).load(Ordering::Relaxed) {
            0
        } else {
            self.leg1_attempts.load(Ordering::Relaxed)
        };
        self.connect_failures.store(count, Ordering::Relaxed);
    }
}

/// Start one acquisition of leg `leg` ([`acquire_redundant_leg`]). With
/// `warn_after` (the first acquisition, in either mode) a Warning is raised
/// once the leg has not connected for that long, and the leg keeps trying;
/// a re-arm after a loss passes `None`, as the leg-lost event has already
/// said the leg is down. A caller leg reports every failed attempt, on
/// every acquisition, to [`output_leg_connect_observer`].
fn arm_output_leg<'a>(
    ctx: &RedundantOutputCtx<'a>,
    leg: u8,
    listener: Option<srt_transport::SrtListener>,
    delay: Duration,
    warn_after: Option<Duration>,
) -> LegAcquire<'a> {
    let ctx = *ctx;
    let params = ctx.params(leg);
    let other_up = ctx.up(if leg == 1 { 2 } else { 1 });
    let slow = warn_after.map(|after| {
        let mode = *params.mode;
        let warn: Box<dyn FnOnce() + Send + 'a> = Box::new(move || {
            let output_id = &ctx.config.id;
            tracing::warn!(
                "SRT output '{output_id}' 2022-7 leg {leg} did not connect within {after:?}; still trying"
            );
            ctx.events.emit_output_with_details(
                EventSeverity::Warning,
                category::SRT,
                format!(
                    "SRT output '{output_id}' 2022-7 leg {leg} did not connect within {after:?}; still trying"
                ),
                output_id,
                serde_json::json!({
                    "mode": format!("{mode:?}"),
                    "leg": leg,
                    "after_ms": after.as_millis() as u64,
                    "other_leg": if other_up.load(Ordering::Relaxed) { "carrying" } else { "down" },
                }),
            );
        });
        (after, warn)
    });
    let observer = output_leg_connect_observer(ctx, leg);
    acquire_redundant_leg(params, listener, delay, ctx.cancel, observer, slow)
}

/// Leg `leg`'s per-attempt connect observer, called after each failed
/// attempt of a caller or rendezvous leg (a listener leg has none). It
/// stores the acquisition's count of consecutive failures — leg 1's on the
/// output's `connect_failures` while leg 2 is not attached
/// ([`RedundantOutputCtx::publish_connect_failures`]), leg 2's on a scratch
/// counter — and raises
/// `srt_output_peer_unreachable` naming the leg when [`peer_unreachable_due`],
/// as the single-leg caller output does: a Warning while the other leg is
/// attached, since the output is then on air, and a Critical otherwise.
/// Each acquisition counts from 1 again, so a lost leg whose peer does not
/// come back raises it afresh.
///
/// Before, the legs passed no observer: a caller leg whose peer never
/// answered said so once, in the 15 s Warning of its first acquisition, and
/// a leg lost and re-dialled said nothing after its leg-lost event however
/// long the peer stayed away.
fn output_leg_connect_observer<'a>(
    ctx: RedundantOutputCtx<'a>,
    leg: u8,
) -> impl FnMut(u32, &anyhow::Error) + Send + 'a {
    let params = ctx.params(leg);
    let (mode, remote_addr) = (*params.mode, params.remote_addr.unwrap_or(""));
    let counter = if leg == 1 { ctx.leg1_attempts } else { ctx.leg2_attempts };
    let other_up = ctx.up(if leg == 1 { 2 } else { 1 });
    move |attempt: u32, err: &anyhow::Error| {
        counter.store(attempt, Ordering::Relaxed);
        if leg == 1 {
            ctx.publish_connect_failures();
        }
        if !peer_unreachable_due(attempt) {
            return;
        }
        let output_id = &ctx.config.id;
        let carrying = other_up.load(Ordering::Relaxed);
        tracing::warn!(
            "SRT output '{output_id}' 2022-7 leg {leg} cannot reach its peer: \
             {attempt} consecutive connection attempts failed: {err}"
        );
        ctx.events.emit_output_with_details(
            if carrying { EventSeverity::Warning } else { EventSeverity::Critical },
            category::SRT,
            peer_unreachable_message(output_id, Some(leg), attempt),
            output_id,
            serde_json::json!({
                "error_code": "srt_output_peer_unreachable",
                "output_id": output_id,
                "remote_addr": remote_addr,
                "attempts": attempt,
                "error": err.to_string(),
                "leg": leg,
                "mode": format!("{mode:?}"),
                "other_leg": if carrying { "carrying" } else { "down" },
            }),
        );
    }
}

/// A 2022-7 output's listener leg's stale-accept verdict in flight
/// ([`sends_unacknowledged`]), polled by the loop from the leg's attach
/// until it answers: `true` when the caller left the leg's first sends
/// unacknowledged. Allocated once per attach, never per packet.
type LegStaleCheck = std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>;

/// Attach leg `leg`'s new socket: mark it up, start its stats poller (into
/// `srt_stats` for leg 1, `srt_leg2_stats` for leg 2) and its send task,
/// and raise its connected Info, on every attach. Returns the leg's queue,
/// its send task, the token that stops its poller and, on a listener leg,
/// its stale-accept verdict.
///
/// A listener leg's caller is judged as the single-leg listener output
/// judges one it cannot probe: by the ACKs to the leg's own first sends,
/// within [`PROBE_WINDOW`] of the first ([`sends_unacknowledged`]). Each
/// leg re-accepts on every loss, and its listener's backlog keeps
/// accepting while the leg is attached — srt-transport queues up to 16
/// accepted connections — so a re-arm can take a connection whose caller
/// timed out its handshake, or gave up on it, long before. Attached
/// unjudged, such a leg sent into nothing until libsrt's idle timeout
/// (`peer_idle_timeout_secs`, 30 s by default) and only then re-accepted.
fn attach_output_leg(
    ctx: &RedundantOutputCtx<'_>,
    leg: u8,
    socket: &Arc<SrtSocket>,
    stats: &Arc<OutputStatsAccumulator>,
    leg1_lost: &Arc<AtomicBool>,
) -> (SendQueueTx, JoinHandle<()>, CancellationToken, Option<LegStaleCheck>) {
    let params = ctx.params(leg);
    let output_id = &ctx.config.id;
    ctx.up(leg).store(true, Ordering::Relaxed);
    if leg == 1 {
        ctx.leg1_attempts.store(0, Ordering::Relaxed);
    }
    ctx.publish_connect_failures();
    let poller = ctx.cancel.child_token();
    let cache = if leg == 1 {
        stats.srt_stats_cache.clone()
    } else {
        stats.srt_leg2_stats_cache.clone()
    };
    spawn_srt_stats_poller(socket.clone(), cache, None, poller.clone());
    let leg_sent = Arc::new(AtomicU64::new(0));
    let (tx, task) = spawn_redundant_send_task(
        leg,
        socket.clone(),
        stats.clone(),
        leg1_lost.clone(),
        leg_sent.clone(),
        output_id.clone(),
    );
    let stale = (*params.mode == SrtMode::Listener).then(|| {
        let socket = socket.clone();
        Box::pin(async move { sends_unacknowledged(&socket, &leg_sent).await }) as LegStaleCheck
    });
    tracing::info!(
        "SRT output '{output_id}' leg{leg} connected: mode={:?} local={}",
        params.mode,
        params.local_addr.unwrap_or("auto"),
    );
    // Leg 2's own message: the manager folds an event into an unacknowledged
    // row with the same message, so leg 1's text would hide this one in leg
    // 1's row.
    let message = if leg == 1 {
        format!("SRT output '{output_id}' connected")
    } else {
        format!("SRT output '{output_id}' 2022-7 leg 2 connected")
    };
    ctx.events.emit_output_with_details(
        EventSeverity::Info,
        category::SRT,
        message,
        output_id,
        serde_json::json!({
            "mode": format!("{:?}", params.mode),
            "leg": leg,
            "local_addr": params.local_addr.unwrap_or("auto"),
        }),
    );
    (tx, task, poller, stale)
}

/// Whether `socket`, just accepted on listener leg `leg` (`listener` handed
/// back; `None` on a caller leg, whose connect is always fresh), is one
/// libsrt has already given up: a connection the listener's backlog held
/// while the leg was attached, whose caller then went silent past the idle
/// timeout. The loop closes it and accepts the next at once, raising
/// neither a connected Info nor, at its first send, a leg-lost Warning.
fn accepted_gone(
    ctx: &RedundantOutputCtx<'_>,
    leg: u8,
    socket: &SrtSocket,
    listener: &Option<srt_transport::SrtListener>,
) -> bool {
    let gone = listener.is_some() && socket_is_gone(socket);
    if gone {
        tracing::info!(
            "SRT output '{}' 2022-7 leg {leg}: accepted a connection libsrt had already given \
             up ({:?}), accepting the next",
            ctx.config.id,
            socket.status(),
        );
    }
    gone
}

/// Detach leg `leg`: mark it down, stop its poller, drop its queue (its
/// send task ends once it has drained it) and close its socket.
async fn detach_output_leg(
    ctx: &RedundantOutputCtx<'_>,
    leg: u8,
    socket: &mut Option<Arc<SrtSocket>>,
    tx: &mut Option<SendQueueTx>,
    poller: &mut Option<CancellationToken>,
) {
    ctx.up(leg).store(false, Ordering::Relaxed);
    ctx.publish_connect_failures();
    if let Some(poller) = poller.take() {
        poller.cancel();
    }
    *tx = None;
    if let Some(socket) = socket.take() {
        let _ = socket.close().await;
    }
}

/// Detach lost leg `leg` and raise its Warning; the caller re-arms it.
async fn lose_output_leg(
    ctx: &RedundantOutputCtx<'_>,
    leg: u8,
    other_leg: &'static str,
    socket: &mut Option<Arc<SrtSocket>>,
    tx: &mut Option<SendQueueTx>,
    poller: &mut Option<CancellationToken>,
) {
    detach_output_leg(ctx, leg, socket, tx, poller).await;
    emit_redundant_output_leg_lost(ctx.events, &ctx.config.id, leg, *ctx.params(leg).mode, other_leg);
}

/// Detach listener leg `leg`, whose caller left its first sends
/// unacknowledged ([`attach_output_leg`]), and raise its Warning; the loop
/// re-arms the leg to accept at once, as the single-leg listener output
/// re-accepts.
///
/// The message names the leg and is fixed per leg, as the leg-lost one is,
/// so each leg's stale accepts fold into a row of their own. `other_leg` is
/// the other leg's attach state: `carrying` or `down`. A stale accept is
/// no loss of a working leg, so neither the leg-lost Warning nor, when no
/// leg is left, `disconnected` is raised for it — as the single-leg output
/// raises only its stale Warning.
async fn drop_stale_output_leg(
    ctx: &RedundantOutputCtx<'_>,
    leg: u8,
    socket: &mut Option<Arc<SrtSocket>>,
    tx: &mut Option<SendQueueTx>,
    poller: &mut Option<CancellationToken>,
) {
    let output_id = &ctx.config.id;
    let carrying = ctx.up(if leg == 1 { 2 } else { 1 }).load(Ordering::Relaxed);
    tracing::info!(
        "SRT output '{output_id}' 2022-7 leg {leg}: no ACK received 3s after its first send, \
         stale connection, re-accepting..."
    );
    detach_output_leg(ctx, leg, socket, tx, poller).await;
    ctx.events.emit_output_with_details(
        EventSeverity::Warning,
        category::SRT,
        format!("SRT output '{output_id}' 2022-7 leg {leg} stale connection detected"),
        output_id,
        serde_json::json!({
            "mode": format!("{:?}", ctx.params(leg).mode),
            "leg": leg,
            "other_leg": if carrying { "carrying" } else { "down" },
        }),
    );
}

/// Core send loop for dual-leg SRT output with SMPTE 2022-7 packet duplication.
///
/// Two independent SRT legs (leg 1 from the main config, leg 2 from the
/// redundancy config), each accepted or dialled on its own
/// ([`acquire_redundant_leg`]) from the start, so either leg alone carries.
/// Listener-mode legs bind once and re-accept on that listener; caller-mode
/// legs re-dial with exponential back-off. A leg that has not connected
/// `leg_connect_warn_after` into its first acquisition raises a Warning and
/// keeps trying. A caller leg reports every failed attempt
/// ([`output_leg_connect_observer`]). A listener leg's caller is judged by
/// the ACKs to the leg's first sends and, when none come, dropped as stale
/// and the leg re-armed at once ([`attach_output_leg`]); a connection libsrt
/// has already given up is closed as it is accepted ([`accepted_gone`]).
/// Each attached leg gets its own send task and queue, following the same
/// pattern as the single-leg output.
///
/// The delay buffer is resolved once, then the broadcast subscribed, both
/// before either leg is armed: `TargetFrames` waits up to 5 s for a frame
/// rate, and that wait neither fills the subscription nor holds a connected
/// leg silent. The loop then runs whether or not a leg is attached; with
/// none it discards what it receives without counting it, so the output
/// reads `waiting`, not `dropping` — a broadcast lag included.
///
/// Each leg runs its own SRT stats poller from each attach until it is lost:
/// leg 1 publishes `srt_stats`, leg 2 `srt_leg2_stats`.
///
/// A leg whose send task dies raises a `redundancy` Warning
/// ([`emit_redundant_output_leg_lost`]) and is re-acquired
/// [`LEG_REACQUIRE_DELAY`] later, while the other leg carries on. A loss
/// that leaves neither leg attached also raises "disconnected". A listener
/// whose accept channel has closed can never accept again: that leg is
/// logged and not re-armed, as the single-leg output logs it, and the task
/// returns only once both legs have failed so.
///
/// Stats counting: only one leg counts `packets_sent`, `bytes_sent` and the
/// latency, since both carry identical data — leg 1 while it is attached,
/// leg 2 whenever leg 1 is not ([`spawn_redundant_send_task`]). Around a
/// handoff a packet can be counted twice or not at all, bounded by the
/// legs' queues: when leg 1 fails, by how far the two queues were apart;
/// when leg 1 re-attaches, by what leg 2 still holds, which neither counts.
/// That is stats only.
async fn srt_output_redundant_loop(
    config: &SrtOutputConfig,
    broadcast_tx: &broadcast::Sender<RtpPacket>,
    stats: Arc<OutputStatsAccumulator>,
    cancel: CancellationToken,
    events: &EventSender,
    _flow_id: &str,
    frame_rate_rx: Option<tokio::sync::watch::Receiver<Option<f64>>>,
    // Redundant 2022-7 path is passthrough-only (no replacers); kept
    // for signature parity with the single-leg loop.
    _active_input_rx: tokio::sync::watch::Receiver<String>,
    // When a leg's first acquisition warns that it has not connected:
    // `LEG_CONNECT_WARN_AFTER`, shorter only in tests.
    leg_connect_warn_after: Duration,
) -> anyhow::Result<()> {
    let redundancy = config
        .redundancy
        .as_ref()
        .expect("redundancy config must be present");

    // Persistent listeners for any legs in listener mode, handed to each
    // leg's acquisition and back on every attach so the ports stay bound.
    let listener_leg1 = if config.mode == SrtMode::Listener {
        Some(bind_srt_listener_for_output(config).await?)
    } else {
        None
    };
    let listener_leg2 = if redundancy.mode == SrtMode::Listener {
        Some(bind_srt_listener_for_redundancy(redundancy).await?)
    } else {
        None
    };

    // Optional MPTS → SPTS program filter (shared across both legs and across reconnects).
    let mut program_filter = config.program_number.map(|n| {
        tracing::info!(
            "SRT output '{}' (2022-7): program filter enabled, target program_number = {}",
            config.id, n
        );
        TsProgramFilter::new(n)
    });
    let mut filter_scratch: Vec<u8> = Vec::new();
    // Both legs send the same datagrams, so they share the stream's framing.
    let mut keepalive_gate = KeepaliveGate::default();

    // Optional PID remapper. Both legs must emit identical payloads for the
    // receiver merger to dedupe by seq; a single remapper fed by both legs
    // guarantees that.
    let mut pid_remapper = build_pid_remapper(config);
    let mut pid_overrides_rewriter = build_pid_overrides_rewriter(config);
    let mut remap_scratch: Vec<u8> = Vec::new();
    let mut overrides_scratch: Vec<u8> = Vec::new();

    // Optional output delay buffer for stream synchronization, resolved
    // before the subscription and before either leg is armed.
    let resolved = if let Some(ref delay) = config.delay {
        resolve_output_delay(delay, &config.id, frame_rate_rx.clone(), &cancel).await
    } else {
        None
    };
    let (mut delay_buf, _frame_rate_watch) = match resolved {
        Some((buf, watch)) => (Some(buf), watch),
        None => (None, None),
    };
    let mut rx = broadcast_tx.subscribe();

    // Set by leg 1's send task when a send fails, and by the loop whenever
    // leg 1 is lost; cleared when leg 1 attaches, before its task starts.
    // While it is set leg 2's task counts what the output sends, so a pair
    // carried by leg 2 alone never reads idle; it starts set, so leg 2
    // counts until leg 1 carries. It is kept beside `leg_up`, the loop's
    // own attach view, because leg 1's task sets it at its send error,
    // before the loop sees the queue `Closed`, and leg 2's task reads it per
    // item. It is never set when a queue closes at teardown, so a normal
    // stop does not make leg 2 count what it drains on top of what leg 1
    // drained. An AtomicBool, not a CancellationToken: `is_cancelled` takes
    // a lock.
    let leg1_lost = Arc::new(AtomicBool::new(true));
    let leg_up = [AtomicBool::new(false), AtomicBool::new(false)];
    let (leg1_attempts, leg2_attempts) = (AtomicU32::new(0), AtomicU32::new(0));
    // Cancelled at teardown whether or not `cancel` was, so a pending
    // acquisition can be let finish (see the end of this function).
    let legs_cancel = cancel.child_token();
    let ctx = RedundantOutputCtx {
        config,
        redundancy,
        cancel: &legs_cancel,
        events,
        leg_up: &leg_up,
        connect_failures: &stats.connect_failures,
        leg1_attempts: &leg1_attempts,
        leg2_attempts: &leg2_attempts,
    };

    // Each leg's state in locals of its own, so the select! below borrows
    // each leg's acquisition mutably on its own.
    let mut acquire1 =
        Some(arm_output_leg(&ctx, 1, listener_leg1, Duration::ZERO, Some(leg_connect_warn_after)));
    let mut acquire2 =
        Some(arm_output_leg(&ctx, 2, listener_leg2, Duration::ZERO, Some(leg_connect_warn_after)));
    // A leg's listener, held from its attach until its next re-arm.
    let (mut listener1, mut listener2) = (None, None);
    let (mut sock1, mut sock2): (Option<Arc<SrtSocket>>, Option<Arc<SrtSocket>>) = (None, None);
    let (mut tx1, mut tx2): (Option<SendQueueTx>, Option<SendQueueTx>) = (None, None);
    let (mut poller1, mut poller2): (Option<CancellationToken>, Option<CancellationToken>) =
        (None, None);
    // A listener leg's stale-accept verdict, from its attach until it
    // answers or the leg is lost.
    let (mut stale1, mut stale2): (Option<LegStaleCheck>, Option<LegStaleCheck>) = (None, None);
    // Leg 1's send task is awaited at the end, so what it has queued goes
    // out; leg 2's, as before, is not.
    let mut task1: Option<JoinHandle<()>> = None;
    // A leg whose listener has failed for good.
    let (mut dead1, mut dead2) = (false, false);

    let delay_sleep = tokio::time::sleep(Duration::from_secs(86400));
    tokio::pin!(delay_sleep);

    // Packet forwarding loop — runs until cancel, the broadcast closing, or
    // both legs' listeners failing.
    let outcome = loop {
        if let Some(ref db) = delay_buf
            && let Some(release_us) = db.next_release_time() {
                let now = now_us();
                let wait = release_us.saturating_sub(now);
                delay_sleep.as_mut().reset(Instant::now() + Duration::from_micros(wait));
            }

        let mut payloads_to_send: Vec<(Bytes, u64)> = Vec::new();
        // Set when the gate held this turn's keepalive back.
        let mut held_keepalive = false;

        tokio::select! {
            _ = cancel.cancelled() => {
                tracing::info!("SRT output '{}' (redundant) stopping (cancelled)", config.id);
                break Ok(());
            }
            acquired = async { acquire1.as_mut().expect("armed").await }, if acquire1.is_some() => {
                acquire1 = None;
                match acquired {
                    LegAcquired::Connected(socket, listener) if accepted_gone(&ctx, 1, &socket, &listener) => {
                        let _ = socket.close().await;
                        acquire1 = Some(arm_output_leg(&ctx, 1, listener, Duration::ZERO, None));
                    }
                    LegAcquired::Connected(socket, listener) => {
                        listener1 = listener;
                        // Counting moves back to leg 1 before its task starts.
                        leg1_lost.store(false, Ordering::Relaxed);
                        let (tx, task, poller, stale) = attach_output_leg(&ctx, 1, &socket, &stats, &leg1_lost);
                        (tx1, task1, poller1, stale1, sock1) =
                            (Some(tx), Some(task), Some(poller), stale, Some(socket));
                    }
                    // Produced only once `cancel` has fired; the cancel arm
                    // returns.
                    LegAcquired::Cancelled => {}
                    LegAcquired::Failed(e) => {
                        tracing::error!("SRT output '{}' leg1 accept failed: {e}", config.id);
                        dead1 = true;
                        if dead2 {
                            break Err(e);
                        }
                    }
                }
                continue;
            }
            acquired = async { acquire2.as_mut().expect("armed").await }, if acquire2.is_some() => {
                acquire2 = None;
                match acquired {
                    LegAcquired::Connected(socket, listener) if accepted_gone(&ctx, 2, &socket, &listener) => {
                        let _ = socket.close().await;
                        acquire2 = Some(arm_output_leg(&ctx, 2, listener, Duration::ZERO, None));
                    }
                    LegAcquired::Connected(socket, listener) => {
                        listener2 = listener;
                        // Leg 2's send task is not awaited at teardown, so
                        // its handle is let go.
                        let (tx, _task, poller, stale) = attach_output_leg(&ctx, 2, &socket, &stats, &leg1_lost);
                        (tx2, poller2, stale2, sock2) = (Some(tx), Some(poller), stale, Some(socket));
                    }
                    LegAcquired::Cancelled => {}
                    LegAcquired::Failed(e) => {
                        tracing::error!("SRT output '{}' leg2 accept failed: {e}", config.id);
                        dead2 = true;
                        if dead1 {
                            break Err(e);
                        }
                    }
                }
                continue;
            }
            stale = async { stale1.as_mut().expect("armed").await }, if stale1.is_some() => {
                stale1 = None;
                if stale {
                    drop_stale_output_leg(&ctx, 1, &mut sock1, &mut tx1, &mut poller1).await;
                    task1 = None;
                    leg1_lost.store(true, Ordering::Relaxed);
                    acquire1 = Some(arm_output_leg(&ctx, 1, listener1.take(), Duration::ZERO, None));
                }
                continue;
            }
            stale = async { stale2.as_mut().expect("armed").await }, if stale2.is_some() => {
                stale2 = None;
                if stale {
                    drop_stale_output_leg(&ctx, 2, &mut sock2, &mut tx2, &mut poller2).await;
                    acquire2 = Some(arm_output_leg(&ctx, 2, listener2.take(), Duration::ZERO, None));
                }
                continue;
            }
            result = rx.recv() => {
                match result {
                    // Keepalives only into a raw-TS stream (see
                    // `KeepaliveGate`). One held back still checks the legs
                    // below.
                    Ok(packet) if !keepalive_gate.admit(&packet, packet.is_raw_ts) => {
                        held_keepalive = true;
                    }
                    Ok(packet) => {
                        // Apply program filter if configured.
                        let recv_time_us = packet.recv_time_us;
                        let payload = if let Some(ref mut filter) = program_filter {
                            match filter.filter_packet(&packet, &mut filter_scratch) {
                                Some(b) => b,
                                None => continue,
                            }
                        } else {
                            packet.data
                        };

                        // Per-program role-keyed PID rewrite (passthrough
                        // only — the transcoded path runs through
                        // replacers earlier).
                        let payload = if let Some(ref mut rw) = pid_overrides_rewriter {
                            let temp = RtpPacket {
                                data: payload,
                                sequence_number: packet.sequence_number,
                                rtp_timestamp: packet.rtp_timestamp,
                                recv_time_us: packet.recv_time_us,
                                is_raw_ts: packet.is_raw_ts,
                                upstream_seq: None,
                                upstream_leg_id: None,
                                sender_timestamp_us: None,
                            };
                            match rw.process_packet(&temp, &mut overrides_scratch) {
                                Some(b) => b,
                                None => continue,
                            }
                        } else {
                            payload
                        };

                        // Apply PID remap so both legs carry the remapped bytes.
                        let payload = if let Some(ref mut remapper) = pid_remapper {
                            let temp = RtpPacket {
                                data: payload,
                                sequence_number: packet.sequence_number,
                                rtp_timestamp: packet.rtp_timestamp,
                                recv_time_us: packet.recv_time_us,
                                is_raw_ts: packet.is_raw_ts,
                                upstream_seq: None,
                                upstream_leg_id: None,
                                sender_timestamp_us: None,
                            };
                            match remapper.process_packet(&temp, &mut remap_scratch) {
                                Some(b) => b,
                                None => continue,
                            }
                        } else {
                            payload
                        };

                        if let Some(ref mut db) = delay_buf {
                            db.push_for_output(
                                RtpPacket {
                                    data: payload,
                                    sequence_number: packet.sequence_number,
                                    rtp_timestamp: packet.rtp_timestamp,
                                    recv_time_us: packet.recv_time_us,
                                    is_raw_ts: packet.is_raw_ts,
                                    upstream_seq: None,
                                    upstream_leg_id: None,
                                    sender_timestamp_us: None,
                                },
                                now_us(),
                                &stats,
                                events,
                                &config.id,
                            );
                        } else {
                            payloads_to_send.push((payload, recv_time_us));
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        // With no leg attached the output discards what it
                        // receives uncounted, a lag included: these were
                        // never going anywhere.
                        if tx1.is_some() || tx2.is_some() {
                            stats.packets_dropped.fetch_add(n, Ordering::Relaxed);
                        }
                        tracing::warn!(
                            "SRT output '{}' (redundant) lagged, dropped {n} packets",
                            config.id
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        tracing::info!(
                            "SRT output '{}' broadcast channel closed",
                            config.id
                        );
                        break Ok(());
                    }
                }
            }
            _ = &mut delay_sleep, if delay_buf.as_ref().is_some_and(|db| db.len() > 0) => {
                let db = delay_buf.as_mut().unwrap();
                let now = now_us();
                for packet in db.drain_ready(now) {
                    payloads_to_send.push((packet.data, packet.recv_time_us));
                }
            }
        }

        // Send to every attached leg. Each payload takes both legs' verdicts
        // first, and only then acts on a loss, so a leg's `other_leg` reads
        // what the other leg did with that same payload. A keepalive the gate
        // held back (`None`) sends nothing and takes each leg's verdict from
        // its socket instead: a send to a leg libsrt has given up fails, which
        // is how the keepalives found a leg lost while the input was silent.
        let held = held_keepalive.then_some(None);
        // Fitted once, ahead of both legs, so they carry the same numbers.
        let payloads_to_send = keepalive_gate.fit(payloads_to_send);
        for item in payloads_to_send.into_iter().map(Some).chain(held) {
            if tx1.is_none() && tx2.is_none() {
                // No leg attached: discard, counting nothing. Counted as
                // drops these would read `dropping` for an output that is
                // `waiting` for a peer, and before the legs were acquired on
                // their own the output was not even subscribed then.
                break;
            }
            let (queued1, queued2) = match item {
                Some((payload, recv_time_us)) => (
                    tx1.as_ref().map(|tx| {
                        redundant_leg_takes(tx, (payload.clone(), recv_time_us), &stats)
                    }),
                    tx2.as_ref()
                        .map(|tx| redundant_leg_takes(tx, (payload, recv_time_us), &stats)),
                ),
                None => (
                    sock1.as_deref().map(|s| !socket_is_gone(s)),
                    sock2.as_deref().map(|s| !socket_is_gone(s)),
                ),
            };
            let lost = redundant_legs_lost([queued1, queued2]);
            if lost == [None, None] {
                continue;
            }
            // Losses that leave no leg attached. Log the queue state that
            // produced them while the queues still exist, so a dark output
            // is always traceable to it.
            let none_left = (tx1.is_none() || lost[0].is_some())
                && (tx2.is_none() || lost[1].is_some());
            if none_left {
                tracing::warn!(
                    output_id = %config.id,
                    leg1_queued_bytes = tx1.as_ref().map(|t| t.queued_bytes()),
                    leg1_byte_bound_rejections = tx1.as_ref().map(|t| t.byte_bound_rejections()),
                    leg2_queued_bytes = tx2.as_ref().map(|t| t.queued_bytes()),
                    leg2_byte_bound_rejections = tx2.as_ref().map(|t| t.byte_bound_rejections()),
                    max_bytes = SRT_SEND_QUEUE_MAX_BYTES,
                    "SRT output all legs lost, re-acquiring each"
                );
            }
            // Each loss is raised here, and not from the leg's send task: at
            // teardown the sockets close while leg 2's task, which is never
            // awaited, may still be draining, and its send error then is no
            // lost leg.
            if let Some(other_leg) = lost[0] {
                lose_output_leg(&ctx, 1, other_leg, &mut sock1, &mut tx1, &mut poller1).await;
                stale1 = None;
                task1 = None;
                leg1_lost.store(true, Ordering::Relaxed);
                acquire1 = Some(arm_output_leg(&ctx, 1, listener1.take(), LEG_REACQUIRE_DELAY, None));
            }
            if let Some(other_leg) = lost[1] {
                lose_output_leg(&ctx, 2, other_leg, &mut sock2, &mut tx2, &mut poller2).await;
                stale2 = None;
                acquire2 = Some(arm_output_leg(&ctx, 2, listener2.take(), LEG_REACQUIRE_DELAY, None));
            }
            if none_left {
                events.emit_output_with_details(
                    EventSeverity::Warning, category::SRT,
                    format!("SRT output '{}' disconnected", config.id), &config.id,
                    serde_json::json!({
                        "mode": format!("{:?}", config.mode),
                        "redundant": true,
                    }),
                );
            }
        }
    };

    // Stop the pending acquisitions and let each finish beside the rest of
    // the teardown: dropped part-way through a caller's connect, one would
    // leave a connection nothing closes (`release_leg_acquire`). A pending
    // accept returns at once and closes the listener it holds. The pollers,
    // children of `legs_cancel`, stop with it, before the sockets close, so
    // neither leg's stats outlive its socket.
    legs_cancel.cancel();
    let attached = async move {
        drop(tx1);
        drop(tx2);
        if let Some(task) = task1 {
            let _ = task.await;
        }
        for socket in [&sock1, &sock2].into_iter().flatten() {
            let _ = socket.close().await;
        }
        for listener in [&listener1, &listener2].into_iter().flatten() {
            let _ = listener.close().await;
        }
    };
    tokio::join!(
        release_leg_acquire(acquire1, leg_release_bound(config.connect_timeout_secs)),
        release_leg_acquire(acquire2, leg_release_bound(redundancy.connect_timeout_secs)),
        attached
    );
    outcome
}

/// One step of the compressed-audio bridge for the SRT output's 302M mode.
///
/// Demuxes any TS packets in `packet`, decodes ADTS AAC frames into planar
/// f32 PCM, and feeds them through `S302mOutputPipeline::process_planar`.
/// The AAC decoder and the pipeline are both built lazily on the first
/// successfully-parsed AAC frame, once the sample rate and channel count
/// are known.
///
/// Mirrors `run_compressed_302m_step` in `output_rtp_audio.rs` — same
/// lifecycle, same lazy-init logic, same once-per-kind log deduplication.
fn srt_run_compressed_302m_step(
    packet: &RtpPacket,
    demuxer: &mut crate::engine::ts_demux::TsDemuxer,
    decoder: &mut Option<crate::engine::audio_decode::AacDecoder>,
    pipeline: &mut Option<S302mOutputPipeline>,
    config: &SrtOutputConfig,
    logged_init_failure: &mut bool,
    logged_decode_error: &mut Option<String>,
    decode_stats: &std::sync::Arc<crate::engine::audio_decode::DecodeStats>,
) {
    use crate::engine::audio_decode::AacDecoder;
    use crate::engine::ts_demux::DemuxedFrame;
    use crate::engine::ts_parse::strip_rtp_header;

    let ts_payload = strip_rtp_header(packet);
    if ts_payload.is_empty() {
        return;
    }
    let frames = demuxer.demux(ts_payload);
    if frames.is_empty() {
        return;
    }

    for frame in frames {
        let DemuxedFrame::Aac { data, .. } = frame else {
            continue;
        };

        if decoder.is_none() {
            let Some((profile, sri, cc)) = demuxer.cached_aac_config() else {
                if !*logged_init_failure {
                    tracing::warn!(
                        "SRT output '{}' (302M) AAC frame without cached config",
                        config.id
                    );
                    *logged_init_failure = true;
                }
                continue;
            };
            match AacDecoder::from_adts_config(profile, sri, cc) {
                Ok(d) => {
                    let sample_rate = d.sample_rate();
                    let channels = d.channels();
                    let input = InputFormat {
                        sample_rate,
                        bit_depth: crate::engine::audio_transcode::BitDepth::L24,
                        channels,
                    };
                    let out_channels = if channels == 1 { 2 } else { channels };
                    match S302mOutputPipeline::new(input, out_channels, 24, 4_000, config.pid_overrides.as_ref()) {
                        Ok(p) => {
                            tracing::info!(
                                "SRT output '{}' (302M) compressed bridge ready: \
                                 AAC-LC {sample_rate} Hz, {channels} ch -> 48000 Hz {out_channels} ch L24 302M",
                                config.id
                            );
                            *decoder = Some(d);
                            *pipeline = Some(p);
                        }
                        Err(e) => {
                            if !*logged_init_failure {
                                tracing::error!(
                                    "SRT output '{}' (302M) S302mOutputPipeline build failed: {e}",
                                    config.id
                                );
                                *logged_init_failure = true;
                            }
                            return;
                        }
                    }
                }
                Err(e) => {
                    if !*logged_init_failure {
                        tracing::error!(
                            "SRT output '{}' (302M) AAC decoder init failed: {e}",
                            config.id
                        );
                        *logged_init_failure = true;
                    }
                    return;
                }
            }
        }

        let (Some(dec), Some(p)) = (decoder.as_mut(), pipeline.as_mut()) else {
            continue;
        };

        decode_stats.inc_input();
        match dec.decode_frame(&data) {
            Ok(planar) => {
                decode_stats.inc_output();
                p.process_planar(&planar, packet.recv_time_us);
            }
            Err(e) => {
                decode_stats.inc_error();
                let kind = format!("{e}");
                if logged_decode_error.as_deref() != Some(kind.as_str()) {
                    tracing::warn!(
                        "SRT output '{}' (302M) AAC decode error: {e}",
                        config.id
                    );
                    *logged_decode_error = Some(kind);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Native libsrt SRT bonding (socket group) output
// ---------------------------------------------------------------------------

/// How long a bonded caller output that still cannot open any member waits
/// before raising `srt_bond_connect_failed` again: about the ~10 min the
/// single-socket caller's every-20th-attempt rule gives at its 30 s retry
/// cap. The group connect backs off only to 5 s, where every 20th attempt
/// would repeat it every ~100 s.
const BOND_CONNECT_FAILED_REPEAT: Duration = Duration::from_secs(600);

/// The message of `srt_bond_connect_failed`.
fn bond_connect_failed_message(output_id: &str, attempt: u32) -> String {
    format!(
        "SRT bonded output '{output_id}' cannot open any bonding member — {attempt} consecutive \
         connection attempts failed, still retrying"
    )
}

/// A bonded caller output's per-attempt connect observer, for
/// [`connect_srt_group_observed`]. A whole-group connect fails only when no
/// member can be started — every member's NIC missing, or libsrt opening
/// none of their sources (an address this host does not have, a fixed
/// source port in use) — and is retried forever, so this is the output's
/// only report of it. It stores the connect's count of consecutive failed
/// attempts on `connect_failures` (state `connect_failed` from
/// [`CONNECT_FAILED_THRESHOLD`](crate::srt::connection::CONNECT_FAILED_THRESHOLD)
/// on, as on the single-socket caller output), and raises a Critical
/// `srt_bond_connect_failed` at the threshold, then again each time
/// [`BOND_CONNECT_FAILED_REPEAT`] has passed since the last, naming each
/// member's source as resolved at that moment. Build one per connect, so
/// each episode raises it afresh.
///
/// Not `srt_output_peer_unreachable`: no peer was dialled — the members
/// could not be opened on this host. Before, the bonded caller output passed
/// no observer: it logged each failure and nothing else, reading `waiting`
/// (or `idle`, had it sent before) for as long as it lasted (edge#215).
fn bonded_output_connect_observer<'a>(
    output_id: &'a str,
    bonding_mode: SrtBondingMode,
    plans: &'a [BondMemberPlan],
    connect_failures: &'a AtomicU32,
    events: &'a EventSender,
) -> impl FnMut(u32, &anyhow::Error) + Send + 'a {
    let mut last_raised: Option<Instant> = None;
    move |attempt: u32, err: &anyhow::Error| {
        connect_failures.store(attempt, Ordering::Relaxed);
        if attempt < crate::srt::connection::CONNECT_FAILED_THRESHOLD {
            return;
        }
        let now = Instant::now();
        if last_raised.is_some_and(|at| now.duration_since(at) < BOND_CONNECT_FAILED_REPEAT) {
            return;
        }
        last_raised = Some(now);
        events.emit_output_with_details(
            EventSeverity::Critical,
            category::SRT,
            bond_connect_failed_message(output_id, attempt),
            output_id,
            serde_json::json!({
                "error_code": "srt_bond_connect_failed",
                "output_id": output_id,
                "mode": "caller-bonded",
                "bonding_mode": format!("{bonding_mode:?}"),
                "attempts": attempt,
                "error": err.to_string(),
                "members": member_sources_json(plans),
            }),
        );
    }
}

/// Bonded SRT output (libsrt native socket group).
///
/// Reuses the shared [`srt_output_forward_loop`] pipeline so `program_number`,
/// `audio_encode` (with optional companion `transcode`), `video_encode`,
/// output `delay`, and `transport_mode: audio_302m` all compose with
/// bonding the same way they compose with a plain SRT output — the only
/// change at the transport edge is that outbound payloads land on an
/// `SrtGroup::send()` (caller mode) or on an accepted listener socket
/// whose libsrt session is a group internally (listener mode).
///
/// Caller mode opens the group against every `bonding.endpoints[]` entry.
/// Listener mode binds once with `SRTO_GROUPCONNECT=true`; libsrt returns
/// a socket handle on accept whose `srt_send` / `srt_recv` / `srt_bstats`
/// calls all operate on the underlying group.
#[allow(clippy::too_many_arguments)]
async fn srt_output_bonded_loop(
    config: &SrtOutputConfig,
    broadcast_tx: &broadcast::Sender<RtpPacket>,
    stats: Arc<OutputStatsAccumulator>,
    cancel: CancellationToken,
    events: &EventSender,
    _flow_id: &str,
    input_format: Option<InputFormat>,
    compressed_audio_input: bool,
    frame_rate_rx: Option<tokio::sync::watch::Receiver<Option<f64>>>,
    active_input_rx: tokio::sync::watch::Receiver<String>,
) -> anyhow::Result<()> {
    let bond = config
        .bonding
        .as_ref()
        .expect("bonding config must be present")
        .clone();

    // Shared pipeline state — persists across reconnects exactly like the
    // non-bonded caller/listener loops.
    let mut program_filter = config.program_number.map(|n| {
        tracing::info!(
            "SRT output '{}' (bonded): program filter enabled, target program_number = {}",
            config.id, n
        );
        TsProgramFilter::new(n)
    });
    let mut pid_remapper = build_pid_remapper(config);
    let mut pid_overrides_rewriter = build_pid_overrides_rewriter(config);
    let mut transcode_chain =
        build_transcode_chain_for_srt(config, events, &stats);
    spawn_replacer_switch_watcher(
        &config.id,
        transcode_chain.as_ref(),
        active_input_rx,
        cancel.clone(),
    );

    match config.mode {
        SrtMode::Listener => {
            let mut listener = bind_srt_listener_for_bonded_output(config).await?;
            loop {
                let socket = match accept_srt_connection(&mut listener, &cancel).await {
                    Ok(s) => s,
                    Err(_) if cancel.is_cancelled() => {
                        let _ = listener.close().await;
                        return Ok(());
                    }
                    Err(e) => {
                        tracing::error!(
                            "SRT bonded output '{}' accept failed: {e}",
                            config.id
                        );
                        let _ = listener.close().await;
                        return Err(e);
                    }
                };
                tracing::info!(
                    "SRT bonded output '{}' accepted bonded caller (local={}, mode={:?})",
                    config.id,
                    config.local_addr.as_deref().unwrap_or("auto"),
                    bond.mode,
                );
                events.emit_output_with_details(
                    EventSeverity::Info,
                    category::SRT,
                    format!("SRT bonded output '{}' connected", config.id),
                    &config.id,
                    serde_json::json!({
                        "mode": "listener-bonded",
                        "bonding_mode": format!("{:?}", bond.mode),
                        "local_addr": config.local_addr.as_deref().unwrap_or("auto"),
                    }),
                );

                let poller_cancel = cancel.child_token();
                spawn_srt_socket_group_stats_poller(
                    socket.clone(),
                    bond.mode,
                    stats.srt_bonding_stats_cache.clone(),
                    None,
                    poller_cancel.clone(),
                    Some(BondHealthTracker::new(
                        BondEvents::new(
                            BondEventScope::Output { output_id: config.id.clone() },
                            events.clone(),
                            bond.mode,
                            "listener-bonded",
                        ),
                        degrade_after(config.connect_timeout_secs),
                    )),
                );

                let mut rx = broadcast_tx.subscribe();
                let sink = SrtSendSink::Socket(socket.clone());
                let disconnected = srt_output_forward_loop(
                    config, &mut rx, &stats, &cancel, events, &sink,
                    &mut program_filter, &mut pid_remapper, &mut pid_overrides_rewriter,
                    &mut transcode_chain,
                    input_format, compressed_audio_input, frame_rate_rx.clone(),
                    KeepaliveGate::default(),
                )
                .await?;
                poller_cancel.cancel();
                let _ = socket.close().await;

                if !disconnected {
                    let _ = listener.close().await;
                    return Ok(());
                }
                events.emit_output_with_details(
                    EventSeverity::Warning,
                    category::SRT,
                    format!("SRT bonded output '{}' disconnected", config.id),
                    &config.id,
                    serde_json::json!({ "mode": "listener-bonded" }),
                );
                tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = listener.close().await;
                        return Ok(());
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                }
            }
        }
        _ => {
            // Validation guarantees the plan; if it cannot be made, the
            // connect below fails with the same error.
            let plans = plan_bond_members(&bond).unwrap_or_default();
            // Outlives each connected group (see `BondLatch`).
            let latch = Arc::new(BondLatch::default());
            let bond_events = BondEvents::new(
                BondEventScope::Output { output_id: config.id.clone() },
                events.clone(),
                bond.mode,
                "caller-bonded",
            );
            loop {
                let params = SrtConnectionParams::from(config);
                let mut on_attempt_failed = bonded_output_connect_observer(
                    &config.id,
                    bond.mode,
                    &plans,
                    &stats.connect_failures,
                    events,
                );
                let group = match connect_srt_group_observed(
                    &params,
                    &bond,
                    &cancel,
                    &mut on_attempt_failed,
                )
                .await
                {
                    Ok(g) => g,
                    Err(e) => {
                        if cancel.is_cancelled() {
                            return Ok(());
                        }
                        tracing::error!(
                            "SRT bonded output '{}' connect failed: {e}",
                            config.id
                        );
                        return Err(e);
                    }
                };
                stats.connect_failures.store(0, Ordering::Relaxed);
                tracing::info!(
                    "SRT bonded output '{}' connected: mode=caller bonding={:?} endpoints={}",
                    config.id,
                    bond.mode,
                    bond.endpoints.len(),
                );
                events.emit_output_with_details(
                    EventSeverity::Info,
                    category::SRT,
                    format!("SRT bonded output '{}' connected", config.id),
                    &config.id,
                    serde_json::json!({
                        "mode": "caller-bonded",
                        "bonding_mode": format!("{:?}", bond.mode),
                        "endpoints": bond.endpoints.iter().map(|e| &e.addr).collect::<Vec<_>>(),
                    }),
                );

                let poller_cancel = cancel.child_token();
                let supervisor = (!plans.is_empty()).then(|| {
                    BondSupervisor::new(
                        plans.clone(),
                        bond_events.clone(),
                        latch.clone(),
                        degrade_after(params.connect_timeout_secs),
                        std::time::Instant::now(),
                    )
                });
                let poller = spawn_srt_group_stats_poller(
                    group.clone(),
                    bond.mode,
                    stats.srt_bonding_stats_cache.clone(),
                    None,
                    poller_cancel.clone(),
                    supervisor,
                );

                let mut rx = broadcast_tx.subscribe();
                let sink = SrtSendSink::Group(group.clone());
                let disconnected = srt_output_forward_loop(
                    config, &mut rx, &stats, &cancel, events, &sink,
                    &mut program_filter, &mut pid_remapper, &mut pid_overrides_rewriter,
                    &mut transcode_chain,
                    input_format, compressed_audio_input, frame_rate_rx.clone(),
                    KeepaliveGate::default(),
                )
                .await?;
                poller_cancel.cancel();
                // Join the poller first: it hands back the supervisor whose
                // member tracks the report is built from.
                let members = if disconnected {
                    final_member_report(poller).await
                } else {
                    serde_json::Value::Null
                };
                let _ = group.close().await;

                if !disconnected {
                    return Ok(());
                }
                events.emit_output_with_details(
                    EventSeverity::Warning,
                    category::SRT,
                    format!("SRT bonded output '{}' disconnected", config.id),
                    &config.id,
                    serde_json::json!({ "mode": "caller-bonded", "members": members }),
                );
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::error::TrySendError;

    fn bonded_caller_output(endpoints: serde_json::Value) -> SrtOutputConfig {
        serde_json::from_value(serde_json::json!({
            "id": "o1",
            "name": "o1",
            "mode": "caller",
            "remote_addr": "127.0.0.1:9000",
            "bonding": { "mode": "broadcast", "endpoints": endpoints },
        }))
        .expect("SrtOutputConfig")
    }

    /// A bonding member's NIC address is no longer baked into the config at
    /// spawn: it is resolved again on every connect and re-add, so a member
    /// follows a NIC whose address changes, and an explicit `local_addr` can
    /// still be told apart from a resolved one.
    #[cfg(target_os = "linux")]
    #[test]
    fn bonding_endpoints_are_checked_not_baked_in() {
        let mut config = bonded_caller_output(serde_json::json!([
            { "addr": "127.0.0.1:9000", "interface_binding": { "name": "lo" } },
            { "addr": "127.0.0.1:9001" },
        ]));
        apply_srt_output_interface_bindings(&mut config).unwrap();
        let bonding = config.bonding.unwrap();
        assert!(bonding.endpoints.iter().all(|ep| ep.local_addr.is_none()));
    }

    /// The spawn-time abort is unchanged: a bonding endpoint whose NIC is
    /// missing still refuses to start the output, unless it has an explicit
    /// `local_addr`, which wins and leaves the NIC unread.
    #[test]
    fn a_bonding_endpoint_on_a_missing_nic_still_refuses_to_start() {
        let mut config = bonded_caller_output(serde_json::json!([
            { "addr": "127.0.0.1:9000", "interface_binding": { "name": "no-such-nic0" } },
            { "addr": "127.0.0.1:9001" },
        ]));
        assert!(apply_srt_output_interface_bindings(&mut config).is_err());
        let mut config = bonded_caller_output(serde_json::json!([
            { "addr": "127.0.0.1:9000", "local_addr": "127.0.0.1:0",
              "interface_binding": { "name": "no-such-nic0" } },
            { "addr": "127.0.0.1:9001" },
        ]));
        assert!(apply_srt_output_interface_bindings(&mut config).is_ok());
    }

    /// A bonded caller output whose connect cannot open any member counts
    /// its failed attempts on the output's `connect_failures`, so it reads
    /// `connect_failed` from the fifth, and raises a Critical
    /// `srt_bond_connect_failed` there, naming each member's source; then
    /// again only once [`BOND_CONNECT_FAILED_REPEAT`] has passed, by time
    /// and not by attempt count, since the group connect retries every 5 s
    /// at its cap. Each connect builds its own observer, which raises it
    /// afresh. Before edge#215 the output passed no observer: the log said
    /// it and nothing else did.
    #[tokio::test(start_paused = true)]
    async fn a_bonded_caller_output_that_opens_no_member_says_so() {
        use crate::srt::connection::CONNECT_FAILED_THRESHOLD;
        let config = bonded_caller_output(serde_json::json!([
            { "addr": "127.0.0.1:9000", "local_addr": "192.0.2.1:0" },
            { "addr": "127.0.0.1:9001", "local_addr": "192.0.2.2:0" },
        ]));
        let bond = config.bonding.clone().expect("bonding");
        let plans = plan_bond_members(&bond).expect("plan");
        let (events, mut events_rx) = crate::manager::events::event_channel();
        let connect_failures = AtomicU32::new(0);
        let failed = anyhow::anyhow!(
            "could not open or bind a socket on source 192.0.2.1:0, 192.0.2.2:0 — is each \
             address assigned to this host? (unable to create/configure SRT socket)"
        );
        let mut raised = || std::iter::from_fn(|| events_rx.try_recv().ok()).collect::<Vec<_>>();
        let step = Duration::from_secs(5);

        let mut observer =
            bonded_output_connect_observer("o1", bond.mode, &plans, &connect_failures, &events);
        for attempt in 1..CONNECT_FAILED_THRESHOLD {
            observer(attempt, &failed);
            tokio::time::advance(step).await;
        }
        assert_eq!(connect_failures.load(Ordering::Relaxed), CONNECT_FAILED_THRESHOLD - 1);
        assert!(raised().is_empty(), "nothing before the threshold");

        observer(CONNECT_FAILED_THRESHOLD, &failed);
        let first = raised();
        assert_eq!(first.len(), 1, "at the threshold");
        let event = &first[0];
        assert_eq!(event.severity, EventSeverity::Critical);
        assert_eq!(event.category, category::SRT);
        assert_eq!(event.output_id.as_deref(), Some("o1"));
        assert_eq!(event.message, bond_connect_failed_message("o1", CONNECT_FAILED_THRESHOLD));
        assert_eq!(
            event.message,
            "SRT bonded output 'o1' cannot open any bonding member — 5 consecutive connection \
             attempts failed, still retrying"
        );
        let details = event.details.as_ref().expect("details");
        assert_eq!(details["error_code"], "srt_bond_connect_failed");
        assert_eq!(details["output_id"], "o1");
        assert_eq!(details["mode"], "caller-bonded");
        assert_eq!(details["bonding_mode"], "Broadcast");
        assert_eq!(details["attempts"], CONNECT_FAILED_THRESHOLD);
        assert_eq!(details["error"], failed.to_string());
        assert_eq!(
            details["members"],
            serde_json::json!([
                { "index": 0, "addr": "127.0.0.1:9000", "source": "192.0.2.1:0" },
                { "index": 1, "addr": "127.0.0.1:9001", "source": "192.0.2.2:0" },
            ])
        );

        // Retried every 5 s: nothing more until ten minutes have passed,
        // where every 20th attempt would have raised it ~100 s on.
        let mut attempt = CONNECT_FAILED_THRESHOLD;
        let quiet = BOND_CONNECT_FAILED_REPEAT.as_secs() / step.as_secs() - 1;
        for _ in 0..quiet {
            tokio::time::advance(step).await;
            attempt += 1;
            observer(attempt, &failed);
        }
        assert_eq!(connect_failures.load(Ordering::Relaxed), attempt);
        assert!(raised().is_empty(), "no repeat inside {BOND_CONNECT_FAILED_REPEAT:?}");
        tokio::time::advance(step).await;
        attempt += 1;
        observer(attempt, &failed);
        let repeat = raised();
        assert_eq!(repeat.len(), 1, "repeated once {BOND_CONNECT_FAILED_REPEAT:?} on");
        assert_eq!(repeat[0].details.as_ref().expect("details")["attempts"], attempt);

        // The next connect's observer counts from 1 and raises at its own
        // threshold, whatever the last one raised.
        drop(observer);
        let mut next =
            bonded_output_connect_observer("o1", bond.mode, &plans, &connect_failures, &events);
        for attempt in 1..=CONNECT_FAILED_THRESHOLD {
            next(attempt, &failed);
        }
        assert_eq!(raised().len(), 1, "a new episode raises it again");
    }

    /// Run `config`'s bonded output loop, returning its task and its events.
    fn spawn_bonded_output(
        config: SrtOutputConfig,
        stats: Arc<OutputStatsAccumulator>,
        cancel: CancellationToken,
    ) -> (JoinHandle<()>, tokio::sync::mpsc::Receiver<crate::manager::events::Event>) {
        let (events, events_rx) = crate::manager::events::event_channel();
        let output = tokio::spawn(async move {
            let (tx, _rx) = broadcast::channel(16);
            let active_input_rx = tokio::sync::watch::channel(String::new()).1;
            srt_output_bonded_loop(
                &config, &tx, stats, cancel, &events, "f1", None, false, None, active_input_rx,
            )
            .await
            .expect("the bonded output runs");
        });
        (output, events_rx)
    }

    /// End to end, against libsrt: a bonded caller output whose every member
    /// is pinned to a source this host does not have (TEST-NET-1) reads
    /// `connect_failed` and raises `srt_bond_connect_failed` within its
    /// first five attempts (~4 s), its error naming the sources. Gate 4b
    /// (2026-10-30) saw it read `waiting` for 150 s with no event.
    ///
    /// It needs the kernel to refuse those binds, so it first checks that
    /// it does: a host with `net.ipv4.ip_nonlocal_bind=1` (common where
    /// VRRP runs), or one holding a TEST-NET-1 address, opens the members,
    /// and the output would then simply time out waiting, reading like a
    /// regression rather than the host.
    #[tokio::test]
    async fn a_bonded_caller_output_pinned_to_absent_sources_reads_connect_failed() {
        const SOURCES: [&str; 2] = ["192.0.2.1:0", "192.0.2.2:0"];
        for source in SOURCES {
            assert!(
                std::net::UdpSocket::bind(source).is_err(),
                "this host lets a socket bind {source}, so the bonded output's members open \
                 and nothing here can fail: the test needs net.ipv4.ip_nonlocal_bind=0 and \
                 no TEST-NET-1 (192.0.2.0/24) address assigned"
            );
        }
        let config = bonded_caller_output(serde_json::json!([
            { "addr": "127.0.0.1:9000", "local_addr": SOURCES[0] },
            { "addr": "127.0.0.1:9001", "local_addr": SOURCES[1] },
        ]));
        let stats = Arc::new(OutputStatsAccumulator::new("o1".into(), "o1".into(), "srt".into()));
        let cancel = CancellationToken::new();
        let (output, mut events_rx) = spawn_bonded_output(config, stats.clone(), cancel.clone());

        let message = bond_connect_failed_message("o1", 5);
        let mut events = Vec::new();
        wait_for_event(&mut events_rx, &mut events, &message).await;
        let event = events.iter().find(|e| e.message == message).expect("raised");
        assert_eq!(event.severity, EventSeverity::Critical);
        let details = event.details.as_ref().expect("details");
        assert_eq!(details["error_code"], "srt_bond_connect_failed");
        let error = details["error"].as_str().expect("error text");
        assert!(
            SOURCES.iter().all(|source| error.contains(source)),
            "names each source: {error}"
        );
        assert!(stats.connect_failures.load(Ordering::Relaxed) >= 5);
        assert_eq!(stats.snapshot().state, "connect_failed");

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(10), output)
            .await
            .expect("the output stops")
            .expect("the output task does not panic");
    }

    /// A bonded caller output's group connect clears the count its failed
    /// attempts left, so the output stops reading `connect_failed` once its
    /// members open. The group connect returns as soon as libsrt has
    /// started a member, so a peer that answers nothing is enough.
    #[tokio::test]
    async fn a_bonded_caller_output_clears_its_connect_failures_on_connect() {
        // Held, answering nothing, so no other test takes the ports.
        let holds: Vec<_> =
            (0..2).map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap()).collect();
        let endpoints: Vec<_> = holds
            .iter()
            .map(|h| serde_json::json!({ "addr": h.local_addr().unwrap().to_string() }))
            .collect();
        let config = bonded_caller_output(serde_json::Value::Array(endpoints));
        let stats = Arc::new(OutputStatsAccumulator::new("o1".into(), "o1".into(), "srt".into()));
        stats.connect_failures.store(9, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        let (output, mut events_rx) = spawn_bonded_output(config, stats.clone(), cancel.clone());

        let mut events = Vec::new();
        wait_for_event(&mut events_rx, &mut events, "SRT bonded output 'o1' connected").await;
        assert_eq!(stats.connect_failures.load(Ordering::Relaxed), 0);
        assert_ne!(stats.snapshot().state, "connect_failed");

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(10), output)
            .await
            .expect("the output stops")
            .expect("the output task does not panic");
    }

    fn item(bytes: usize) -> (Bytes, u64) {
        (Bytes::from(vec![0u8; bytes]), 0)
    }

    // ── Egress queue byte bound (issue #98) ──────────────────────────
    //
    // An item is a whole upstream `RtpPacket`, and its size is set by the
    // publisher: 188 B from SDI before edge#166, ~1316 B from TS passthrough, a whole
    // access unit (123-144 KB measured) from RTMP/RTSP. A slot count is
    // therefore not a memory bound.

    #[test]
    fn ts_class_items_are_still_bounded_by_slots_not_bytes() {
        // The property that preserves #95: for the two item shapes that
        // change actually measured, the slot cap must bind first, or this
        // change would silently undo the fix it sits on top of.
        const { assert!(SRT_SEND_QUEUE_CAPACITY * 1316 < SRT_SEND_QUEUE_MAX_BYTES) };
        const { assert!(SRT_SEND_QUEUE_CAPACITY * 188 < SRT_SEND_QUEUE_MAX_BYTES) };
    }

    #[test]
    fn the_bound_crossover_is_two_kilobytes_per_item() {
        // Pin the honest statement of when each bound binds. The rationale
        // comment claimed the slot cap binds first for "every class the
        // depth was raised for"; it does not. Above 2 KiB/item the byte
        // ceiling binds, and that is reachable from config — a
        // media-player or test-pattern input may set
        // `ts_packets_per_datagram` up to 348 (65 424 B), validated in
        // `config::validation`, which is 128 items rather than 4096.
        let crossover = SRT_SEND_QUEUE_MAX_BYTES / SRT_SEND_QUEUE_CAPACITY;
        assert_eq!(crossover, 2048);
        const { assert!(SRT_SEND_QUEUE_MAX_BYTES / 65_424 < SRT_SEND_QUEUE_CAPACITY) };
    }

    #[test]
    fn whole_access_unit_items_are_bounded_by_bytes() {
        // Use the IDR sizes actually measured on this path (123-144 KB),
        // not a flattering round number: 4096 slots would be 492-576 MB.
        for au in [123 * 1024, 144 * 1024] {
            assert!(SRT_SEND_QUEUE_MAX_BYTES / au < SRT_SEND_QUEUE_CAPACITY);
            // Still far more absorption than the ~2 items an IDR burst needs.
            assert!(SRT_SEND_QUEUE_MAX_BYTES / au >= 50);
        }
    }

    #[test]
    fn byte_cap_rejects_before_the_slot_cap_for_large_items() {
        let (tx, _rx) = send_queue();
        let big = 1024 * 1024; // 1 MiB items
        let mut accepted = 0;
        for _ in 0..SRT_SEND_QUEUE_CAPACITY {
            if tx.try_send(item(big)).is_err() {
                break;
            }
            accepted += 1;
        }
        // 8 MiB ceiling / 1 MiB items
        assert_eq!(accepted, SRT_SEND_QUEUE_MAX_BYTES / big);
        assert!(accepted < SRT_SEND_QUEUE_CAPACITY, "slot cap must not be what bound it");
        assert_eq!(tx.byte_bound_rejections(), 1, "the rejection must be attributed to bytes");
    }

    #[tokio::test]
    async fn dequeue_releases_the_reserved_bytes() {
        // Without the release the queue would wedge shut after one fill,
        // which is worse than the unbounded-memory bug being fixed.
        let (tx, mut rx) = send_queue();
        let big = 1024 * 1024;
        while tx.try_send(item(big)).is_ok() {}
        assert!(tx.try_send(item(big)).is_err(), "should be full");
        let got = rx.recv().await;
        assert!(got.is_some());
        tx.try_send(item(big))
            .expect("a dequeue must free room for another item");
    }

    #[test]
    fn rejection_does_not_leak_reserved_bytes() {
        // The reserve-then-offer order must unwind on rejection, or every
        // rejected item would permanently shrink the queue.
        let (tx, _rx) = send_queue();
        let big = 1024 * 1024;
        while tx.try_send(item(big)).is_ok() {}
        let settled = tx.queued_bytes();
        for _ in 0..10 {
            assert!(tx.try_send(item(big)).is_err());
        }
        assert_eq!(
            tx.queued_bytes(),
            settled,
            "a rejected item must not consume budget"
        );
    }

    #[test]
    fn an_item_larger_than_the_whole_ceiling_is_admitted_to_an_empty_queue() {
        // Liveness. Without the empty-queue exemption such an item is not
        // "transiently full" but permanently un-sendable, and in 2022-7
        // mode both legs reject it in lockstep, which the redundant loop
        // reads as `all_legs_lost` and answers by closing two healthy SRT
        // sockets — forever. ~9 MB frames are on record from the
        // media-player still-image path.
        let (tx, _rx) = send_queue();
        let oversized = SRT_SEND_QUEUE_MAX_BYTES + 1;
        tx.try_send(item(oversized))
            .expect("an empty queue must always admit one item, whatever its size");
        // ...and it is the *only* one admitted, so the bound really is
        // `max(ceiling, one item)` rather than unbounded.
        assert!(tx.try_send(item(1316)).is_err());
    }

    #[tokio::test]
    async fn an_oversized_item_does_not_wedge_the_queue_after_it_drains() {
        let (tx, mut rx) = send_queue();
        tx.try_send(item(SRT_SEND_QUEUE_MAX_BYTES + 1)).unwrap();
        assert!(rx.recv().await.is_some());
        assert_eq!(tx.queued_bytes(), 0, "draining must release the whole reservation");
        tx.try_send(item(1316))
            .expect("normal traffic must resume once the oversized item is gone");
    }

    #[test]
    fn dropping_the_receiver_releases_every_queued_reservation() {
        // The send task `break`s out of its recv loop on a non-transient
        // send error, dropping the receiver with items still queued. Those
        // reservations must not survive it.
        let (tx, rx) = send_queue();
        let big = 1024 * 1024;
        while tx.try_send(item(big)).is_ok() {}
        assert!(tx.queued_bytes() > 0);
        drop(rx);
        assert_eq!(tx.queued_bytes(), 0, "a dropped receiver must release what it held");
    }

    #[test]
    fn the_byte_ceiling_is_reached_at_the_measured_idr_sizes() {
        // Pins the depth at which `Full` starts appearing for whole-AU
        // publishers, because in the redundant loop that depth is the
        // trigger point for leg-liveness control flow — it should be
        // fixed by a test, not left implicit in a doc comment's arithmetic.
        for (au, want) in [(123 * 1024usize, 66usize), (144 * 1024, 56)] {
            let (tx, _rx) = send_queue();
            let mut accepted = 0;
            while tx.try_send(item(au)).is_ok() {
                accepted += 1;
            }
            assert_eq!(accepted, want, "au={au}");
        }
    }

    #[test]
    fn both_2022_7_legs_shed_the_same_oversized_item_without_either_dying() {
        // 2022-7 legs carry identical items, so they cross any size-derived
        // bound in lockstep. The redundant loop must not read that as "all
        // legs lost" — `Full` is backpressure, only `Closed` is a liveness
        // verdict. Both halves of that contract are asserted here: the
        // oversized item is admitted (not rejected in lockstep), and a
        // genuinely full queue still reports `Full` rather than `Closed`.
        let (leg1, _rx1) = send_queue();
        let (leg2, _rx2) = send_queue();
        let oversized = SRT_SEND_QUEUE_MAX_BYTES + 1;
        assert!(leg1.try_send(item(oversized)).is_ok());
        assert!(leg2.try_send(item(oversized)).is_ok());
        for (leg, label) in [(&leg1, "leg1"), (&leg2, "leg2")] {
            match leg.try_send(item(1316)) {
                Err(TrySendError::Full(_)) => {}
                other => panic!("{label}: a congested live leg must report Full, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_dead_consumer_reports_closed_not_full_even_at_the_byte_ceiling() {
        // The wedge this guard exists to prevent: the byte check runs ahead
        // of `tx.try_send`, so a counter sitting at the ceiling would
        // report `Full` where tokio would say `Closed`. `Closed` is the
        // only reconnect trigger for a send task that died while libsrt
        // still reads the connection up — `peer_is_gone()` cannot see it —
        // so masking it drops every packet forever with no reconnect.
        // Simulate the wedged counter directly rather than relying on a
        // leak the Drop impl now fixes.
        let (tx, rx) = send_queue();
        drop(rx);
        tx.queued_bytes
            .store(SRT_SEND_QUEUE_MAX_BYTES, Ordering::Relaxed);
        match tx.try_send(item(1316)) {
            Err(TrySendError::Closed(_)) => {}
            Err(TrySendError::Full(_)) => {
                panic!("a dead consumer must never be reported as transient fullness")
            }
            Ok(()) => panic!("a closed channel must not accept"),
        }
    }

    // ── SMPTE 2022-7 output legs (edge#181) ──────────────────────────

    #[test]
    fn the_other_leg_is_reported_by_what_it_carries() {
        // Queued, or shed on backpressure: a full queue is a live leg.
        assert_eq!(redundant_other_leg_state(Some(true)), "carrying");
        // Its send task is gone.
        assert_eq!(redundant_other_leg_state(Some(false)), "down");
        // No socket attached: it is being re-acquired and carries nothing.
        assert_eq!(redundant_other_leg_state(None), "down");
    }

    /// Both legs' verdicts on one payload are taken before either loss is
    /// handled: two legs dying on the same payload each read the other as
    /// down, never the first as "carrying" while the output goes dark. A
    /// full queue or an absent leg is no loss.
    #[test]
    fn legs_lost_on_one_payload_report_each_other_down() {
        let cases = [
            ([Some(false), Some(false)], [Some("down"), Some("down")]),
            ([Some(false), Some(true)], [Some("carrying"), None]),
            ([Some(false), None], [Some("down"), None]),
            ([Some(true), Some(false)], [None, Some("carrying")]),
            ([None, Some(false)], [None, Some("down")]),
            ([Some(true), Some(true)], [None, None]),
            ([Some(true), None], [None, None]),
            ([None, None], [None, None]),
        ];
        for (queued, lost) in cases {
            assert_eq!(redundant_legs_lost(queued), lost, "queued {queued:?}");
        }
    }

    /// A 2022-7 SRT output with both legs listening on loopback, fed a
    /// 1316-byte raw-TS item every 2 ms, and the events it raised. The item
    /// is seven packets on PID 0x100 ([`PairHarness::media`]) unless the
    /// harness is to feed the keepalive alone, which `KeepaliveGate` holds
    /// back from both legs.
    ///
    /// Every test-side connect is bounded, so a build that never accepts a
    /// leg fails rather than hangs.
    struct PairHarness {
        stats: Arc<OutputStatsAccumulator>,
        events_rx: tokio::sync::mpsc::Receiver<crate::manager::events::Event>,
        events: Vec<crate::manager::events::Event>,
        published: Arc<AtomicU64>,
        ports: (u16, u16),
        cancel: CancellationToken,
        output: Option<JoinHandle<()>>,
    }

    fn event_leg(event: &crate::manager::events::Event) -> Option<u64> {
        event.details.as_ref().and_then(|d| d["leg"].as_u64())
    }

    impl PairHarness {
        fn start() -> Self {
            Self::start_with(None, Self::media())
        }

        /// Fed nothing but the flow's idle keepalive: a flow whose input
        /// never delivers.
        fn start_keepalive_only() -> Self {
            Self::start_with(None, crate::engine::flow::null_ts_packet().data)
        }

        /// Seven TS packets on PID 0x100.
        fn media() -> Bytes {
            let mut ts = Vec::with_capacity(1316);
            for _ in 0..7 {
                ts.extend_from_slice(&[0x47, 0x01, 0x00, 0x10]);
                ts.extend_from_slice(&[0xFF; 184]);
            }
            Bytes::from(ts)
        }

        /// Like [`PairHarness::start`], with each leg's slow-connect Warning
        /// raised `after` into its first acquisition, so a test sees it
        /// without waiting out the 15 s. It runs the redundant loop directly,
        /// which is what `spawn_srt_output` runs for a 2022-7 output.
        fn start_with_warn_after(after: Duration) -> Self {
            Self::start_with(Some(after), Self::media())
        }

        fn start_with(warn_after: Option<Duration>, data: Bytes) -> Self {
            let free_port = || {
                std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
            };
            let ports = (free_port(), free_port());
            // A latency well above loopback scheduling jitter on a loaded
            // test host, so libsrt drops nothing of its own.
            let config: SrtOutputConfig = serde_json::from_value(serde_json::json!({
                "id": "o1", "name": "o1", "mode": "listener",
                "local_addr": format!("127.0.0.1:{}", ports.0), "latency_ms": 200,
                "redundancy": {
                    "mode": "listener", "local_addr": format!("127.0.0.1:{}", ports.1),
                    "latency_ms": 200
                }
            }))
            .expect("SRT output fixture");
            let stats = Arc::new(OutputStatsAccumulator::new("o1".into(), "o1".into(), "srt".into()));
            let (tx, _rx) = broadcast::channel(4096);
            let (event_sender, events_rx) = crate::manager::events::event_channel();
            let cancel = CancellationToken::new();
            let active_input_rx = tokio::sync::watch::channel(String::new()).1;
            let output = match warn_after {
                None => spawn_srt_output(
                    config,
                    &tx,
                    stats.clone(),
                    cancel.child_token(),
                    SrtOutputCtx {
                        event_sender,
                        flow_id: "f1".into(),
                        input_format: None,
                        compressed_audio_input: false,
                        frame_rate_rx: None,
                        active_input_rx,
                    },
                ),
                Some(after) => {
                    let (tx, stats, cancel) = (tx.clone(), stats.clone(), cancel.child_token());
                    tokio::spawn(async move {
                        srt_output_redundant_loop(
                            &config,
                            &tx,
                            stats,
                            cancel,
                            &event_sender,
                            "f1",
                            None,
                            active_input_rx,
                            after,
                        )
                        .await
                        .expect("the 2022-7 output runs");
                    })
                }
            };
            let published = Arc::new(AtomicU64::new(0));
            let (count, stop) = (published.clone(), cancel.clone());
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(2));
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => break,
                        _ = tick.tick() => {
                            // Counted before it is offered, so what the
                            // output sent can never run ahead of it.
                            count.fetch_add(1, Ordering::Relaxed);
                            let _ = tx.send(RtpPacket {
                                data: data.clone(),
                                sequence_number: 0,
                                rtp_timestamp: 0,
                                recv_time_us: now_us(),
                                is_raw_ts: true,
                                upstream_seq: None,
                                upstream_leg_id: None,
                                sender_timestamp_us: None,
                            });
                        }
                    }
                }
            });
            Self {
                stats,
                events_rx,
                events: Vec::new(),
                published,
                ports,
                cancel,
                output: Some(output),
            }
        }

        /// A receiver calling `port`, drained by a task counting what it
        /// receives.
        async fn connect(&self, port: u16) -> (Arc<SrtSocket>, Arc<AtomicU64>) {
            let config: crate::config::models::SrtInputConfig =
                serde_json::from_value(serde_json::json!({
                    "mode": "caller", "remote_addr": format!("127.0.0.1:{port}"),
                    "latency_ms": 200
                }))
                .expect("SRT caller fixture");
            let socket = tokio::time::timeout(
                Duration::from_secs(10),
                crate::srt::connection::connect_srt_input(&config, &self.cancel),
            )
            .await
            .expect("caller connects in time")
            .expect("caller connects");
            let received = Arc::new(AtomicU64::new(0));
            let (drain, count) = (socket.clone(), received.clone());
            tokio::spawn(async move {
                while drain.recv().await.is_ok() {
                    count.fetch_add(1, Ordering::Relaxed);
                }
            });
            (socket, received)
        }

        fn pump_events(&mut self) {
            while let Ok(event) = self.events_rx.try_recv() {
                self.events.push(event);
            }
        }

        async fn wait_until(&mut self, what: &str, cond: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                self.pump_events();
                if cond(self) {
                    return;
                }
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        fn leg_lost(&self, leg: u64) -> Vec<&crate::manager::events::Event> {
            self.events
                .iter()
                .filter(|e| e.category == category::REDUNDANCY && event_leg(e) == Some(leg))
                .collect()
        }

        fn connected(&self, leg: u64) -> Option<&crate::manager::events::Event> {
            self.events.iter().find(|e| {
                e.category == category::SRT
                    && e.severity == EventSeverity::Info
                    && event_leg(e) == Some(leg)
            })
        }

        /// How many times `leg` has connected: once per attach.
        fn connects(&self, leg: u64) -> usize {
            self.events
                .iter()
                .filter(|e| {
                    e.category == category::SRT
                        && e.severity == EventSeverity::Info
                        && event_leg(e) == Some(leg)
                })
                .count()
        }

        /// Leg `leg`'s "did not connect" Warnings: at most one, raised by
        /// its first acquisition.
        fn leg_slow(&self, leg: u64) -> Vec<&crate::manager::events::Event> {
            self.events
                .iter()
                .filter(|e| e.message.contains(&format!("2022-7 leg {leg} did not connect within")))
                .collect()
        }

        fn disconnected(&self) -> bool {
            self.disconnects() > 0
        }

        fn disconnects(&self) -> usize {
            self.events.iter().filter(|e| e.message.ends_with("disconnected")).count()
        }

        fn both_legs_report(&self) -> bool {
            let snap = self.stats.snapshot();
            snap.srt_stats.is_some() && snap.srt_leg2_stats.is_some()
        }

        /// Stop the output and wait for it to return.
        async fn stop(&mut self) {
            self.cancel.cancel();
            if let Some(output) = self.output.take() {
                tokio::time::timeout(Duration::from_secs(10), output)
                    .await
                    .expect("the output stops")
                    .expect("the output task does not panic");
            }
        }
    }

    impl Drop for PairHarness {
        fn drop(&mut self) {
            self.cancel.cancel();
        }
    }

    fn assert_leg_lost(event: &crate::manager::events::Event, leg: u64, other_leg: &str) {
        assert_eq!(event.severity, EventSeverity::Warning);
        assert_eq!(event.output_id.as_deref(), Some("o1"));
        assert_eq!(event.flow_id, None, "an output event");
        assert_eq!(
            event.message,
            format!("SRT output 'o1' 2022-7 leg {leg} lost; reconnecting"),
            "fixed per leg, whatever the other leg is doing"
        );
        let details = event.details.as_ref().expect("details");
        assert_eq!(details["error_code"], "redundancy_output_leg_lost");
        assert_eq!(details["mode"], "Listener");
        assert_eq!(details["other_leg"], other_leg);
    }

    /// Both legs report their own SRT stats; leg 2 announces itself in a
    /// row of its own; the pair counts each item once; and when leg 1 is
    /// lost the output says so, drops leg 1's stats, and goes on counting
    /// what leg 2 carries, so it does not read idle. Before edge#181 a
    /// 2022-7 output published no SRT stats for either leg, raised nothing
    /// until both legs were gone, and read idle on leg 2 alone.
    #[tokio::test]
    async fn a_2022_7_output_reports_both_legs_and_survives_leg_1_loss() {
        let mut h = PairHarness::start();
        let (leg1, _received1) = h.connect(h.ports.0).await;
        let (_leg2, received2) = h.connect(h.ports.1).await;

        h.wait_until("both legs' stats", PairHarness::both_legs_report).await;
        h.wait_until("leg 2's connected event", |h| h.connected(2).is_some()).await;
        let (leg1_up, leg2_up) = (h.connected(1).unwrap(), h.connected(2).unwrap());
        assert_eq!(leg1_up.message, "SRT output 'o1' connected");
        assert_eq!(leg2_up.message, "SRT output 'o1' 2022-7 leg 2 connected");
        assert_eq!(leg2_up.output_id.as_deref(), Some("o1"));

        // Both legs up: leg 1 alone counts, so the pair counts each item
        // once, not twice.
        let (published0, sent0) =
            (h.published.load(Ordering::Relaxed), h.stats.packets_sent.load(Ordering::Relaxed));
        tokio::time::sleep(Duration::from_secs(1)).await;
        let published = h.published.load(Ordering::Relaxed) - published0;
        let sent = h.stats.packets_sent.load(Ordering::Relaxed) - sent0;
        assert!(
            sent * 2 > published && sent * 4 < published * 5,
            "both legs up, the pair counts each item once: {sent} sent for {published} published"
        );

        leg1.close().await.unwrap();
        h.wait_until("leg 1's loss", |h| !h.leg_lost(1).is_empty()).await;
        assert_leg_lost(h.leg_lost(1)[0], 1, "carrying");
        h.wait_until("leg 1's stats to clear", |h| h.stats.snapshot().srt_stats.is_none()).await;
        assert!(h.stats.snapshot().srt_leg2_stats.is_some(), "leg 2 still reports");

        // A rate window that opens only once leg 1 is gone: the snapshot
        // samples the byte count at most once a second, so let a second
        // pass, sample, and read the rate over the next window.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let before = h.stats.snapshot();
        let received_before = received2.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let after = h.stats.snapshot();
        assert_eq!(after.state, "active", "the output carried on leg 2 is not idle");
        assert!(after.bitrate_bps > 0);
        assert!(after.packets_sent > before.packets_sent, "leg 2 now counts what it sends");
        assert!(received2.load(Ordering::Relaxed) > received_before, "leg 2 still carries");

        h.pump_events();
        assert!(!h.disconnected(), "leg 2 carries, so the pair is not torn down");
        assert!(h.leg_lost(2).is_empty());
        h.stop().await;
    }

    /// Losing leg 2 raises its own event once, drops leg 2's stats, and
    /// leaves leg 1 carrying and counting.
    #[tokio::test]
    async fn a_2022_7_output_reports_leg_2_loss_and_keeps_leg_1() {
        let mut h = PairHarness::start();
        let (_leg1, received1) = h.connect(h.ports.0).await;
        let (leg2, _received2) = h.connect(h.ports.1).await;
        h.wait_until("both legs' stats", PairHarness::both_legs_report).await;

        leg2.close().await.unwrap();
        h.wait_until("leg 2's loss", |h| !h.leg_lost(2).is_empty()).await;
        assert_leg_lost(h.leg_lost(2)[0], 2, "carrying");
        h.wait_until("leg 2's stats to clear", |h| h.stats.snapshot().srt_leg2_stats.is_none())
            .await;
        assert!(h.stats.snapshot().srt_stats.is_some(), "leg 1 still reports");

        let (received_before, sent_before) =
            (received1.load(Ordering::Relaxed), h.stats.packets_sent.load(Ordering::Relaxed));
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(received1.load(Ordering::Relaxed) > received_before, "leg 1 still carries");
        assert!(h.stats.packets_sent.load(Ordering::Relaxed) > sent_before);
        assert_eq!(h.stats.snapshot().state, "active");

        h.pump_events();
        assert_eq!(h.leg_lost(2).len(), 1, "a lost leg is raised once");
        assert!(h.leg_lost(1).is_empty());
        assert!(!h.disconnected());
        h.stop().await;
    }

    /// A 2022-7 output whose input never delivers sends neither leg the
    /// flow's keepalive, and still finds a leg lost: the keepalive it holds
    /// back checks the legs' sockets, as sending it did.
    #[tokio::test]
    async fn a_2022_7_output_holds_keepalives_back_and_still_finds_a_lost_leg() {
        let mut h = PairHarness::start_keepalive_only();
        let (_leg1, received1) = h.connect(h.ports.0).await;
        let (leg2, received2) = h.connect(h.ports.1).await;
        h.wait_until("both legs' stats", PairHarness::both_legs_report).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(h.published.load(Ordering::Relaxed) > 100, "keepalives were published");
        assert_eq!(received1.load(Ordering::Relaxed), 0, "leg 1 was sent no keepalive");
        assert_eq!(received2.load(Ordering::Relaxed), 0, "leg 2 was sent no keepalive");

        leg2.close().await.unwrap();
        h.wait_until("leg 2's loss", |h| !h.leg_lost(2).is_empty()).await;
        assert_leg_lost(h.leg_lost(2)[0], 2, "carrying");
        assert!(h.leg_lost(1).is_empty());
        assert!(!h.disconnected());
        h.stop().await;
    }

    /// A stop is no lost leg: stopping the output with both legs up raises
    /// no leg-lost event, and clears both legs' stats.
    ///
    /// What this pins is narrow. The publisher stops on the same token as
    /// the output, so leg 2's queue is about empty at the stop and its task
    /// leaves on an empty queue, not on a send error: it guards the forward
    /// loop raising nothing at a stop, not a backlogged leg 2 draining into
    /// a closed socket. The caches clear because both pollers are children
    /// of the legs' token, which teardown cancels however the loop ended; an
    /// end without a cancel is not reached here.
    #[tokio::test]
    async fn a_2022_7_output_stopping_raises_no_leg_loss_and_clears_both_legs() {
        let mut h = PairHarness::start();
        let (_leg1, _received1) = h.connect(h.ports.0).await;
        let (_leg2, _received2) = h.connect(h.ports.1).await;
        h.wait_until("both legs' stats", PairHarness::both_legs_report).await;

        h.stop().await;
        h.wait_until("both legs' stats to clear", |h| {
            let snap = h.stats.snapshot();
            snap.srt_stats.is_none() && snap.srt_leg2_stats.is_none()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        h.pump_events();
        assert!(
            h.events.iter().all(|e| e.category != category::REDUNDANCY),
            "a stop raised a leg-lost event: {:?}",
            h.events.iter().map(|e| &e.message).collect::<Vec<_>>()
        );
    }

    /// Leg 1 lost before leg 2 has ever connected: the event says leg 2 is
    /// down, the output says it is disconnected, and when leg 2 attaches it
    /// counts what it sends from the start and carries. Before edge#182 the
    /// pair waited out leg 2's connect budget, then started a new cycle from
    /// leg 1.
    #[tokio::test]
    async fn a_2022_7_output_losing_leg_1_before_leg_2_connects_hands_over_when_it_does() {
        let mut h = PairHarness::start();
        let (leg1, _received1) = h.connect(h.ports.0).await;
        h.wait_until("leg 1's stats", |h| h.stats.snapshot().srt_stats.is_some()).await;

        leg1.close().await.unwrap();
        h.wait_until("leg 1's loss", |h| !h.leg_lost(1).is_empty()).await;
        assert_leg_lost(h.leg_lost(1)[0], 1, "down");
        h.wait_until("the output to say it is disconnected", PairHarness::disconnected).await;
        h.wait_until("leg 1's stats to clear", |h| h.stats.snapshot().srt_stats.is_none()).await;

        let sent_before = h.stats.packets_sent.load(Ordering::Relaxed);
        let (_leg2, received2) = h.connect(h.ports.1).await;
        h.wait_until("leg 2's stats", |h| h.stats.snapshot().srt_leg2_stats.is_some()).await;
        h.wait_until("leg 2 to count what it sends", |h| {
            h.stats.packets_sent.load(Ordering::Relaxed) > sent_before
        })
        .await;
        h.wait_until("leg 2 to carry", |_| received2.load(Ordering::Relaxed) > 0).await;

        h.pump_events();
        assert_eq!(h.disconnects(), 1);
        assert_eq!(h.leg_lost(1).len(), 1);
        assert!(h.leg_lost(2).is_empty(), "a leg 2 that never connected is never lost");
        h.stop().await;
    }

    /// The slow-connect Warning's budget in the tests that watch for it:
    /// long enough for a loopback caller to connect inside it, short enough
    /// not to wait out the 15 s.
    const WARN_AFTER: Duration = Duration::from_secs(2);

    fn assert_leg_slow(event: &crate::manager::events::Event, leg: u64, other_leg: &str) {
        assert_eq!(event.severity, EventSeverity::Warning);
        assert_eq!(event.category, category::SRT);
        assert_eq!(event.output_id.as_deref(), Some("o1"));
        assert_eq!(
            event.message,
            format!("SRT output 'o1' 2022-7 leg {leg} did not connect within 2s; still trying")
        );
        let details = event.details.as_ref().expect("details");
        assert_eq!(details["leg"], leg);
        assert_eq!(details["mode"], "Listener");
        assert_eq!(details["after_ms"], WARN_AFTER.as_millis() as u64);
        assert_eq!(details["other_leg"], other_leg);
    }

    /// Leg 1's receiver never comes: leg 2 alone carries the output from
    /// the start. Before edge#182 the output waited on leg 1's accept, with
    /// no timeout, before it even subscribed.
    #[tokio::test]
    async fn a_2022_7_output_carries_on_leg_2_while_leg_1_never_connects() {
        let mut h = PairHarness::start();
        let (_leg2, received2) = h.connect(h.ports.1).await;
        h.wait_until("leg 2 to carry", |_| received2.load(Ordering::Relaxed) > 0).await;
        h.wait_until("leg 2's stats", |h| h.stats.snapshot().srt_leg2_stats.is_some()).await;
        assert!(h.stats.snapshot().srt_stats.is_none(), "leg 1 never connected");
        h.wait_until("leg 2 to count what it sends", |h| {
            h.stats.packets_sent.load(Ordering::Relaxed) > 0
        })
        .await;
        h.pump_events();
        assert_eq!(h.connects(1), 0);
        assert!(!h.disconnected());
        h.stop().await;
    }

    /// Leg 2 is lost and re-accepted while leg 1 carries; then leg 1 is
    /// lost and leg 2 carries on alone. Before edge#182 leg 2 was never
    /// re-accepted until both legs had gone.
    #[tokio::test]
    async fn a_2022_7_output_reaccepts_a_lost_leg_2_and_survives_leg_1_loss() {
        let mut h = PairHarness::start();
        let (leg1, _received1) = h.connect(h.ports.0).await;
        let (leg2, _received2) = h.connect(h.ports.1).await;
        h.wait_until("both legs' stats", PairHarness::both_legs_report).await;

        leg2.close().await.unwrap();
        h.wait_until("leg 2's loss", |h| !h.leg_lost(2).is_empty()).await;
        assert_leg_lost(h.leg_lost(2)[0], 2, "carrying");
        h.wait_until("leg 2's stats to clear", |h| h.stats.snapshot().srt_leg2_stats.is_none())
            .await;

        let (_leg2, received2) = h.connect(h.ports.1).await;
        h.wait_until("leg 2 to be re-accepted", |h| h.connects(2) == 2).await;
        h.wait_until("leg 2 to carry again", |_| received2.load(Ordering::Relaxed) > 0).await;
        h.wait_until("leg 2's stats to return", |h| h.stats.snapshot().srt_leg2_stats.is_some())
            .await;

        leg1.close().await.unwrap();
        h.wait_until("leg 1's loss", |h| !h.leg_lost(1).is_empty()).await;
        assert_leg_lost(h.leg_lost(1)[0], 1, "carrying");
        let received_before = received2.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        h.stats.snapshot();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(received2.load(Ordering::Relaxed) > received_before, "leg 2 carries on");
        assert_eq!(h.stats.snapshot().state, "active");
        h.pump_events();
        assert!(!h.disconnected(), "a leg always carried");
        h.stop().await;
    }

    /// Leg 1 is lost and re-accepted while leg 2 carries, and once back it
    /// alone counts, so the pair counts each item once. Before edge#182 a
    /// lost leg 1 was not re-accepted while leg 2 was up.
    #[tokio::test]
    async fn a_2022_7_output_reaccepts_a_lost_leg_1_while_leg_2_carries() {
        let mut h = PairHarness::start();
        let (leg1, _received1) = h.connect(h.ports.0).await;
        let (_leg2, _received2) = h.connect(h.ports.1).await;
        h.wait_until("both legs' stats", PairHarness::both_legs_report).await;

        leg1.close().await.unwrap();
        h.wait_until("leg 1's loss", |h| !h.leg_lost(1).is_empty()).await;
        assert_leg_lost(h.leg_lost(1)[0], 1, "carrying");
        h.wait_until("leg 1's stats to clear", |h| h.stats.snapshot().srt_stats.is_none()).await;

        let (_leg1, received1) = h.connect(h.ports.0).await;
        h.wait_until("leg 1 to be re-accepted", |h| h.connects(1) == 2).await;
        h.wait_until("leg 1 to carry again", |_| received1.load(Ordering::Relaxed) > 0).await;
        h.wait_until("leg 1's stats to return", |h| h.stats.snapshot().srt_stats.is_some()).await;

        // Both legs up again: leg 1 alone counts, not both.
        let (published0, sent0) =
            (h.published.load(Ordering::Relaxed), h.stats.packets_sent.load(Ordering::Relaxed));
        tokio::time::sleep(Duration::from_secs(1)).await;
        let published = h.published.load(Ordering::Relaxed) - published0;
        let sent = h.stats.packets_sent.load(Ordering::Relaxed) - sent0;
        assert!(
            sent * 2 > published && sent * 4 < published * 5,
            "leg 1 back, the pair counts each item once: {sent} sent for {published} published"
        );
        h.pump_events();
        assert!(!h.disconnected(), "leg 2 carried throughout");
        assert!(h.leg_lost(2).is_empty());
        h.stop().await;
    }

    /// Both legs lost: one "disconnected", and then either leg takes the
    /// output back on its own. Before edge#182 the next connect cycle
    /// waited on leg 1.
    #[tokio::test]
    async fn a_2022_7_output_whose_legs_are_both_lost_takes_either_back() {
        let mut h = PairHarness::start();
        let (leg1, _received1) = h.connect(h.ports.0).await;
        let (leg2, _received2) = h.connect(h.ports.1).await;
        h.wait_until("both legs' stats", PairHarness::both_legs_report).await;

        leg1.close().await.unwrap();
        leg2.close().await.unwrap();
        h.wait_until("both legs' losses", |h| {
            !h.leg_lost(1).is_empty() && !h.leg_lost(2).is_empty()
        })
        .await;
        h.wait_until("the output to say it is disconnected", PairHarness::disconnected).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        h.pump_events();
        assert_eq!(h.disconnects(), 1, "one disconnected for the pair");

        let (_leg2, received2) = h.connect(h.ports.1).await;
        h.wait_until("leg 2 to attach again", |h| h.connects(2) == 2).await;
        h.wait_until("leg 2 to carry", |_| received2.load(Ordering::Relaxed) > 0).await;
        assert_eq!(h.connects(1), 1, "leg 1 was not needed");
        h.pump_events();
        assert_eq!(h.disconnects(), 1);
        h.stop().await;
    }

    /// Leg 2 misses its warning: it says so once, naming leg 1 as carrying,
    /// and keeps trying, so a receiver arriving later still attaches and
    /// receives. Before edge#182 leg 2 gave up for the cycle.
    #[tokio::test]
    async fn a_2022_7_output_keeps_trying_a_leg_that_missed_its_warning() {
        let mut h = PairHarness::start_with_warn_after(WARN_AFTER);
        let (_leg1, received1) = h.connect(h.ports.0).await;
        h.wait_until("leg 2's warning", |h| !h.leg_slow(2).is_empty()).await;
        assert_leg_slow(h.leg_slow(2)[0], 2, "carrying");
        assert!(h.leg_slow(1).is_empty(), "leg 1 connected inside its warning");

        let received_before = received1.load(Ordering::Relaxed);
        let (_leg2, received2) = h.connect(h.ports.1).await;
        h.wait_until("leg 2 to attach", |h| h.connects(2) == 1).await;
        h.wait_until("leg 2 to carry", |_| received2.load(Ordering::Relaxed) > 0).await;
        assert!(received1.load(Ordering::Relaxed) > received_before, "leg 1 carried on");
        h.pump_events();
        assert_eq!(h.leg_slow(2).len(), 1, "warned once");
        assert!(!h.disconnected());
        h.stop().await;
    }

    /// Leg 1 is slow to connect: it says so, naming leg 2 as carrying, and
    /// leg 2 carries meanwhile. Before edge#182 leg 1 had no warning and
    /// nothing was sent until it connected.
    #[tokio::test]
    async fn a_2022_7_output_warns_of_leg_1_not_connecting_and_carries_on_leg_2() {
        let mut h = PairHarness::start_with_warn_after(WARN_AFTER);
        let (_leg2, received2) = h.connect(h.ports.1).await;
        h.wait_until("leg 1's warning", |h| !h.leg_slow(1).is_empty()).await;
        assert_leg_slow(h.leg_slow(1)[0], 1, "carrying");
        assert!(received2.load(Ordering::Relaxed) > 0, "leg 2 carries meanwhile");
        h.stop().await;
    }

    /// With no leg attached the output discards what it receives without
    /// counting it, so it reads `waiting`, not `dropping`.
    #[tokio::test]
    async fn a_2022_7_output_with_no_leg_counts_no_drops() {
        let mut h = PairHarness::start();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(h.published.load(Ordering::Relaxed) > 0, "the flow published meanwhile");
        let snap = h.stats.snapshot();
        assert_eq!(h.stats.packets_dropped.load(Ordering::Relaxed), 0);
        assert_eq!(snap.state, "waiting");
        h.stop().await;
    }

    /// A 2022-7 output config with leg 1 `leg1` and leg 2 listening on a
    /// free loopback port, for the tests below that run the loop directly.
    fn redundant_output_config(leg1: serde_json::Value) -> SrtOutputConfig {
        let mut config = serde_json::json!({
            "id": "o1", "name": "o1", "latency_ms": 200,
            "redundancy": {
                "mode": "listener",
                "local_addr": format!(
                    "127.0.0.1:{}",
                    std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
                ),
                "latency_ms": 200
            }
        });
        for (key, value) in leg1.as_object().expect("leg 1 fields") {
            config[key] = value.clone();
        }
        serde_json::from_value(config).expect("SRT output fixture")
    }

    /// Run a 2022-7 output's loop on `tx` until `cancel`.
    fn spawn_redundant_output(
        config: SrtOutputConfig,
        tx: &broadcast::Sender<RtpPacket>,
        stats: Arc<OutputStatsAccumulator>,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let tx = tx.clone();
        let (events, events_rx) = crate::manager::events::event_channel();
        tokio::spawn(async move {
            let _events_rx = events_rx;
            let active_input_rx = tokio::sync::watch::channel(String::new()).1;
            srt_output_redundant_loop(
                &config,
                &tx,
                stats,
                cancel,
                &events,
                "f1",
                None,
                active_input_rx,
                LEG_CONNECT_WARN_AFTER,
            )
            .await
            .expect("the 2022-7 output runs");
        })
    }

    /// A broadcast lag while no leg is attached is not counted as drops
    /// either: the output still reads `waiting`. It used to add the lag to
    /// `packets_dropped` whether or not a leg was there to send it.
    #[tokio::test]
    async fn a_2022_7_output_with_no_leg_counts_no_lag_as_drops() {
        let config = redundant_output_config(serde_json::json!({
            "mode": "listener",
            "local_addr": format!(
                "127.0.0.1:{}",
                std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
            ),
        }));
        let stats = Arc::new(OutputStatsAccumulator::new("o1".into(), "o1".into(), "srt".into()));
        let (tx, rx) = broadcast::channel(4);
        drop(rx);
        let cancel = CancellationToken::new();
        let output = spawn_redundant_output(config, &tx, stats.clone(), cancel.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        while tx.receiver_count() == 0 {
            assert!(Instant::now() < deadline, "timed out waiting for the output to subscribe");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Far past the channel's capacity with no await between sends, so on
        // this single-threaded runtime the output cannot read any of them
        // before it lags.
        for _ in 0..64 {
            let _ = tx.send(RtpPacket {
                data: Bytes::from_static(&[0x47; 188]),
                sequence_number: 0,
                rtp_timestamp: 0,
                recv_time_us: now_us(),
                is_raw_ts: true,
                upstream_seq: None,
                upstream_leg_id: None,
                sender_timestamp_us: None,
            });
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(tx.len(), 0, "the output read past the lag");
        assert_eq!(stats.packets_dropped.load(Ordering::Relaxed), 0);
        assert_eq!(stats.snapshot().state, "waiting");
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(10), output)
            .await
            .expect("the output stops")
            .expect("the output task does not panic");
    }

    /// A stop while leg 1 is still dialling lets that connect finish and
    /// closes what it made, so the far end sees the connection go. The
    /// pending acquisition used to be dropped part-way, and a handshake
    /// completing after that left a connection that sent keepalives and no
    /// data until the process exited: a far-end 2022-7 listener leg stayed
    /// attached to it and never re-armed.
    #[tokio::test]
    async fn a_2022_7_output_stopping_closes_a_leg_it_was_still_dialling() {
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let config = redundant_output_config(serde_json::json!({
            "mode": "caller", "remote_addr": format!("127.0.0.1:{port}"),
        }));
        let stats = Arc::new(OutputStatsAccumulator::new("o1".into(), "o1".into(), "srt".into()));
        let (tx, _rx) = broadcast::channel(16);
        let cancel = CancellationToken::new();
        let output = spawn_redundant_output(config, &tx, stats, cancel.clone());
        // Leg 1's first connect is now in flight, with no peer to answer it.
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();

        let peer_config: crate::config::models::SrtInputConfig =
            serde_json::from_value(serde_json::json!({
                "mode": "listener", "local_addr": format!("127.0.0.1:{port}"), "latency_ms": 200
            }))
            .expect("SRT listener fixture");
        let mut listener = crate::srt::connection::bind_srt_listener_for_input(&peer_config)
            .await
            .expect("the far end binds");
        let peer_cancel = CancellationToken::new();
        // Generous: libsrt re-sends the handshake on its own schedule, and a
        // loaded host (a full parallel test run) has missed 5 s.
        let peer = tokio::time::timeout(
            Duration::from_secs(15),
            accept_srt_connection(&mut listener, &peer_cancel),
        )
        .await
        .expect("the connect sent before the stop completes")
        .expect("the far end accepts it");
        tokio::time::timeout(Duration::from_secs(10), output)
            .await
            .expect("the output stops")
            .expect("the output task does not panic");
        let closed = tokio::time::timeout(Duration::from_secs(3), peer.recv()).await;
        assert!(
            matches!(closed, Ok(Err(_))),
            "the far end sees the connection closed, not a peer that never sends"
        );
    }

    /// Run a 2022-7 output's loop on `tx` until `cancel`, with the events
    /// it raises.
    fn spawn_redundant_output_with_events(
        config: SrtOutputConfig,
        tx: &broadcast::Sender<RtpPacket>,
        stats: Arc<OutputStatsAccumulator>,
        cancel: CancellationToken,
    ) -> (JoinHandle<()>, tokio::sync::mpsc::Receiver<crate::manager::events::Event>) {
        let tx = tx.clone();
        let (events, events_rx) = crate::manager::events::event_channel();
        let output = tokio::spawn(async move {
            let active_input_rx = tokio::sync::watch::channel(String::new()).1;
            srt_output_redundant_loop(
                &config,
                &tx,
                stats,
                cancel,
                &events,
                "f1",
                None,
                active_input_rx,
                LEG_CONNECT_WARN_AFTER,
            )
            .await
            .expect("the 2022-7 output runs");
        });
        (output, events_rx)
    }

    /// Publish [`PairHarness::media`] on `tx` every 2 ms while `media` is
    /// set, and nothing otherwise, until `cancel`.
    fn pump_media_while(
        tx: &broadcast::Sender<RtpPacket>,
        media: Arc<AtomicBool>,
        cancel: &CancellationToken,
    ) {
        let (tx, stop) = (tx.clone(), cancel.clone());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(2));
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tick.tick() => {
                        if media.load(Ordering::Relaxed) {
                            let _ = tx.send(published(PairHarness::media().to_vec(), true));
                        }
                    }
                }
            }
        });
    }

    /// Wait up to 10 s until `count` events read into `events` carry
    /// `message`.
    async fn wait_for_events(
        events_rx: &mut tokio::sync::mpsc::Receiver<crate::manager::events::Event>,
        events: &mut Vec<crate::manager::events::Event>,
        message: &str,
        count: usize,
    ) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            while let Ok(event) = events_rx.try_recv() {
                events.push(event);
            }
            if events.iter().filter(|e| e.message == message).count() >= count {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {count} of {message:?}; saw {:?}",
                events.iter().map(|e| &e.message).collect::<Vec<_>>()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The single-leg and 2022-7 `srt_output_peer_unreachable` messages: the
    /// leg named when there is one, and no run of spaces in either (the
    /// single-leg one carried 26 from a lost line continuation).
    #[test]
    fn peer_unreachable_names_the_leg_and_reads_as_one_sentence() {
        assert_eq!(
            peer_unreachable_message("o1", None, 5),
            "SRT output 'o1' cannot reach its peer — 5 consecutive connection attempts failed, \
             still retrying"
        );
        assert_eq!(
            peer_unreachable_message("o1", Some(2), 20),
            "SRT output 'o1' 2022-7 leg 2 cannot reach its peer — 20 consecutive connection \
             attempts failed, still retrying"
        );
        let due: Vec<u32> = (1..=60).filter(|&a| peer_unreachable_due(a)).collect();
        assert_eq!(due, vec![5, 20, 40, 60]);
    }

    /// A 2022-7 output's caller legs report their failed attempts as the
    /// single-leg caller output does: leg 1's count is the output's
    /// `connect_failures` while leg 2 is not attached (and 0 while it is,
    /// the output then in service), leg 2's never is, and
    /// `srt_output_peer_unreachable` names the leg at the fifth attempt and
    /// every twentieth after it — a Warning while the other leg carries, a
    /// Critical while it does not. The legs used to pass no observer, so
    /// neither said anything past the 15 s Warning of its first
    /// acquisition; then leg 1's count stood on the output's while leg 2
    /// carried it, which read CONNECT FAILED whenever the flow had nothing
    /// to send.
    #[test]
    fn a_2022_7_output_caller_leg_reports_its_unreachable_peer() {
        let config: SrtOutputConfig = serde_json::from_value(serde_json::json!({
            "id": "o1", "name": "o1", "mode": "caller", "remote_addr": "127.0.0.1:9001",
            "redundancy": { "mode": "caller", "remote_addr": "127.0.0.1:9002" }
        }))
        .expect("SRT output fixture");
        let redundancy = config.redundancy.clone().expect("leg 2");
        let (events, mut events_rx) = crate::manager::events::event_channel();
        let cancel = CancellationToken::new();
        let leg_up = [AtomicBool::new(false), AtomicBool::new(true)];
        let (connect_failures, leg1_attempts, leg2_attempts) =
            (AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0));
        let ctx = RedundantOutputCtx {
            config: &config,
            redundancy: &redundancy,
            cancel: &cancel,
            events: &events,
            leg_up: &leg_up,
            connect_failures: &connect_failures,
            leg1_attempts: &leg1_attempts,
            leg2_attempts: &leg2_attempts,
        };
        let failed = anyhow::anyhow!("connection setup failure: connection timed out");

        // Leg 1 failing while leg 2 carries.
        let mut leg1 = output_leg_connect_observer(ctx, 1);
        for attempt in 1..=20 {
            leg1(attempt, &failed);
        }
        assert_eq!(leg1_attempts.load(Ordering::Relaxed), 20);
        assert_eq!(connect_failures.load(Ordering::Relaxed), 0, "leg 2 carries the output");
        // Leg 2 lost: leg 1's count is the output's at once.
        leg_up[1].store(false, Ordering::Relaxed);
        ctx.publish_connect_failures();
        assert_eq!(connect_failures.load(Ordering::Relaxed), 20, "the output's own count");
        leg_up[1].store(true, Ordering::Relaxed);
        ctx.publish_connect_failures();
        assert_eq!(connect_failures.load(Ordering::Relaxed), 0, "leg 2 back");
        let raised: Vec<_> = std::iter::from_fn(|| events_rx.try_recv().ok()).collect();
        assert_eq!(raised.len(), 2, "at the 5th and 20th attempts");
        for (event, attempts) in raised.iter().zip([5, 20]) {
            assert_eq!(event.severity, EventSeverity::Warning, "leg 2 carries");
            assert_eq!(event.category, category::SRT);
            assert_eq!(event.output_id.as_deref(), Some("o1"));
            assert_eq!(event.message, peer_unreachable_message("o1", Some(1), attempts));
            let details = event.details.as_ref().expect("details");
            assert_eq!(details["error_code"], "srt_output_peer_unreachable");
            assert_eq!(details["leg"], 1);
            assert_eq!(details["attempts"], attempts);
            assert_eq!(details["remote_addr"], "127.0.0.1:9001");
            assert_eq!(details["mode"], "Caller");
            assert_eq!(details["other_leg"], "carrying");
        }

        // Leg 2 failing with leg 1 down: a Critical, and the output's count
        // untouched.
        leg_up[1].store(false, Ordering::Relaxed);
        connect_failures.store(0, Ordering::Relaxed);
        let mut leg2 = output_leg_connect_observer(ctx, 2);
        for attempt in 1..=5 {
            leg2(attempt, &failed);
        }
        assert_eq!(connect_failures.load(Ordering::Relaxed), 0, "leg 2 is not the output's count");
        assert_eq!(leg2_attempts.load(Ordering::Relaxed), 5);
        let raised: Vec<_> = std::iter::from_fn(|| events_rx.try_recv().ok()).collect();
        assert_eq!(raised.len(), 1);
        assert_eq!(raised[0].severity, EventSeverity::Critical, "leg 1 is down too");
        let details = raised[0].details.as_ref().expect("details");
        assert_eq!((details["leg"].as_u64(), details["other_leg"].as_str()), (Some(2), Some("down")));
        assert_eq!(details["remote_addr"], "127.0.0.1:9002");
    }

    /// A 2022-7 output's caller leg 1 counts its failed attempts on the
    /// output's `connect_failures` while its peer is away, and clears them
    /// once it connects, as the single-leg caller output does. The count
    /// used to stay 0 however long leg 1's peer stayed away.
    #[tokio::test]
    async fn a_2022_7_output_counts_leg_1_connect_failures_and_clears_them_on_connect() {
        // Held, answering nothing, until the far end binds it, so no other
        // test takes the port while leg 1 fails against it.
        let hold = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = hold.local_addr().unwrap().port();
        let config = redundant_output_config(serde_json::json!({
            "mode": "caller", "remote_addr": format!("127.0.0.1:{port}"),
            "connect_timeout_secs": 1,
        }));
        let stats = Arc::new(OutputStatsAccumulator::new("o1".into(), "o1".into(), "srt".into()));
        let (tx, _rx) = broadcast::channel(16);
        let cancel = CancellationToken::new();
        let output = spawn_redundant_output(config, &tx, stats.clone(), cancel.clone());

        let deadline = Instant::now() + Duration::from_secs(10);
        while stats.connect_failures.load(Ordering::Relaxed) == 0 {
            assert!(Instant::now() < deadline, "leg 1's failed attempts are counted");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        drop(hold);
        let peer_config: crate::config::models::SrtInputConfig =
            serde_json::from_value(serde_json::json!({
                "mode": "listener", "local_addr": format!("127.0.0.1:{port}"), "latency_ms": 200
            }))
            .expect("SRT listener fixture");
        let mut listener = crate::srt::connection::bind_srt_listener_for_input(&peer_config)
            .await
            .expect("the far end binds");
        let peer_cancel = CancellationToken::new();
        let _peer = tokio::time::timeout(
            Duration::from_secs(10),
            accept_srt_connection(&mut listener, &peer_cancel),
        )
        .await
        .expect("leg 1 redials in time")
        .expect("the far end accepts it");
        let deadline = Instant::now() + Duration::from_secs(5);
        while stats.connect_failures.load(Ordering::Relaxed) != 0 {
            assert!(Instant::now() < deadline, "leg 1's connect clears the count");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(10), output)
            .await
            .expect("the output stops")
            .expect("the output task does not panic");
    }

    /// A 2022-7 output's listener leg whose caller goes silent from the
    /// accept is dropped as stale within 3 s of its first send and
    /// re-accepted at once, with a Warning naming the leg (not the leg-lost
    /// one, and no `disconnected`); the next caller is attached and kept. A
    /// leg used to send into such a caller until libsrt's idle timeout (30 s
    /// by default) before it re-accepted.
    #[tokio::test]
    async fn a_2022_7_output_drops_a_stale_listener_leg_and_reaccepts() {
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let config = redundant_output_config(serde_json::json!({
            "mode": "listener", "local_addr": format!("127.0.0.1:{port}"),
        }));
        let stats = Arc::new(OutputStatsAccumulator::new("o1".into(), "o1".into(), "srt".into()));
        let (tx, _rx) = broadcast::channel(4096);
        let (_output, mut events_rx) =
            spawn_redundant_output_with_events(config, &tx, stats, cancel.child_token());
        let media = Arc::new(AtomicBool::new(false));
        pump_media_while(&tx, media.clone(), &cancel);

        let cut = Arc::new(AtomicBool::new(false));
        let relay =
            cuttable_udp_relay(format!("127.0.0.1:{port}").parse().unwrap(), cut.clone(), cancel.clone())
                .await;
        let caller: crate::config::models::SrtInputConfig =
            serde_json::from_value(serde_json::json!({
                "mode": "caller", "remote_addr": relay.to_string(), "latency_ms": 200,
                "connect_timeout_secs": 10
            }))
            .expect("SRT caller fixture");
        let connect_cancel = cancel.clone();
        let _silent = tokio::spawn(async move {
            crate::srt::connection::connect_srt_input(&caller, &connect_cancel).await
        });
        let mut events = Vec::new();
        wait_for_event(&mut events_rx, &mut events, "SRT output 'o1' connected").await;
        // Silent from the accept, and only then anything to send, so no ACK
        // can have come.
        cut.store(true, Ordering::Relaxed);
        media.store(true, Ordering::Relaxed);
        let first_send = Instant::now();
        let stale = "SRT output 'o1' 2022-7 leg 1 stale connection detected";
        wait_for_event(&mut events_rx, &mut events, stale).await;
        let after = first_send.elapsed();
        assert!(
            after >= Duration::from_millis(2_900) && after < Duration::from_secs(5),
            "stale {after:?} after the first send"
        );
        let event = events.iter().find(|e| e.message == stale).unwrap();
        assert_eq!(event.severity, EventSeverity::Warning);
        assert_eq!(event.category, category::SRT);
        assert_eq!(event.output_id.as_deref(), Some("o1"));
        let details = event.details.as_ref().expect("details");
        assert_eq!(details["leg"], 1);
        assert_eq!(details["mode"], "Listener");
        assert_eq!(details["other_leg"], "down");

        // Re-accepted at once: the next caller attaches and is kept.
        let peer = caller_of(port, &cancel).await;
        wait_for_events(&mut events_rx, &mut events, "SRT output 'o1' connected", 2).await;
        tokio::time::sleep(Duration::from_millis(4_000)).await;
        while let Ok(event) = events_rx.try_recv() {
            events.push(event);
        }
        assert_eq!(events.iter().filter(|e| e.message == stale).count(), 1, "a caller that ACKs is kept");
        assert!(
            !events.iter().any(|e| e.message.contains("lost; reconnecting")
                || e.message.contains("disconnected")),
            "{:?}",
            events.iter().map(|e| &e.message).collect::<Vec<_>>()
        );
        let more = tokio::time::timeout(Duration::from_secs(1), peer.recv())
            .await
            .expect("media arrives")
            .expect("the connection is up");
        assert_eq!(&more.data[..], &PairHarness::media()[..]);
    }

    /// A connection a 2022-7 output's listener held in its backlog while
    /// the leg was attached, whose caller then went silent past the idle
    /// timeout, is closed when the re-armed leg accepts it, and the next one
    /// accepted: no connected Info and no second leg-lost Warning for it. It
    /// used to be attached, announced, and lost again at its first send.
    #[tokio::test]
    async fn a_2022_7_output_skips_a_backlogged_connection_libsrt_gave_up() {
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let config = redundant_output_config(serde_json::json!({
            "mode": "listener", "local_addr": format!("127.0.0.1:{port}"),
            "peer_idle_timeout_secs": 2,
        }));
        let stats = Arc::new(OutputStatsAccumulator::new("o1".into(), "o1".into(), "srt".into()));
        let (tx, _rx) = broadcast::channel(4096);
        let (_output, mut events_rx) =
            spawn_redundant_output_with_events(config, &tx, stats, cancel.child_token());
        pump_media_while(&tx, Arc::new(AtomicBool::new(true)), &cancel);
        let mut events = Vec::new();
        let connected = "SRT output 'o1' connected";
        let lost = "SRT output 'o1' 2022-7 leg 1 lost; reconnecting";

        let first = caller_of(port, &cancel).await;
        wait_for_event(&mut events_rx, &mut events, connected).await;

        // A second caller while leg 1 is attached: the listener's backlog
        // takes it. It then goes silent until libsrt gives it up, which
        // takes its 17th expiry timer as well as the idle timeout: about
        // 5 s at loopback round trips, however short the timeout.
        let cut = Arc::new(AtomicBool::new(false));
        let relay =
            cuttable_udp_relay(format!("127.0.0.1:{port}").parse().unwrap(), cut.clone(), cancel.clone())
                .await;
        let _backlogged = caller_of(relay.port(), &cancel).await;
        cut.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_secs(7)).await;

        first.close().await.unwrap();
        wait_for_event(&mut events_rx, &mut events, lost).await;
        // Past the re-arm's 1 s and the backlogged connection's turn.
        tokio::time::sleep(Duration::from_millis(2_500)).await;
        while let Ok(event) = events_rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events.iter().filter(|e| e.message == connected).count(),
            1,
            "{:?}",
            events.iter().map(|e| &e.message).collect::<Vec<_>>()
        );
        assert_eq!(events.iter().filter(|e| e.message == lost).count(), 1);

        let next = caller_of(port, &cancel).await;
        wait_for_events(&mut events_rx, &mut events, connected, 2).await;
        let media = tokio::time::timeout(Duration::from_secs(2), next.recv())
            .await
            .expect("media arrives")
            .expect("the connection is up");
        assert_eq!(&media.data[..], &PairHarness::media()[..]);
    }

    /// One broadcast item, as an input publishes it.
    fn published(data: Vec<u8>, is_raw_ts: bool) -> RtpPacket {
        RtpPacket {
            data: Bytes::from(data),
            sequence_number: 0,
            rtp_timestamp: 0,
            recv_time_us: now_us(),
            is_raw_ts,
            upstream_seq: None,
            upstream_leg_id: None,
            sender_timestamp_us: None,
        }
    }

    /// An RTP/TS datagram: the header and six TS packets on PID 0x100.
    fn rtp_datagram(seq: u16) -> Vec<u8> {
        let mut ts = Vec::with_capacity(6 * 188);
        for _ in 0..6 {
            ts.extend_from_slice(&[0x47, 0x01, 0x00, 0x10]);
            ts.extend_from_slice(&[0xFF; 184]);
        }
        rtp_carrying(seq, &ts)
    }

    /// An RTP/TS datagram numbered `seq` carrying the TS packets `ts`.
    fn rtp_carrying(seq: u16, ts: &[u8]) -> Vec<u8> {
        let mut d = vec![0x80, 33];
        d.extend_from_slice(&seq.to_be_bytes());
        d.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
        d.extend_from_slice(ts);
        d
    }

    /// Spawns `config` on a flow of its own whose sender nothing else has
    /// subscribed, stopped by `cancel`: the flow's sender, and the events the
    /// output raises.
    fn spawn_output_alone(
        config: SrtOutputConfig,
        cancel: &CancellationToken,
    ) -> (broadcast::Sender<RtpPacket>, tokio::sync::mpsc::Receiver<crate::manager::events::Event>)
    {
        let stats = Arc::new(OutputStatsAccumulator::new("o1".into(), "o1".into(), "srt".into()));
        let (tx, rx) = broadcast::channel(64);
        drop(rx);
        let (event_sender, events_rx) = crate::manager::events::event_channel();
        let _output = spawn_srt_output(
            config,
            &tx,
            stats,
            cancel.child_token(),
            SrtOutputCtx {
                event_sender,
                flow_id: "f1".into(),
                input_format: None,
                compressed_audio_input: false,
                frame_rate_rx: None,
                active_input_rx: tokio::sync::watch::channel(String::new()).1,
            },
        );
        (tx, events_rx)
    }

    /// A caller connected to the listener output on `port`.
    async fn caller_of(port: u16, cancel: &CancellationToken) -> Arc<SrtSocket> {
        let caller: crate::config::models::SrtInputConfig =
            serde_json::from_value(serde_json::json!({
                "mode": "caller", "remote_addr": format!("127.0.0.1:{port}"), "latency_ms": 200
            }))
            .expect("SRT caller fixture");
        tokio::time::timeout(
            Duration::from_secs(10),
            crate::srt::connection::connect_srt_input(&caller, cancel),
        )
        .await
        .expect("caller connects in time")
        .expect("caller connects")
    }

    /// A listener output on `port` with `extra` in its config.
    fn listener_output(port: u16, extra: serde_json::Value) -> SrtOutputConfig {
        let mut config = serde_json::json!({
            "id": "o1", "name": "o1", "mode": "listener",
            "local_addr": format!("127.0.0.1:{port}"), "latency_ms": 200
        });
        config.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        serde_json::from_value(config).expect("SRT output fixture")
    }

    /// The flow's keepalive goes only into a raw-TS stream: held back before
    /// any media and while the media goes out RTP-framed, sent once it goes
    /// out raw TS, which a transcoding output's always does.
    #[test]
    fn keepalives_go_only_into_a_raw_ts_stream() {
        let keepalive = crate::engine::flow::null_ts_packet();
        let rtp = published(rtp_datagram(0), false);
        let raw = published(PairHarness::media().to_vec(), true);

        let mut gate = KeepaliveGate::default();
        assert!(!gate.admit(&keepalive, true), "before any media");
        assert!(gate.admit(&rtp, false));
        assert!(!gate.admit(&keepalive, true), "into an RTP-framed stream");
        assert!(gate.admit(&raw, true));
        assert!(gate.admit(&keepalive, true), "into a raw-TS stream");
        assert!(gate.admit(&rtp, false));
        assert!(!gate.admit(&keepalive, true), "and not once it turns RTP");

        // An RTP input through a transcode chain goes out raw TS.
        let mut gate = KeepaliveGate::default();
        assert!(gate.admit(&rtp, true));
        assert!(gate.admit(&keepalive, true));

        // NULL packets inside RTP are RTP media, not a keepalive.
        let mut null_rtp = rtp_datagram(1);
        null_rtp.truncate(12);
        null_rtp.extend_from_slice(&keepalive.data[..188 * 6]);
        let mut gate = KeepaliveGate::default();
        assert!(gate.admit(&published(null_rtp, false), false));
        assert!(!gate.admit(&keepalive, true));
    }

    /// An SRT output carries the flow's keepalive only once its media has
    /// gone out raw TS: the receiver's first datagram is the RTP the flow
    /// publishes after its keepalive, and no keepalive reaches it in among
    /// that RTP. Before, the keepalive went first, and a receiver that
    /// settles its framing on the first datagram took the RTP for raw TS.
    #[tokio::test]
    async fn an_srt_output_carries_keepalives_only_into_a_raw_ts_stream() {
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let peer_config: crate::config::models::SrtInputConfig =
            serde_json::from_value(serde_json::json!({
                "mode": "listener", "local_addr": format!("127.0.0.1:{port}"), "latency_ms": 200
            }))
            .expect("SRT listener fixture");
        let mut listener = crate::srt::connection::bind_srt_listener_for_input(&peer_config)
            .await
            .expect("the far end binds");
        let config: SrtOutputConfig = serde_json::from_value(serde_json::json!({
            "id": "o1", "name": "o1", "mode": "caller",
            "remote_addr": format!("127.0.0.1:{port}"), "latency_ms": 200
        }))
        .expect("SRT output fixture");
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let (tx, _events_rx) = spawn_output_alone(config, &cancel);
        let peer = tokio::time::timeout(
            Duration::from_secs(10),
            accept_srt_connection(&mut listener, &cancel),
        )
        .await
        .expect("the output dials in time")
        .expect("the far end accepts it");
        let deadline = Instant::now() + Duration::from_secs(10);
        while tx.receiver_count() == 0 {
            assert!(Instant::now() < deadline, "timed out waiting for the output to subscribe");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let keepalive = crate::engine::flow::null_ts_packet();
        let raw = PairHarness::media().to_vec();
        let sends = [
            keepalive.clone(),
            published(rtp_datagram(0), false),
            keepalive.clone(),
            published(rtp_datagram(1), false),
            published(raw.clone(), true),
            keepalive.clone(),
            published(raw.clone(), true),
        ];
        for item in sends {
            tx.send(item).expect("the output is subscribed");
            // One at a time, so the output reads each before the next.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let want = [rtp_datagram(0), rtp_datagram(1), raw.clone(), keepalive.data.to_vec(), raw];
        for (i, want) in want.iter().enumerate() {
            let got = tokio::time::timeout(Duration::from_secs(5), peer.recv())
                .await
                .unwrap_or_else(|_| panic!("datagram {i} arrives"))
                .expect("the connection stays up");
            assert_eq!(&got.data[..], &want[..], "datagram {i}");
        }
        let more = tokio::time::timeout(Duration::from_millis(500), peer.recv()).await;
        assert!(more.is_err(), "nothing else is sent");
    }

    /// `n` TS packets on PID 0x100, each with its own CC.
    fn ts_packets(n: u8) -> Vec<u8> {
        (0..n).flat_map(|cc| crate::engine::ts_test_fixtures::payload_packet(0x100, cc)).collect()
    }

    fn header_of(d: &[u8]) -> (u16, u32) {
        (u16::from_be_bytes([d[2], d[3]]), u32::from_be_bytes([d[8], d[9], d[10], d[11]]))
    }

    /// RTP datagrams that fit one live message go out as they came; from
    /// the first that does not, every RTP datagram is cut on TS-packet
    /// boundaries into six-packet datagrams under the stream's own SSRC and
    /// contiguous numbers, its CSRCs dropped and its timestamp kept. Raw TS
    /// and payloads of a raw-TS stream are left alone.
    #[test]
    fn an_rtp_stream_is_fitted_to_the_live_message() {
        let mut gate = KeepaliveGate::default();
        assert!(gate.admit(&published(rtp_datagram(0), false), false));
        let six = rtp_carrying(10, &ts_packets(6));
        let mut seven = vec![0x81, 33, 0, 11, 0, 0, 0x30, 0x39, 0, 0, 0, 1, 0xCC, 0xCC, 0xCC, 0xCC];
        seven.extend_from_slice(&ts_packets(7));
        let item = |d: &[u8]| (Bytes::copy_from_slice(d), 7u64);
        assert_eq!(gate.fit(vec![item(&six)]), vec![item(&six)], "fits: as it came");
        let out = gate.fit(vec![item(&seven), item(&six)]);
        assert_eq!(out.len(), 3, "six and one, then six");
        let (seq0, ssrc) = header_of(&out[0].0);
        assert_ne!(ssrc, 1, "the stream's own SSRC");
        for (i, (d, recv)) in out.iter().enumerate() {
            assert!(d.len() <= SRT_LIVE_MAX_MSG_BYTES);
            assert_eq!((d[0], d[1], *recv), (0x80, 33, 7));
            assert_eq!(header_of(d), (seq0.wrapping_add(i as u16), ssrc), "contiguous, one SSRC");
        }
        assert_eq!(u32::from_be_bytes([out[0].0[4], out[0].0[5], out[0].0[6], out[0].0[7]]), 12_345);
        let ts: Vec<u8> = out.iter().flat_map(|(d, _)| d[12..].to_vec()).collect();
        let want: Vec<u8> = [ts_packets(7), ts_packets(6)].concat();
        assert_eq!(ts, want, "the TS packets in order, none split");
        let raw = item(&ts_packets(7));
        assert_eq!(gate.fit(vec![raw.clone()]), vec![raw.clone()], "raw TS passes");

        let mut raw_stream = KeepaliveGate::default();
        assert!(raw_stream.admit(&published(ts_packets(7), true), true));
        assert_eq!(raw_stream.fit(vec![item(&seven)]), vec![item(&seven)], "not an RTP stream");
    }

    /// An RTP/UDP input's seven-packet datagrams (1328 bytes) reach an SRT
    /// receiver as whole RTP datagrams: each fits one live message, under
    /// one SSRC with contiguous numbers. They used to arrive cut into 1316
    /// bytes and a 12-byte tail with no RTP header.
    #[tokio::test]
    async fn an_srt_output_carries_seven_packet_rtp_datagrams_whole() {
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let peer_config: crate::config::models::SrtInputConfig =
            serde_json::from_value(serde_json::json!({
                "mode": "listener", "local_addr": format!("127.0.0.1:{port}"), "latency_ms": 200
            }))
            .expect("SRT listener fixture");
        let mut listener = crate::srt::connection::bind_srt_listener_for_input(&peer_config)
            .await
            .expect("the far end binds");
        let config: SrtOutputConfig = serde_json::from_value(serde_json::json!({
            "id": "o1", "name": "o1", "mode": "caller",
            "remote_addr": format!("127.0.0.1:{port}"), "latency_ms": 200
        }))
        .expect("SRT output fixture");
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let (tx, _events_rx) = spawn_output_alone(config, &cancel);
        let peer = tokio::time::timeout(
            Duration::from_secs(10),
            accept_srt_connection(&mut listener, &cancel),
        )
        .await
        .expect("the output dials in time")
        .expect("the far end accepts it");
        let deadline = Instant::now() + Duration::from_secs(10);
        while tx.receiver_count() == 0 {
            assert!(Instant::now() < deadline, "timed out waiting for the output to subscribe");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for seq in 0..3u16 {
            tx.send(published(rtp_carrying(seq, &ts_packets(7)), false)).expect("subscribed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut got = Vec::new();
        for i in 0..6 {
            let d = tokio::time::timeout(Duration::from_secs(5), peer.recv())
                .await
                .unwrap_or_else(|_| panic!("datagram {i} arrives"))
                .expect("the connection stays up");
            got.push(d.data.to_vec());
        }
        let more = tokio::time::timeout(Duration::from_millis(500), peer.recv()).await;
        assert!(more.is_err(), "nothing else is sent");
        let (seq0, ssrc) = header_of(&got[0]);
        for (i, d) in got.iter().enumerate() {
            assert_eq!(d[0] >> 6, 2, "datagram {i} is RTP");
            assert_eq!(header_of(d), (seq0.wrapping_add(i as u16), ssrc), "datagram {i}");
            assert_eq!(d.len(), 12 + if i % 2 == 0 { 6 } else { 1 } * TS_PACKET_SIZE);
        }
        let ts: Vec<u8> = got.iter().flat_map(|d| d[12..].to_vec()).collect();
        assert_eq!(ts, [ts_packets(7), ts_packets(7), ts_packets(7)].concat());
    }

    /// A listener output whose input never delivers holds the caller: its
    /// liveness probe, offered nothing to send now the keepalives are held
    /// back, cannot judge the connection and keeps it rather than calling it
    /// stale every 3 s; and when the caller goes, the output still notices
    /// with nothing to send, on its peer check, and waits for the next.
    #[tokio::test]
    async fn a_silent_listener_output_keeps_its_caller_and_notices_it_go() {
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let (tx, mut events_rx) =
            spawn_output_alone(listener_output(port, serde_json::json!({})), &cancel);
        let (pump_tx, stop) = (tx.clone(), cancel.clone());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(50));
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tick.tick() => {
                        let _ = pump_tx.send(crate::engine::flow::null_ts_packet());
                    }
                }
            }
        });
        let peer = caller_of(port, &cancel).await;

        // Past the probe's 3 s.
        let quiet = tokio::time::timeout(Duration::from_secs(4), peer.recv()).await;
        assert!(quiet.is_err(), "the caller is sent nothing and stays connected");
        let mut events = Vec::new();
        while let Ok(event) = events_rx.try_recv() {
            events.push(event);
        }
        assert!(
            !events.iter().any(|e| e.message.contains("stale connection")),
            "{:?}",
            events.iter().map(|e| &e.message).collect::<Vec<_>>()
        );

        peer.close().await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            while let Ok(event) = events_rx.try_recv() {
                events.push(event);
            }
            if events.iter().any(|e| e.message == "SRT output 'o1' disconnected") {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for the output to notice");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The listener probe's 3 s run from the first datagram it offers: media
    /// that first comes late in the window is still given all of it, and a
    /// probe offered nothing gives its verdict 3 s after the accept.
    #[test]
    fn the_listener_probe_judges_from_its_first_offer() {
        let accepted = Instant::now();
        let mut window = ProbeWindow::new(accepted);
        assert!(!window.offered());
        assert_eq!(window.deadline(), accepted + PROBE_WINDOW);

        let late = accepted + Duration::from_millis(2_800);
        window.offer(late);
        assert!(window.offered());
        assert_eq!(window.deadline(), late + PROBE_WINDOW);
        window.offer(late + Duration::from_millis(100));
        assert_eq!(window.deadline(), late + PROBE_WINDOW, "the first offer counts");
    }

    /// A loopback UDP relay in front of `target`, holding each datagram
    /// toward it `delay` before passing it on: a second address for one SRT
    /// listener, or a long path to it. Each client address gets an upstream
    /// socket of its own, so the far end sees each as a separate peer.
    async fn udp_relay(
        target: std::net::SocketAddr,
        delay: Duration,
        cancel: CancellationToken,
    ) -> std::net::SocketAddr {
        use tokio::net::UdpSocket;
        let down = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = down.local_addr().unwrap();
        tokio::spawn(async move {
            let mut upstreams: std::collections::HashMap<
                std::net::SocketAddr,
                tokio::sync::mpsc::UnboundedSender<(Instant, Bytes)>,
            > = std::collections::HashMap::new();
            let mut buf = vec![0u8; 2048];
            loop {
                let (n, client) = tokio::select! {
                    _ = cancel.cancelled() => break,
                    r = down.recv_from(&mut buf) => match r {
                        Ok(r) => r,
                        Err(_) => continue,
                    },
                };
                let queue = match upstreams.get(&client) {
                    Some(queue) => queue.clone(),
                    None => {
                        let up = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                        up.connect(target).await.unwrap();
                        let (back, down, stop) = (up.clone(), down.clone(), cancel.clone());
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 2048];
                            loop {
                                tokio::select! {
                                    _ = stop.cancelled() => break,
                                    r = back.recv(&mut buf) => if let Ok(n) = r {
                                        let _ = down.send_to(&buf[..n], client).await;
                                    },
                                }
                            }
                        });
                        // One queue per client, so the delay keeps the order.
                        let (queue, mut held) =
                            tokio::sync::mpsc::unbounded_channel::<(Instant, Bytes)>();
                        let stop = cancel.clone();
                        tokio::spawn(async move {
                            while let Some((due, datagram)) = held.recv().await {
                                tokio::select! {
                                    _ = stop.cancelled() => break,
                                    _ = tokio::time::sleep_until(due) => {}
                                }
                                let _ = up.send(&datagram).await;
                            }
                        });
                        upstreams.insert(client, queue.clone());
                        queue
                    }
                };
                let datagram = Bytes::copy_from_slice(&buf[..n]);
                let _ = queue.send((Instant::now() + delay, datagram));
            }
        });
        addr
    }

    /// Waits up to 10 s for an event whose message is `message`, keeping
    /// every event read in `events`.
    async fn wait_for_event(
        events_rx: &mut tokio::sync::mpsc::Receiver<crate::manager::events::Event>,
        events: &mut Vec<crate::manager::events::Event>,
        message: &str,
    ) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            while let Ok(event) = events_rx.try_recv() {
                events.push(event);
            }
            if events.iter().any(|e| e.message == message) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {message:?}; saw {:?}",
                events.iter().map(|e| &e.message).collect::<Vec<_>>()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A listener output whose input first delivers late in the probe's
    /// window keeps its caller over a long path: the probe judges from that
    /// first media datagram, not from the accept. Run from the accept, the
    /// window closed before the caller's ACK, 0.5 s on its way back, could
    /// arrive, and a healthy caller was dropped as stale.
    #[tokio::test]
    async fn a_listener_output_whose_media_comes_late_keeps_a_distant_caller() {
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let (tx, mut events_rx) =
            spawn_output_alone(listener_output(port, serde_json::json!({})), &cancel);
        // The flow: its keepalive until `media` is set, then raw TS.
        let media = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (pump_tx, pump_media, stop) = (tx.clone(), media.clone(), cancel.clone());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tick.tick() => {
                        let item = if pump_media.load(Ordering::Relaxed) {
                            published(PairHarness::media().to_vec(), true)
                        } else {
                            crate::engine::flow::null_ts_packet()
                        };
                        let _ = pump_tx.send(item);
                    }
                }
            }
        });
        // Everything the caller sends, its ACKs among it, takes 0.5 s.
        let relay = udp_relay(
            format!("127.0.0.1:{port}").parse().unwrap(),
            Duration::from_millis(500),
            cancel.clone(),
        )
        .await;
        let caller: crate::config::models::SrtInputConfig =
            serde_json::from_value(serde_json::json!({
                "mode": "caller", "remote_addr": relay.to_string(), "latency_ms": 200,
                "connect_timeout_secs": 10
            }))
            .expect("SRT caller fixture");
        let connect_cancel = cancel.clone();
        let peer = tokio::spawn(async move {
            crate::srt::connection::connect_srt_input(&caller, &connect_cancel).await
        });
        let mut events = Vec::new();
        wait_for_event(&mut events_rx, &mut events, "SRT output 'o1' connected").await;
        let accepted = Instant::now();
        let peer = tokio::time::timeout(Duration::from_secs(10), peer)
            .await
            .expect("caller connects in time")
            .expect("connect task")
            .expect("caller connects");

        // First media 2.6 s into the window: its ACK is back at about 3.1 s.
        tokio::time::sleep_until(accepted + Duration::from_millis(2_600)).await;
        media.store(true, Ordering::Relaxed);
        let first = tokio::time::timeout(Duration::from_secs(5), peer.recv())
            .await
            .expect("media arrives")
            .expect("the connection stays up");
        assert_eq!(&first.data[..], &PairHarness::media()[..]);

        // Past the 3 s from the first media.
        tokio::time::sleep_until(accepted + Duration::from_millis(6_500)).await;
        while let Ok(event) = events_rx.try_recv() {
            events.push(event);
        }
        assert!(
            !events.iter().any(|e| e.message.contains("stale connection")
                || e.message.contains("disconnected")),
            "{:?}",
            events.iter().map(|e| &e.message).collect::<Vec<_>>()
        );
        let more = tokio::time::timeout(Duration::from_secs(1), peer.recv())
            .await
            .expect("media still arrives")
            .expect("the connection is still up");
        assert_eq!(&more.data[..], &PairHarness::media()[..]);
    }

    /// A UDP relay to `target` that passes everything both ways until `cut`
    /// is set, and nothing after: a caller that goes silent the moment it is
    /// accepted, as one whose handshake timed out on its side does.
    async fn cuttable_udp_relay(
        target: std::net::SocketAddr,
        cut: Arc<AtomicBool>,
        cancel: CancellationToken,
    ) -> std::net::SocketAddr {
        use tokio::net::UdpSocket;
        let down = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = down.local_addr().unwrap();
        tokio::spawn(async move {
            let mut ups: std::collections::HashMap<std::net::SocketAddr, Arc<UdpSocket>> =
                std::collections::HashMap::new();
            let mut buf = vec![0u8; 2048];
            loop {
                let (n, client) = tokio::select! {
                    _ = cancel.cancelled() => break,
                    r = down.recv_from(&mut buf) => match r {
                        Ok(r) => r,
                        Err(_) => continue,
                    },
                };
                if cut.load(Ordering::Relaxed) {
                    continue;
                }
                let up = match ups.get(&client) {
                    Some(up) => up.clone(),
                    None => {
                        let up = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                        up.connect(target).await.unwrap();
                        let (back, down, cut, stop) = (up.clone(), down.clone(), cut.clone(), cancel.clone());
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 2048];
                            loop {
                                tokio::select! {
                                    _ = stop.cancelled() => break,
                                    r = back.recv(&mut buf) => if let Ok(n) = r
                                        && !cut.load(Ordering::Relaxed)
                                    {
                                        let _ = down.send_to(&buf[..n], client).await;
                                    },
                                }
                            }
                        });
                        ups.insert(client, up.clone());
                        up
                    }
                };
                let _ = up.send(&buf[..n]).await;
            }
        });
        addr
    }

    /// A listener output that delays its stream, so runs no probe, accepts
    /// a caller through `relay`'s cut, the flow publishing media every
    /// 20 ms. Returns the output's events and the caller's connect task.
    async fn delayed_listener_with_caller(
        cancel: &CancellationToken,
        cut: Arc<AtomicBool>,
    ) -> (
        tokio::sync::mpsc::Receiver<crate::manager::events::Event>,
        tokio::task::JoinHandle<anyhow::Result<Arc<SrtSocket>>>,
    ) {
        // The delay releases by `now_us`, which reads 0 until the epoch is set.
        crate::util::time::init_epoch();
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let (tx, events_rx) = spawn_output_alone(
            listener_output(port, serde_json::json!({ "delay": { "mode": "fixed", "ms": 20 } })),
            cancel,
        );
        let (pump_tx, stop) = (tx.clone(), cancel.clone());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tick.tick() => {
                        let _ = pump_tx.send(published(PairHarness::media().to_vec(), true));
                    }
                }
            }
        });
        let relay = cuttable_udp_relay(format!("127.0.0.1:{port}").parse().unwrap(), cut, cancel.clone()).await;
        let caller: crate::config::models::SrtInputConfig =
            serde_json::from_value(serde_json::json!({
                "mode": "caller", "remote_addr": relay.to_string(), "latency_ms": 200,
                "connect_timeout_secs": 10
            }))
            .expect("SRT caller fixture");
        let connect_cancel = cancel.clone();
        let peer = tokio::spawn(async move {
            crate::srt::connection::connect_srt_input(&caller, &connect_cancel).await
        });
        (events_rx, peer)
    }

    /// A listener output that runs no probe (here a delay) judges a new
    /// caller by the ACKs to its own first sends: a caller silent from the
    /// accept is stale within 3 s of the first datagram sent, as the probe
    /// would find it. It used to be kept until libsrt's idle timeout (30 s
    /// by default), holding the caller's retry off.
    #[tokio::test]
    async fn a_listener_output_without_a_probe_drops_a_caller_silent_from_the_accept() {
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let cut = Arc::new(AtomicBool::new(false));
        let (mut events_rx, _peer) = delayed_listener_with_caller(&cancel, cut.clone()).await;
        let mut events = Vec::new();
        wait_for_event(&mut events_rx, &mut events, "SRT output 'o1' connected").await;
        cut.store(true, Ordering::Relaxed);
        let accepted = Instant::now();
        wait_for_event(&mut events_rx, &mut events, "SRT output 'o1' stale connection detected").await;
        let after = accepted.elapsed();
        assert!(
            after >= Duration::from_millis(2_900) && after < Duration::from_secs(5),
            "stale {after:?} after the accept"
        );
        assert!(
            !events.iter().any(|e| e.message.contains("disconnected")),
            "{:?}",
            events.iter().map(|e| &e.message).collect::<Vec<_>>()
        );
    }

    /// A healthy caller of a listener output that runs no probe is kept: its
    /// ACKs answer the forward loop's first sends, and media goes on
    /// arriving past the 3 s.
    #[tokio::test]
    async fn a_listener_output_without_a_probe_keeps_a_caller_that_acks() {
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let (mut events_rx, peer) = delayed_listener_with_caller(&cancel, Arc::new(AtomicBool::new(false))).await;
        let mut events = Vec::new();
        wait_for_event(&mut events_rx, &mut events, "SRT output 'o1' connected").await;
        let accepted = Instant::now();
        let peer = tokio::time::timeout(Duration::from_secs(10), peer)
            .await
            .expect("caller connects in time")
            .expect("connect task")
            .expect("caller connects");
        tokio::time::sleep_until(accepted + Duration::from_millis(4_500)).await;
        while let Ok(event) = events_rx.try_recv() {
            events.push(event);
        }
        assert!(
            !events.iter().any(|e| e.message.contains("stale connection")
                || e.message.contains("disconnected")),
            "{:?}",
            events.iter().map(|e| &e.message).collect::<Vec<_>>()
        );
        let more = tokio::time::timeout(Duration::from_secs(1), peer.recv())
            .await
            .expect("media still arrives")
            .expect("the connection is still up");
        assert_eq!(&more.data[..], &PairHarness::media()[..]);
    }

    /// A bonded caller output whose input is silent still notices its group
    /// fail: every member lost, it raises `disconnected` and redials. It has
    /// nothing to send — the flow's keepalives are held back — so it reads
    /// the group's status, which libsrt turns terminal only once no member is
    /// left; a send used to be what found it.
    #[tokio::test]
    async fn a_silent_bonded_caller_output_notices_its_group_fail() {
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let peer_config: crate::config::models::SrtInputConfig =
            serde_json::from_value(serde_json::json!({
                "mode": "listener", "local_addr": format!("127.0.0.1:{port}"), "latency_ms": 200
            }))
            .expect("SRT listener fixture");
        let mut listener = crate::srt::connection::bind_srt_listener_for_bonded_input(&peer_config)
            .await
            .expect("the far end binds");
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        // A second address for the same listener: two members need two
        // endpoints.
        let relay = udp_relay(
            format!("127.0.0.1:{port}").parse().unwrap(),
            Duration::ZERO,
            cancel.clone(),
        )
        .await;
        let config: SrtOutputConfig = serde_json::from_value(serde_json::json!({
            "id": "o1", "name": "o1", "mode": "caller",
            "remote_addr": format!("127.0.0.1:{port}"), "latency_ms": 200,
            "bonding": { "mode": "broadcast", "endpoints": [
                { "addr": format!("127.0.0.1:{port}") },
                { "addr": relay.to_string() },
            ] },
        }))
        .expect("SRT output fixture");
        let (tx, mut events_rx) = spawn_output_alone(config, &cancel);
        let (pump_tx, stop) = (tx.clone(), cancel.clone());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(50));
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tick.tick() => {
                        let _ = pump_tx.send(crate::engine::flow::null_ts_packet());
                    }
                }
            }
        });
        let group = tokio::time::timeout(
            Duration::from_secs(10),
            accept_srt_connection(&mut listener, &cancel),
        )
        .await
        .expect("the output dials in time")
        .expect("the far end accepts it");
        // Both members up, so closing the far end leaves the output none.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let up = group
                .member_stats()
                .await
                .iter()
                .filter(|m| {
                    matches!(
                        m.member_status,
                        srt_transport::MemberStatus::Idle | srt_transport::MemberStatus::Running
                    )
                })
                .count();
            if up == 2 {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for both members");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let mut events = Vec::new();
        wait_for_event(&mut events_rx, &mut events, "SRT bonded output 'o1' connected").await;

        group.close().await.unwrap();
        wait_for_event(&mut events_rx, &mut events, "SRT bonded output 'o1' disconnected").await;
    }

    /// The listener probe runs only on an output whose forward loop sends
    /// what the flow publishes unchanged: not with SMPTE 302M, a delay, a
    /// program filter or a PID rewrite, nor with a transcode chain
    /// (`a_transcoding_listener_output_sends_no_rtp_ahead_of_its_raw_ts`);
    /// those judge the caller by the forward loop's own sends
    /// (`a_listener_output_without_a_probe_drops_a_caller_silent_from_the_accept`).
    #[test]
    fn only_an_output_running_no_stage_forwards_unchanged() {
        let unchanged = |extra: serde_json::Value| {
            let config = listener_output(9000, extra);
            let filter = config.program_number.map(TsProgramFilter::new);
            forwards_unchanged(
                &config,
                filter.as_ref(),
                build_pid_remapper(&config).as_ref(),
                build_pid_overrides_rewriter(&config).as_ref(),
                None,
            )
        };
        assert!(unchanged(serde_json::json!({})));
        for stage in [
            serde_json::json!({ "transport_mode": "audio_302m" }),
            serde_json::json!({ "delay": { "mode": "fixed", "ms": 100 } }),
            serde_json::json!({ "program_number": 1 }),
            serde_json::json!({ "pid_map": { "256": 512 } }),
            serde_json::json!({ "pid_overrides": { "1": { "video_pid": 512 } } }),
        ] {
            assert!(!unchanged(stage.clone()), "{stage}");
        }
    }

    /// A listener output that transcodes, fed an RTP-framed input, sends a
    /// new caller the transcode chain's raw TS and nothing ahead of it. Its
    /// liveness probe sends what the flow publishes as it came, so it does
    /// not run there: it sent the input's RTP datagrams first, and a receiver
    /// that settles its framing on the first datagram then dropped every
    /// raw-TS datagram after them.
    #[cfg(feature = "fdk-aac")]
    #[tokio::test]
    async fn a_transcoding_listener_output_sends_no_rtp_ahead_of_its_raw_ts() {
        use crate::engine::ts_test_fixtures::{
            packetize_sections, pat_packet, payload_packet, pmt_section,
        };
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let config =
            listener_output(port, serde_json::json!({ "audio_encode": { "codec": "aac_lc" } }));
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let (tx, _events_rx) = spawn_output_alone(config, &cancel);
        // The flow: an RTP input whose program carries video alone, which the
        // chain passes through, raw TS.
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[])]);
        let (pump_tx, stop) = (tx.clone(), cancel.clone());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            let mut seq = 0u16;
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tick.tick() => {}
                }
                let cc = seq as u8;
                let mut ts = pat_packet(&[(1, 0x1000)], 0, cc).to_vec();
                ts.extend_from_slice(&packetize_sections(0x1000, &[&pmt], cc)[0]);
                for i in 0..5 {
                    let video_cc = cc.wrapping_mul(5).wrapping_add(i);
                    ts.extend_from_slice(&payload_packet(0x100, video_cc));
                }
                let _ = pump_tx.send(published(rtp_carrying(seq, &ts), false));
                seq = seq.wrapping_add(1);
            }
        });
        let peer = caller_of(port, &cancel).await;

        // Everything the caller is sent over 2 s from the first datagram.
        let first = tokio::time::timeout(Duration::from_secs(10), peer.recv())
            .await
            .expect("the transcoded stream arrives")
            .expect("the connection stays up");
        let mut got = vec![first.data];
        let until = Instant::now() + Duration::from_secs(2);
        while let Ok(Ok(datagram)) = tokio::time::timeout_at(until, peer.recv()).await {
            got.push(datagram.data);
        }
        for (i, datagram) in got.iter().enumerate() {
            assert_eq!(datagram[0], 0x47, "datagram {i} of {} is raw TS, not RTP", got.len());
        }
    }

    /// A listener output's forward loop goes on from what its liveness probe
    /// learnt of the connection's framing: once the probe has sent raw-TS
    /// media, the flow's keepalives through the input gap after it go on
    /// reaching the caller when the probe is done, as they did during it.
    /// Started afresh, the forward loop took the framing for unknown and held
    /// them back until the input delivered again.
    #[tokio::test]
    async fn a_listener_output_goes_on_from_the_framing_its_probe_learnt() {
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let (tx, _events_rx) =
            spawn_output_alone(listener_output(port, serde_json::json!({})), &cancel);
        let peer = caller_of(port, &cancel).await;
        // The probe subscribes once it has accepted the caller.
        let deadline = Instant::now() + Duration::from_secs(10);
        while tx.receiver_count() == 0 {
            assert!(Instant::now() < deadline, "timed out waiting for the probe to subscribe");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Five media datagrams, then the input falls silent: the flow's
        // keepalive alone, every 50 ms.
        let media = PairHarness::media();
        for _ in 0..5 {
            tx.send(published(media.to_vec(), true)).expect("the probe is subscribed");
        }
        let (pump_tx, stop) = (tx.clone(), cancel.clone());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(50));
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tick.tick() => {
                        let _ = pump_tx.send(crate::engine::flow::null_ts_packet());
                    }
                }
            }
        });
        let first = tokio::time::timeout(Duration::from_secs(5), peer.recv())
            .await
            .expect("media arrives")
            .expect("the connection stays up");
        assert_eq!(&first.data[..], &media[..]);
        let first_at = Instant::now();

        // The probe's 3 s run from its first datagram, which reached the
        // caller a latency after it went: a keepalive arriving 3.6 s after it
        // came from the forward loop.
        let keepalive = crate::engine::flow::null_ts_packet().data;
        let mut from_forward_loop = 0;
        let until = first_at + Duration::from_secs(5);
        while let Ok(Ok(datagram)) = tokio::time::timeout_at(until, peer.recv()).await {
            if datagram.data == keepalive
                && Instant::now() > first_at + Duration::from_millis(3_600)
            {
                from_forward_loop += 1;
            }
        }
        assert!(from_forward_loop > 0, "the forward loop sends the keepalives on");
    }

    /// A live programme published onto the flow, as `Mp2Programme` chunks
    /// 40 ms apart, until `cancel`.
    #[cfg(feature = "media-codecs")]
    fn pump_live_programme(tx: &broadcast::Sender<RtpPacket>, cancel: &CancellationToken) {
        use crate::engine::ts_test_fixtures::Mp2Programme;
        let (pump_tx, stop) = (tx.clone(), cancel.clone());
        tokio::spawn(async move {
            let mut source = Mp2Programme::new(20);
            let start = Instant::now();
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            let mut k = 0u64;
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tick.tick() => {
                        while start.elapsed() >= Duration::from_millis(40 * k) {
                            let Some(chunk) = source.chunk(k) else { return };
                            let _ = pump_tx.send(published(chunk, true));
                            k += 1;
                        }
                    }
                }
            }
        });
    }

    /// Everything `peer` receives for `how_long`, as one TS.
    #[cfg(feature = "media-codecs")]
    async fn read_for(peer: &SrtSocket, how_long: Duration) -> Vec<u8> {
        let mut ts = Vec::new();
        let until = Instant::now() + how_long;
        while let Ok(Ok(datagram)) = tokio::time::timeout_at(until, peer.recv()).await {
            ts.extend_from_slice(&datagram.data);
        }
        ts
    }

    /// A transcoding listener output padded to CBR owes a re-joining caller
    /// nothing for the reconnection gap: each connection's padder is its
    /// own, its wall-clock budget starting with the connection. Carried
    /// across, the padder owed the gap's worth of NULL packets — about 800
    /// at 1 Mbit/s over a gap of 1.2 s — and sent them in bursts of up to
    /// 350 with the new connection's first chunks. Judged on the
    /// programme's own clock: the NULL packets the new connection carries up
    /// to 300 ms of PCR past its first, which at 1 Mbit/s less the
    /// programme's own rate are some 150.
    #[cfg(feature = "media-codecs")]
    #[tokio::test]
    async fn a_padded_listener_output_owes_a_rejoining_caller_nothing_for_the_gap() {
        use crate::engine::ts_parse::{extract_pcr, ts_pid};
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let (tx, _events_rx) = spawn_output_alone(
            listener_output(
                port,
                serde_json::json!({ "audio_encode": { "codec": "aac_lc" }, "cbr_pad_to_kbps": 1_000 }),
            ),
            &cancel,
        );
        pump_live_programme(&tx, &cancel);

        let first = caller_of(port, &cancel).await;
        let first_ts = read_for(&first, Duration::from_millis(1_000)).await;
        assert!(
            first_ts.chunks(TS_PACKET_SIZE).any(|p| ts_pid(p) == 0x1FFF),
            "the first connection is padded"
        );
        first.close().await.unwrap();

        // The output re-accepts a second after it sees the first caller go.
        let second = caller_of(port, &cancel).await;
        let second_ts = read_for(&second, Duration::from_millis(2_000)).await;
        let mut first_pcr = None;
        let mut nulls = 0;
        for p in second_ts.chunks(TS_PACKET_SIZE) {
            if let Some(pcr) = extract_pcr(p) {
                let start = *first_pcr.get_or_insert(pcr);
                if pcr >= start + 300 * 27_000 {
                    break;
                }
            }
            nulls += usize::from(ts_pid(p) == 0x1FFF);
        }
        assert!(first_pcr.is_some(), "the second connection carries the programme");
        assert!(nulls < 300, "{nulls} NULL packets in the second connection's first 300 ms");
    }

    /// The bench's N3, on loopback: a listener output re-encoding a live
    /// programme's audio, its caller re-joining. The second caller's stream
    /// starts on the programme as it is when it joins and is one a receiver
    /// can follow from its first byte. The output kept its transcode chain
    /// from one connection to the next and took one chunk from it per chunk
    /// it gave it: the second caller first got TS the first one never did,
    /// then the PCR jumped over the reconnection gap with no DI, and a
    /// receiving edge stepped its audio PTS by about a second.
    // The MP2 programme is built by libavcodec, and the chain's TS audio
    // replacer encodes the `aac_lc` target through fdk-aac alone.
    #[cfg(all(feature = "media-codecs", feature = "fdk-aac"))]
    #[tokio::test]
    async fn a_transcoding_listener_output_starts_a_rejoining_caller_on_the_live_programme() {
        use crate::engine::ts_test_fixtures::{
            assert_one_followable_stream, programme_events, ProgrammeEvent,
        };
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let (tx, _events_rx) = spawn_output_alone(
            listener_output(port, serde_json::json!({ "audio_encode": { "codec": "aac_lc" } })),
            &cancel,
        );
        // The programme, live: chunk k published 40 ms * k after the start.
        pump_live_programme(&tx, &cancel);

        let first = caller_of(port, &cancel).await;
        let first_events = programme_events(&read_for(&first, Duration::from_millis(1_500)).await);
        let last_seen = first_events
            .iter()
            .rev()
            .find_map(|e| match e {
                ProgrammeEvent::Pcr(v) => Some(*v),
                _ => None,
            })
            .expect("the first caller got the programme");
        first.close().await.unwrap();

        // The output re-accepts a second after it sees the first caller go,
        // so the second one joins the programme at least that much later.
        let second = caller_of(port, &cancel).await;
        let second_ts = read_for(&second, Duration::from_millis(3_000)).await;
        assert_one_followable_stream(&programme_events(&second_ts), last_seen + 13_500_000);
    }
}
