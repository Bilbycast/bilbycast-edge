// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Per-output delay buffer for stream synchronization.
//!
//! When a flow fans out to multiple outputs with different processing
//! latencies (e.g., a clean SRT feed alongside a commentary-processed
//! feed), the faster output can be delayed to match the slower one.
//!
//! The [`DelayBuffer`] queues received packets and releases them after
//! a configurable delay, counted from the packet's `recv_time_us` on the
//! node's monotonic clock ([`crate::util::time::now_us`]) — or, for an
//! input that stamps the Unix wall clock instead (RTMP, WebRTC, replay),
//! from when the output took the packet ([`DelayBuffer::push`]).
//!
//! # Performance
//!
//! - **Non-blocking**: packets are consumed from the broadcast channel
//!   immediately; only the socket send is deferred.
//! - **Zero-copy**: `RtpPacket.data` uses `bytes::Bytes` — moving
//!   packets into/out of the VecDeque copies only the struct, not the
//!   payload.
//! - **O(1) amortized** push/pop (VecDeque ring buffer).
//! - Bounded by bytes, not packets: past [`DELAY_BUFFER_MAX_BYTES`] the
//!   oldest packets are dropped, each counted into the output's
//!   `packets_dropped`, and an overflow episode raises one Warning
//!   `output_delay_overflow` ([`DelayBuffer::push_for_output`]).

use std::collections::VecDeque;
use std::sync::atomic::Ordering;

use super::packet::RtpPacket;
use crate::manager::events::{EventSender, EventSeverity, category};
use crate::stats::collector::OutputStatsAccumulator;

/// A FIFO delay buffer that holds packets until their scheduled
/// release time (`from_us + delay_us`, [`Held`]) has passed.
///
/// Packets arrive in increasing `recv_time_us` order from the broadcast
/// channel, so the queue is sorted — no heap or binary search needed — and
/// it is drained front first, so it never reorders.
pub struct DelayBuffer {
    delay_us: u64,
    buffer: VecDeque<Held>,
    max_bytes: usize,
    queued_bytes: usize,
    overflow_dropped: u64,
    overflow_dropped_bytes: u64,
    /// `from_us` of the packet whose push last shed one, so the next shed
    /// can tell whether it continues that overflow episode.
    last_shed_us: Option<u64>,
}

/// A packet in the buffer and the instant its delay counts from.
struct Held {
    /// The packet's `recv_time_us`, or the instant the output took it when
    /// that stamp is not on the monotonic clock ([`DelayBuffer::push`]).
    from_us: u64,
    packet: RtpPacket,
}

/// Byte bound of a delay buffer, each packet charged its payload and its
/// slot ([`charge`]).
///
/// The bound used to be a packet count, `max((delay_s + 2) * 2000, 16384)`,
/// which reasoned in about 2 000 TS datagrams a second: a 10 s delay held
/// 24 000 datagrams and dropped packets above about 25 Mbit/s, a 5 s delay
/// above 34 Mbit/s. Counted in bytes the bound does not depend on the rate
/// or on the item shape (RTMP / RTSP publish a whole access unit per
/// packet), and a 10 s delay holds up to about 50 Mbit/s of 1316-byte
/// datagrams.
///
/// 64 MiB because this buffer's whole job is to hold seconds of stream; a
/// delay that needs more at its rate is past what one output may hold, and
/// shedding (counted and reported) beats an OOM.
const DELAY_BUFFER_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Stream time without a shed packet after which the next shed begins a
/// new overflow episode, with a Warning of its own.
const OVERFLOW_EPISODE_QUIET_US: u64 = 60_000_000;

/// What a packet costs against [`DELAY_BUFFER_MAX_BYTES`]: its payload and
/// the slot that holds it.
fn charge(packet: &RtpPacket) -> usize {
    packet.data.len() + std::mem::size_of::<RtpPacket>()
}

/// What one [`DelayBuffer::push`] shed to stay within the bound.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Shed {
    /// Packets dropped from the front.
    pub packets: u64,
    /// Their payload bytes.
    pub bytes: u64,
    /// The first shed after [`OVERFLOW_EPISODE_QUIET_US`] without one.
    pub episode_began: bool,
}

#[allow(dead_code)]
impl DelayBuffer {
    /// Create a delay buffer for `delay_ms`, bounded by
    /// [`DELAY_BUFFER_MAX_BYTES`].
    pub fn new(delay_ms: u64) -> Self {
        Self::bounded(delay_ms, DELAY_BUFFER_MAX_BYTES)
    }

    fn bounded(delay_ms: u64, max_bytes: usize) -> Self {
        Self {
            delay_us: delay_ms.saturating_mul(1000),
            buffer: VecDeque::new(),
            max_bytes,
            queued_bytes: 0,
            overflow_dropped: 0,
            overflow_dropped_bytes: 0,
            last_shed_us: None,
        }
    }

    /// Enqueue a packet the output took at `now_us`
    /// ([`crate::util::time::now_us`]), evicting oldest-first until the
    /// byte bound is satisfied, and say what was shed.
    ///
    /// The delay counts from the packet's `recv_time_us` when that is on
    /// the same monotonic clock, which a stamp taken before `now_us` always
    /// is. The RTMP, WebRTC (WHIP / WHEP) and replay inputs stamp the Unix
    /// wall clock instead, a value decades past `now_us`, which would hold
    /// their packets for ever; theirs counts from `now_us`, so the earlier
    /// of the two is the one that counts.
    ///
    /// Eviction is from the front so the buffer keeps the newest content.
    /// A single packet larger than the whole bound is still admitted to an
    /// empty buffer — the alternative is dropping it forever, and a delay
    /// buffer that can never pass an oversized frame silently blanks the
    /// output.
    pub fn push(&mut self, packet: RtpPacket, now_us: u64) -> Shed {
        let from_us = packet.recv_time_us.min(now_us);
        let n = charge(&packet);
        let mut shed = Shed::default();
        while !self.buffer.is_empty() && self.queued_bytes + n > self.max_bytes {
            let Some(dropped) = self.buffer.pop_front() else { break };
            self.queued_bytes = self.queued_bytes.saturating_sub(charge(&dropped.packet));
            shed.packets += 1;
            shed.bytes += dropped.packet.data.len() as u64;
        }
        if shed.packets > 0 {
            shed.episode_began = self
                .last_shed_us
                .is_none_or(|last| from_us.saturating_sub(last) >= OVERFLOW_EPISODE_QUIET_US);
            self.last_shed_us = Some(from_us);
            self.overflow_dropped += shed.packets;
            self.overflow_dropped_bytes += shed.bytes;
        }
        self.queued_bytes += n;
        self.buffer.push_back(Held { from_us, packet });
        shed
    }

    /// [`Self::push`] for output `output_id`: every packet shed counts into
    /// its `packets_dropped`, and the first shed of an overflow episode
    /// raises a Warning `output_delay_overflow` (category `flow`,
    /// output-scoped). The episode lasts until
    /// [`OVERFLOW_EPISODE_QUIET_US`] of stream time passes with nothing
    /// shed, or the buffer is dropped: a single-leg SRT output builds a
    /// buffer for each connection, so each connection starts an episode of
    /// its own.
    pub fn push_for_output(
        &mut self,
        packet: RtpPacket,
        now_us: u64,
        stats: &OutputStatsAccumulator,
        events: &EventSender,
        output_id: &str,
    ) {
        let shed = self.push(packet, now_us);
        if shed.packets == 0 {
            return;
        }
        stats.packets_dropped.fetch_add(shed.packets, Ordering::Relaxed);
        if shed.episode_began {
            let delay_ms = self.delay_us / 1000;
            let held_ms = self.held_us() / 1000;
            let max_mib = self.max_bytes / (1024 * 1024);
            tracing::warn!(
                "Output '{output_id}': delay buffer full at {max_mib} MiB, holding {held_ms} ms \
                 of its {delay_ms} ms delay; dropping packets before they are due"
            );
            events.emit_output_with_details(
                EventSeverity::Warning,
                category::FLOW,
                format!(
                    "Output '{output_id}': at this bitrate the delay buffer's {max_mib} MiB holds \
                     {held_ms} ms of its {delay_ms} ms delay, so packets are dropped before they \
                     are due and the output sends nothing while the rate stays this high; \
                     shorten the delay"
                ),
                output_id,
                serde_json::json!({
                    "error_code": "output_delay_overflow",
                    "output_id": output_id,
                    "delay_ms": delay_ms,
                    "held_ms": held_ms,
                    "max_bytes": self.max_bytes,
                    "dropped_packets": shed.packets,
                }),
            );
        }
    }

    /// Stream time the buffer spans, oldest packet to newest.
    fn held_us(&self) -> u64 {
        match (self.buffer.front(), self.buffer.back()) {
            (Some(oldest), Some(newest)) => newest.from_us.saturating_sub(oldest.from_us),
            _ => 0,
        }
    }

    /// Bytes currently charged against the bound (payload and slots).
    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes
    }

    /// Total payload bytes shed by the bound.
    pub fn overflow_dropped_bytes(&self) -> u64 {
        self.overflow_dropped_bytes
    }

    /// Drain all packets whose release time has passed.
    ///
    /// Returns an iterator that yields packets where
    /// `from_us + delay_us <= now_us`.
    pub fn drain_ready(&mut self, now_us: u64) -> DrainReady<'_> {
        DrainReady {
            buffer: &mut self.buffer,
            queued_bytes: &mut self.queued_bytes,
            deadline_us: now_us,
            delay_us: self.delay_us,
        }
    }

    /// The release time of the front (oldest) packet, if any.
    ///
    /// Use this to set the `tokio::time::Sleep` deadline. Returns
    /// `from_us + delay_us` of the front packet.
    pub fn next_release_time(&self) -> Option<u64> {
        self.buffer.front().map(|h| h.from_us.saturating_add(self.delay_us))
    }

    /// Number of packets currently buffered. No `is_empty()` companion:
    /// nothing would call it, and an unused method is dead code.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    /// Total number of packets dropped due to overflow.
    pub fn overflow_dropped(&self) -> u64 {
        self.overflow_dropped
    }

    /// Update the delay dynamically (e.g., when frame rate changes in
    /// `TargetFrames` mode). Takes effect for all future `drain_ready` and
    /// `next_release_time` calls. Already-buffered packets adjust to the
    /// new delay automatically since their release time is computed on
    /// the fly from `from_us + delay_us`.
    pub fn set_delay_us(&mut self, delay_us: u64) {
        self.delay_us = delay_us;
    }

    /// Current delay in microseconds.
    pub fn delay_us(&self) -> u64 {
        self.delay_us
    }

    /// Flush all buffered packets (e.g., on SRT reconnect).
    pub fn clear(&mut self) {
        self.buffer.clear();
        self.queued_bytes = 0;
    }
}

/// Iterator returned by [`DelayBuffer::drain_ready`].
///
/// Pops packets from the front of the buffer while their release
/// time has passed. Stops at the first packet that isn't ready yet
/// (the queue is sorted by `from_us`).
pub struct DrainReady<'a> {
    buffer: &'a mut VecDeque<Held>,
    /// Released as each packet leaves, so the byte ceiling tracks the
    /// buffer's real occupancy rather than ratcheting up to it and staying
    /// there.
    queued_bytes: &'a mut usize,
    deadline_us: u64,
    delay_us: u64,
}

impl<'a> Iterator for DrainReady<'a> {
    type Item = RtpPacket;

    fn next(&mut self) -> Option<RtpPacket> {
        let front = self.buffer.front()?;
        if front.from_us.saturating_add(self.delay_us) <= self.deadline_us {
            let held = self.buffer.pop_front()?;
            *self.queued_bytes = self.queued_bytes.saturating_sub(charge(&held.packet));
            Some(held.packet)
        } else {
            None
        }
    }
}

/// Resolve an [`OutputDelay`] config into a ready-to-use [`DelayBuffer`],
/// handling the async frame-rate wait for `TargetFrames` mode.
///
/// Returns `None` when no delay is needed (e.g., `Fixed { ms: 0 }` or
/// `TargetFrames` without a detected frame rate and no fallback).
///
/// For `TargetFrames`: waits up to 5 seconds for the frame rate to be
/// detected via the `frame_rate_rx` watch channel. If detected, computes
/// `target_ms = frames * 1000 / fps`. If not detected, falls back to
/// `fallback_ms`. The delay is worked out once for each buffer: the
/// `frame_rate_rx` handed back beside it is held by the output loops and
/// read by none of them. A single-leg SRT output resolves a buffer for each
/// connection, so its `TargetFrames` delay follows the frame rate seen when
/// each peer connects.
pub async fn resolve_output_delay(
    delay: &crate::config::models::OutputDelay,
    output_id: &str,
    frame_rate_rx: Option<tokio::sync::watch::Receiver<Option<f64>>>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Option<(DelayBuffer, Option<tokio::sync::watch::Receiver<Option<f64>>>)> {
    use crate::config::models::OutputDelay;

    match delay {
        OutputDelay::Fixed { ms } => {
            if *ms == 0 {
                return None;
            }
            tracing::info!(
                "Output '{}': fixed output delay enabled, {} ms",
                output_id, ms
            );
            let buf = DelayBuffer::new(*ms);
            Some((buf, None))
        }
        OutputDelay::TargetMs { ms } => {
            tracing::info!(
                "Output '{}': target end-to-end latency enabled, {} ms",
                output_id, ms
            );
            let buf = DelayBuffer::new(*ms);
            Some((buf, None))
        }
        OutputDelay::TargetFrames { frames, fallback_ms } => {
            // Try to get the frame rate from media analysis within 5 seconds.
            let mut resolved_ms: Option<u64> = None;

            if let Some(mut rx) = frame_rate_rx.clone() {
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    let fps = *rx.borrow_and_update();
                    if let Some(fps) = fps
                        && fps > 0.0 {
                            let ms = (*frames * 1000.0 / fps).round() as u64;
                            tracing::info!(
                                "Output '{}': target latency {} frames at {:.2} fps = {} ms",
                                output_id, frames, fps, ms
                            );
                            resolved_ms = Some(ms.clamp(1, 10000));
                            break;
                        }
                    // Wait for a change or timeout
                    tokio::select! {
                        _ = cancel.cancelled() => return None,
                        _ = tokio::time::sleep_until(deadline) => {
                            tracing::warn!(
                                "Output '{}': frame rate not detected within 5s for TargetFrames delay",
                                output_id
                            );
                            break;
                        }
                        result = rx.changed() => {
                            if result.is_err() {
                                // Sender dropped (flow shutting down)
                                break;
                            }
                            // Loop back to check the new value
                        }
                    }
                }
            }

            // Fall back to fallback_ms if frame rate wasn't detected
            if resolved_ms.is_none()
                && let Some(fb) = fallback_ms
                    && *fb > 0 {
                        tracing::info!(
                            "Output '{}': using fallback delay {} ms (frame rate not detected)",
                            output_id, fb
                        );
                        resolved_ms = Some(*fb);
                    }

            match resolved_ms {
                Some(ms) if ms > 0 => {
                    let buf = DelayBuffer::new(ms);
                    Some((buf, frame_rate_rx))
                }
                _ => {
                    tracing::warn!(
                        "Output '{}': TargetFrames delay disabled (no frame rate, no fallback)",
                        output_id
                    );
                    None
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn make_packet(recv_time_us: u64, seq: u16) -> RtpPacket {
        RtpPacket {
            data: Bytes::from_static(&[0x47, 0x00, 0x00, 0x10]),
            sequence_number: seq,
            rtp_timestamp: 0,
            recv_time_us,
            is_raw_ts: true,
            upstream_seq: None,
            upstream_leg_id: None,
            sender_timestamp_us: None,
        }
    }

    #[test]
    fn drain_releases_after_delay() {
        let mut buf = DelayBuffer::new(100); // 100ms = 100_000us

        buf.push(make_packet(1_000_000, 1), 1_000_000); // recv at 1.0s
        buf.push(make_packet(1_050_000, 2), 1_050_000); // recv at 1.05s
        buf.push(make_packet(1_150_000, 3), 1_150_000); // recv at 1.15s

        // At 1.1s: only packet 1 should be ready (1.0 + 0.1 = 1.1)
        let ready: Vec<_> = buf.drain_ready(1_100_000).collect();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].sequence_number, 1);

        // At 1.15s: packet 2 ready (1.05 + 0.1 = 1.15)
        let ready: Vec<_> = buf.drain_ready(1_150_000).collect();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].sequence_number, 2);

        // At 1.3s: packet 3 ready (1.15 + 0.1 = 1.25)
        let ready: Vec<_> = buf.drain_ready(1_300_000).collect();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].sequence_number, 3);

        assert_eq!(buf.len(), 0);
    }

    #[test]
    fn drain_empty_buffer() {
        let mut buf = DelayBuffer::new(100);
        let ready: Vec<_> = buf.drain_ready(1_000_000).collect();
        assert!(ready.is_empty());
    }

    #[test]
    fn drain_nothing_ready() {
        let mut buf = DelayBuffer::new(1000); // 1 second delay
        buf.push(make_packet(1_000_000, 1), 1_000_000);

        // At 1.5s: not ready yet (1.0 + 1.0 = 2.0)
        let ready: Vec<_> = buf.drain_ready(1_500_000).collect();
        assert!(ready.is_empty());
        assert_eq!(buf.len(), 1);
    }

    #[test]
    fn drain_multiple_at_once() {
        let mut buf = DelayBuffer::new(100);

        buf.push(make_packet(1_000_000, 1), 1_000_000);
        buf.push(make_packet(1_010_000, 2), 1_010_000);
        buf.push(make_packet(1_020_000, 3), 1_020_000);

        // All three ready at 1.2s
        let ready: Vec<_> = buf.drain_ready(1_200_000).collect();
        assert_eq!(ready.len(), 3);
        assert_eq!(ready[0].sequence_number, 1);
        assert_eq!(ready[1].sequence_number, 2);
        assert_eq!(ready[2].sequence_number, 3);
    }

    #[test]
    fn overflow_drops_oldest() {
        let per_packet = charge(&make_packet(0, 0));
        let mut buf = DelayBuffer::bounded(100, 3 * per_packet);

        assert_eq!(buf.push(make_packet(1_000_000, 1), 1_000_000), Shed::default());
        buf.push(make_packet(1_010_000, 2), 1_010_000);
        buf.push(make_packet(1_020_000, 3), 1_020_000);
        assert_eq!(buf.overflow_dropped(), 0);

        // Pushing a 4th drops the oldest
        let shed = buf.push(make_packet(1_030_000, 4), 1_030_000);
        assert_eq!(shed, Shed { packets: 1, bytes: 4, episode_began: true });
        assert_eq!(buf.overflow_dropped(), 1);
        assert_eq!(buf.len(), 3);

        // Verify packet 1 was dropped
        let ready: Vec<_> = buf.drain_ready(2_000_000).collect();
        assert_eq!(ready.len(), 3);
        assert_eq!(ready[0].sequence_number, 2);
    }

    #[test]
    fn clear_empties_buffer() {
        let mut buf = DelayBuffer::new(100);
        buf.push(make_packet(1_000_000, 1), 1_000_000);
        buf.push(make_packet(1_010_000, 2), 1_010_000);
        assert_eq!(buf.len(), 2);

        buf.clear();
        assert_eq!(buf.len(), 0);
        assert!(buf.next_release_time().is_none());
    }

    #[test]
    fn next_release_time_correct() {
        let mut buf = DelayBuffer::new(200); // 200ms

        assert!(buf.next_release_time().is_none());

        buf.push(make_packet(1_000_000, 1), 1_000_000);
        assert_eq!(buf.next_release_time(), Some(1_200_000));

        buf.push(make_packet(1_100_000, 2), 1_100_000);
        // Still returns the front packet's release time
        assert_eq!(buf.next_release_time(), Some(1_200_000));
    }

    /// The RTMP, WebRTC and replay inputs stamp `recv_time_us` on the Unix
    /// wall clock, decades past the monotonic `now_us` the outputs drain
    /// on. Counted from that stamp their packets were held for ever, and a
    /// delayed output on such a flow sent nothing; they now leave `delay`
    /// after the output took them.
    #[test]
    fn a_wall_clock_stamp_is_held_from_when_the_output_took_it() {
        let wall_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros() as u64;
        let taken_us = 5_000_000; // five seconds after the node started
        let mut buf = DelayBuffer::new(2_000);
        buf.push(make_packet(wall_us, 1), taken_us);
        buf.push(make_packet(wall_us + 20_000, 2), taken_us + 20_000);
        assert_eq!(buf.next_release_time(), Some(taken_us + 2_000_000));
        assert_eq!(buf.drain_ready(taken_us + 1_999_999).count(), 0);
        let first: Vec<_> = buf.drain_ready(taken_us + 2_000_000).collect();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].recv_time_us, wall_us, "the packet keeps its own stamp");
        assert_eq!(buf.drain_ready(taken_us + 2_020_000).count(), 1);
    }

    /// A stamp on the monotonic clock is the input's receive time, so the
    /// delay counts from it, not from the output's later take.
    #[test]
    fn a_monotonic_stamp_counts_from_the_input_not_the_take() {
        let mut buf = DelayBuffer::new(100);
        buf.push(make_packet(1_000_000, 1), 1_030_000);
        assert_eq!(buf.next_release_time(), Some(1_100_000));
        assert_eq!(buf.drain_ready(1_100_000).count(), 1);
    }

    fn make_sized_packet(recv_time_us: u64, seq: u16, bytes: usize) -> RtpPacket {
        RtpPacket {
            data: Bytes::from(vec![0u8; bytes]),
            sequence_number: seq,
            rtp_timestamp: 0,
            recv_time_us,
            is_raw_ts: true,
            upstream_seq: None,
            upstream_leg_id: None,
            sender_timestamp_us: None,
        }
    }

    /// A packet's slot as well as its payload counts against the bound.
    const SLOT: usize = std::mem::size_of::<RtpPacket>();

    /// edge#235: a 10 s delay on 40 Mbit/s of 1316-byte datagrams (3 800 a
    /// second) holds 38 000 of them, about 53 MB. The packet-count bound
    /// held 24 000 and dropped the oldest — the ones due next — so no
    /// packet was ever released.
    #[test]
    fn a_ten_second_delay_holds_forty_megabits_a_second() {
        let mut buf = DelayBuffer::new(10_000);
        let gap_us = 1_000_000 / 3_800;
        let mut released = 0u32;
        for i in 0..60_000u32 {
            let t = u64::from(i) * gap_us;
            assert_eq!(buf.push(make_sized_packet(t, i as u16, 1316), t), Shed::default(), "packet {i}");
            for p in buf.drain_ready(t) {
                assert_eq!(p.recv_time_us, u64::from(released) * gap_us, "in order, none missing");
                assert!(t < p.recv_time_us + 10_000_000 + gap_us, "released when due");
                released += 1;
            }
        }
        assert!(released > 20_000, "released {released}");
        assert_eq!(buf.overflow_dropped(), 0);
        assert!(buf.queued_bytes() <= DELAY_BUFFER_MAX_BYTES);
    }

    #[test]
    fn whole_access_unit_packets_are_bounded_by_bytes() {
        // 1000 access units of 130 KB is ~133 MB; the bound holds 64 MiB.
        let mut buf = DelayBuffer::new(2000);
        let au = 130 * 1024;
        for i in 0..1000 {
            buf.push(make_sized_packet(i as u64 * 1000, i as u16, au), i as u64 * 1000);
        }
        assert!(buf.queued_bytes() <= DELAY_BUFFER_MAX_BYTES);
        assert_eq!(buf.len(), DELAY_BUFFER_MAX_BYTES / (au + SLOT));
        assert_eq!(buf.overflow_dropped(), 1000 - buf.len() as u64);
        assert_eq!(buf.overflow_dropped_bytes(), buf.overflow_dropped() * au as u64);
    }

    #[test]
    fn draining_releases_the_byte_count() {
        let mut buf = DelayBuffer::new(0);
        for i in 0..10u32 {
            buf.push(make_sized_packet(i as u64, i as u16, 4096), i as u64);
        }
        assert_eq!(buf.queued_bytes(), 10 * (4096 + SLOT));
        let drained: Vec<_> = buf.drain_ready(u64::MAX).collect();
        assert_eq!(drained.len(), 10);
        assert_eq!(buf.queued_bytes(), 0, "a full drain must zero the byte count");
        // ...and the buffer is reusable rather than wedged at its ceiling.
        buf.push(make_sized_packet(0, 0, 4096), 0);
        assert_eq!(buf.queued_bytes(), 4096 + SLOT);
    }

    #[test]
    fn clear_zeroes_the_byte_count() {
        let mut buf = DelayBuffer::new(1000);
        for i in 0..10u32 {
            buf.push(make_sized_packet(i as u64, i as u16, 4096), i as u64);
        }
        buf.clear();
        assert_eq!(buf.queued_bytes(), 0);
        assert_eq!(buf.len(), 0);
    }

    #[test]
    fn a_packet_larger_than_the_whole_ceiling_is_admitted_to_an_empty_buffer() {
        // Same liveness rule as the SRT egress queue: rejecting it outright
        // would blank the output for that frame forever rather than shed it.
        let mut buf = DelayBuffer::new(1000);
        buf.push(make_sized_packet(0, 0, DELAY_BUFFER_MAX_BYTES + 1), 0);
        assert_eq!(buf.len(), 1);
        assert!(buf.queued_bytes() > DELAY_BUFFER_MAX_BYTES);
        // The next push evicts it rather than growing without bound.
        buf.push(make_sized_packet(1, 1, 1316), 1);
        assert_eq!(buf.len(), 1);
        assert_eq!(buf.queued_bytes(), 1316 + SLOT);
    }

    /// A delay past what microseconds hold in a u64 saturates rather than
    /// overflowing: nothing is released.
    #[test]
    fn a_delay_past_the_clock_range_saturates() {
        let mut buf = DelayBuffer::new(u64::MAX / 10);
        buf.push(make_packet(1_000_000, 1), 1_000_000);
        assert_eq!(buf.next_release_time(), Some(u64::MAX));
        assert_eq!(buf.drain_ready(u64::MAX - 1).count(), 0);
    }

    /// Sheds count into `packets_dropped`; one Warning per episode, a new
    /// episode after 60 s of stream time with nothing shed.
    #[test]
    fn an_output_counts_what_is_shed_and_is_warned_once_an_episode() {
        let (events, mut rx) = crate::manager::events::event_channel();
        let stats = OutputStatsAccumulator::new("o1".into(), "o1".into(), "udp".into());
        let per_packet = charge(&make_sized_packet(0, 0, 1316));
        let mut buf = DelayBuffer::bounded(5_000, 10 * per_packet);
        let push = |buf: &mut DelayBuffer, t: u64| {
            buf.push_for_output(make_sized_packet(t, 0, 1316), t, &stats, &events, "o1");
        };
        for i in 0..30u64 {
            push(&mut buf, i * 1_000);
        }
        assert_eq!(stats.packets_dropped.load(Ordering::Relaxed), 20);
        let event = rx.try_recv().expect("a Warning");
        assert_eq!(event.severity, EventSeverity::Warning);
        assert_eq!(event.category, category::FLOW);
        assert_eq!(event.output_id.as_deref(), Some("o1"));
        assert_eq!(
            event.message,
            "Output 'o1': at this bitrate the delay buffer's 0 MiB holds 9 ms of its 5000 ms \
             delay, so packets are dropped before they are due and the output sends nothing \
             while the rate stays this high; shorten the delay"
        );
        let details = event.details.expect("details");
        assert_eq!(details["error_code"], "output_delay_overflow");
        assert_eq!(details["delay_ms"], 5_000);
        assert_eq!(details["held_ms"], 9);
        assert_eq!(details["max_bytes"], 10 * per_packet);
        assert!(rx.try_recv().is_err(), "one Warning for the episode");

        // Shedding again within 60 s of the last shed is the same episode.
        push(&mut buf, 59_000_000);
        assert!(rx.try_recv().is_err());
        assert_eq!(buf.drain_ready(u64::MAX).count(), 10);
        // The eleventh sheds at 100.00001 s, 41 s after the last shed.
        for i in 0..11u64 {
            push(&mut buf, 100_000_000 + i);
        }
        assert!(rx.try_recv().is_err(), "the same episode");
        // 60 s with nothing shed: the next shed is a new episode.
        assert_eq!(buf.drain_ready(u64::MAX).count(), 10);
        for i in 0..11u64 {
            push(&mut buf, 160_000_010 + i);
        }
        assert_eq!(rx.try_recv().expect("a second Warning").details.unwrap()["error_code"], "output_delay_overflow");
        assert_eq!(stats.packets_dropped.load(Ordering::Relaxed), 23);
    }
}
