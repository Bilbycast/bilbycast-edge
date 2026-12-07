// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! RTSP input — pulls H.264/AAC from RTSP sources (IP cameras, media servers).
//!
//! Uses the `retina` pure-Rust RTSP client for signaling and RTP reception.
//! Received H.264 NALUs and AAC frames are muxed into MPEG-TS and published
//! to the flow's broadcast channel, identical to other input types.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures_util::StreamExt;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::models::{RtspInputConfig, RtspTransport};
use crate::manager::events::{Event, EventSender, EventSeverity, category};
use crate::stats::collector::FlowStatsAccumulator;

use super::input_post_process::{InputPostProcess, InputPostProcessConfig};
use super::input_transcode::InputTranscoder;
use super::packet::RtpPacket;
use super::rtmp::ts_mux::TsMuxer;

/// Spawn an RTSP input task.
///
/// Connects to the RTSP source, receives H.264 video (and optionally AAC audio),
/// muxes into MPEG-TS, and publishes `RtpPacket` to the broadcast channel.
/// Automatically reconnects on connection loss with configurable delay.
pub fn spawn_rtsp_input(
    config: RtspInputConfig,
    broadcast_tx: broadcast::Sender<RtpPacket>,
    stats: Arc<FlowStatsAccumulator>,
    cancel: CancellationToken,
    event_sender: EventSender,
    flow_id: String,
    input_id: String,
    force_idr: Arc<std::sync::atomic::AtomicBool>,
    av_sync_pacer: Option<Arc<crate::engine::av_sync_mux::AvSyncPacer>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        tracing::info!("RTSP input started, connecting to {}", shown_url(&config.rtsp_url));
        let mut transcoder = match InputTranscoder::new(
            config.audio_encode.as_ref(),
            config.transcode.as_ref(),
            config.video_encode.as_ref(),
            Some(force_idr.clone()),
        ) {
            Ok(t) => {
                if let Some(ref t) = t {
                    tracing::info!("RTSP input: ingress transcode active — {}", t.describe());
                }
                t
            }
            Err(e) => {
                tracing::error!("RTSP input: transcode setup failed, passthrough: {e}");
                None
            }
        };
        super::input_transcode::register_ingress_stats(
            stats.as_ref(),
            &input_id,
            transcoder.as_mut(),
            config.audio_encode.as_ref(),
            config.video_encode.as_ref(),
            &event_sender,
        );
        // Synthetic-TS input — pid_overrides handled by TsMuxer.
        let passthrough_clock = config.passthrough_clock.unwrap_or(false);
        let av_skew_for_post = stats.as_ref().av_skew_reporter_for_input(&input_id);
        let mut post = InputPostProcess::from_config(&InputPostProcessConfig {
            program_number: config.program_number,
            pid_overrides: None,
            pid_map: config.pid_map.as_ref(),
            passthrough_clock,
            av_sync_pacer: av_sync_pacer.as_ref(),
            av_skew: Some(&av_skew_for_post),
        });
        // The muxer-mode rewriter's input-scoped Warnings
        // (`clock_rewrite_no_pcr` when the PCR_PID carries no PCR).
        if let Some(p) = post.as_mut() {
            p.set_event_sender(&event_sender, &input_id);
        }
        if let Some(ref _p) = post {
            tracing::info!(
                "RTSP input: ingress post-process active (passthrough_clock={passthrough_clock})"
            );
        }
        // Per-input ingress publisher (fixed-delay + de-jitter modes).
        let publisher = crate::engine::ingress_publisher::IngressPublisher::new(
            // RTSP (retina, RTP/TCP) is a locally-synthesised TS clock — no
            // media-rate ingress de-jitter.
            crate::engine::ingress_publisher::IngressBuffering {
                delay_ms: config.ingress_delay_ms,
                ..Default::default()
            },
            broadcast_tx,
            &input_id,
            cancel.clone(),
            stats.clone(),
        );
        rtsp_input_loop(config, publisher, stats, cancel, event_sender, flow_id, input_id, &mut transcoder, &mut post).await;
    })
}

async fn rtsp_input_loop(
    config: RtspInputConfig,
    publisher: crate::engine::ingress_publisher::IngressPublisher,
    stats: Arc<FlowStatsAccumulator>,
    cancel: CancellationToken,
    event_sender: EventSender,
    flow_id: String,
    input_id: String,
    transcoder: &mut Option<InputTranscoder>,
    post: &mut Option<InputPostProcess>,
) {
    // A URL that can never be played — `rtsps://`, or one url::Url cannot
    // read — fails the input once, rather than every
    // `reconnect_delay_secs` for good. The edits that name an input refuse
    // such a URL; a whole config keeps it with a Warning
    // (`repair_rtsp_inputs`), so a node holding one still starts. A config
    // change respawns the input, which judges it afresh.
    if let Some(problem) = RtspUrlProblem::of(&config.rtsp_url) {
        let message = format!(
            "RTSP input '{input_id}' cannot connect: {}. It is not retried until its \
             configuration changes",
            problem.describe()
        );
        tracing::error!("{message}");
        event_sender.send(Event {
            severity: EventSeverity::Critical,
            category: category::RTSP.to_string(),
            message,
            details: Some(serde_json::json!({
                "error_code": problem.error_code(),
                "url": shown_url(&config.rtsp_url),
            })),
            flow_id: Some(flow_id),
            input_id: Some(input_id),
            output_id: None,
        });
        return;
    }
    // A password url::Url may not read as written is played as read, and
    // said once per start: the same text can be a port ahead of an `@` in a
    // path or query, which plays as meant, so no edit refuses it.
    if userinfo_may_be_misread(&config.rtsp_url) {
        let message = format!(
            "RTSP input '{input_id}': rtsp_url has a ':' before its last '@' that the URL parser \
             does not read as a username and password, so the input takes no credentials from it and \
             connects to the host and port the parser reads. If that text holds a password, \
             {ENCODE_USERINFO}"
        );
        tracing::warn!("{message}");
        event_sender.send(Event {
            severity: EventSeverity::Warning,
            category: category::RTSP.to_string(),
            message,
            details: Some(serde_json::json!({
                "error_code": "rtsp_userinfo_misread",
                "url": shown_url(&config.rtsp_url),
            })),
            flow_id: Some(flow_id.clone()),
            input_id: Some(input_id.clone()),
            output_id: None,
        });
    }
    let reconnect_delay = std::time::Duration::from_secs(config.reconnect_delay_secs);
    // The `rtsp` events the sessions raise as they start, deliver and end.
    let mut link = LinkEvents {
        events: &event_sender,
        flow_id: &flow_id,
        input_id: &input_id,
        // The URL as configured, cut by [`shown_url`] — not the session's
        // url::Url, which may have read a misplaced password into the
        // path, query or fragment.
        shown: shown_url(&config.rtsp_url),
        transport: config.transport.clone(),
        reconnect_delay_secs: config.reconnect_delay_secs,
        disconnect_pending: false,
        silent_since: None,
    };
    // The continuity counters the last session left each PID on: the next
    // session's muxer continues them (see [`session_muxer`]).
    let mut carried_cc = None;

    loop {
        match run_rtsp_session(&config, &publisher, &stats, &cancel, &mut link, &mut carried_cc, transcoder, post).await {
            Ok(()) => {
                tracing::info!("RTSP input stopped (cancelled)");
                break;
            }
            Err(e) => {
                let no_media = e.downcast_ref::<NoMedia>().copied();
                // An error may quote the URL it was given: it is shown
                // without what [`shown_url`] hides, as the URL is.
                let e = scrub(&e.to_string(), &config.rtsp_url);
                tracing::warn!(
                    "RTSP connection lost: {}. Reconnecting in {}s...",
                    e,
                    config.reconnect_delay_secs
                );
                link.lost(&e, no_media);
                tokio::select! {
                    _ = cancel.cancelled() => {
                        tracing::info!("RTSP input stopped during reconnect wait");
                        break;
                    }
                    _ = tokio::time::sleep(reconnect_delay) => continue,
                }
            }
        }
    }
}

/// The `rtsp` events an input's sessions raise as they start, deliver and
/// end.
///
/// A session that plays raises Info `RTSP connected`, and its loss one
/// Warning `RTSP input disconnected`; attempts that never play raise
/// nothing, so a camera that stays unreachable is reported once. A session
/// the receive watchdog ends — no video or audio frame within
/// `timeout_secs` ([`NoMedia`]) — opens a *no-media episode* instead: one
/// Warning `rtsp_no_media` stands for its loss, and the sessions after it
/// start and end unreported until one delivers a frame, which raises Info
/// `rtsp_media_restored` in place of its `RTSP connected`. A camera that
/// answers PLAY and sends nothing the client keeps (RTP of a payload type
/// its SDP does not name, which retina drops) plays again every
/// `timeout_secs` + `reconnect_delay_secs`; reported like any lost
/// session, it raised the Info + Warning pair at that pace for good.
struct LinkEvents<'a> {
    events: &'a EventSender,
    flow_id: &'a str,
    input_id: &'a str,
    /// `rtsp_url` as [`shown_url`] shows it.
    shown: String,
    transport: RtspTransport,
    reconnect_delay_secs: u64,
    /// `RTSP connected` (or `rtsp_media_restored`) was raised and the
    /// session's loss not yet.
    disconnect_pending: bool,
    /// While a no-media episode is open: when its silence began — the last
    /// frame of the session that went silent, or its PLAY.
    silent_since: Option<tokio::time::Instant>,
}

impl LinkEvents<'_> {
    /// A session answered PLAY.
    fn playing(&mut self) {
        if self.silent_since.is_some() {
            return;
        }
        self.events.emit_flow_with_details(
            EventSeverity::Info, category::RTSP,
            format!("RTSP connected to {}", self.shown), self.flow_id,
            serde_json::json!({
                "url": self.shown,
            }),
        );
        self.disconnect_pending = true;
    }

    /// A session's first video or audio frame.
    fn first_frame(&mut self) {
        let Some(since) = self.silent_since.take() else {
            return;
        };
        let silent_secs = since.elapsed().as_secs();
        let message = format!(
            "RTSP input '{}': media from {} resumed after {silent_secs}s without video or audio",
            self.input_id, self.shown
        );
        tracing::info!("{message}");
        self.send(EventSeverity::Info, message, serde_json::json!({
            "error_code": "rtsp_media_restored",
            "url": self.shown,
            "silent_secs": silent_secs,
        }));
        self.disconnect_pending = true;
    }

    /// A session ended with `error` (scrubbed); `no_media` when the receive
    /// watchdog ended it.
    fn lost(&mut self, error: &str, no_media: Option<NoMedia>) {
        if let Some(no_media) = no_media {
            if self.silent_since.is_none() {
                let what = if no_media.had_media {
                    format!("no video or audio frame from {} for timeout_secs ({}s)", self.shown, no_media.timeout_secs)
                } else {
                    format!(
                        "{} answered PLAY but sent no video or audio frame within timeout_secs ({}s)",
                        self.shown, no_media.timeout_secs
                    )
                };
                self.send(
                    EventSeverity::Warning,
                    format!(
                        "RTSP input '{}': {what}. Reconnecting in {}s; further attempts are not \
                         reported until a frame arrives",
                        self.input_id, self.reconnect_delay_secs
                    ),
                    serde_json::json!({
                        "error_code": "rtsp_no_media",
                        "url": self.shown,
                        "transport": self.transport,
                        "timeout_secs": no_media.timeout_secs,
                        "reconnect_delay_secs": self.reconnect_delay_secs,
                        "media_received": no_media.had_media,
                    }),
                );
                self.silent_since = Some(no_media.since);
            }
            self.disconnect_pending = false;
        } else if self.disconnect_pending {
            // Once per connection cycle, not on every retry.
            self.events.emit_flow_with_details(
                EventSeverity::Warning, category::RTSP,
                format!("RTSP input disconnected: {error}. Reconnecting in {}s", self.reconnect_delay_secs),
                self.flow_id,
                serde_json::json!({
                    "url": self.shown,
                    "reconnect_delay_secs": self.reconnect_delay_secs,
                    "error": error,
                }),
            );
            self.disconnect_pending = false;
        }
    }

    /// A flow- and input-scoped `rtsp` event.
    fn send(&self, severity: EventSeverity, message: String, details: serde_json::Value) {
        self.events.send(Event {
            severity,
            category: category::RTSP.to_string(),
            message,
            details: Some(details),
            flow_id: Some(self.flow_id.to_string()),
            input_id: Some(self.input_id.to_string()),
            output_id: None,
        });
    }
}

/// A session the receive watchdog ended: no video or audio frame within
/// `timeout_secs` of its PLAY, or of its last frame ([`run_rtsp_session`]).
#[derive(Debug, Clone, Copy)]
struct NoMedia {
    timeout_secs: u64,
    /// The session's last frame, or its PLAY when it sent none.
    since: tokio::time::Instant,
    /// Whether the session delivered a frame before it went silent.
    had_media: bool,
}

impl std::fmt::Display for NoMedia {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.had_media {
            write!(f, "no video or audio frame for timeout_secs ({}s)", self.timeout_secs)
        } else {
            write!(f, "no video or audio frame within timeout_secs ({}s) of PLAY", self.timeout_secs)
        }
    }
}

impl std::error::Error for NoMedia {}

async fn run_rtsp_session(
    config: &RtspInputConfig,
    publisher: &crate::engine::ingress_publisher::IngressPublisher,
    stats: &Arc<FlowStatsAccumulator>,
    cancel: &CancellationToken,
    link: &mut LinkEvents<'_>,
    carried_cc: &mut Option<(u8, u8, u8, u8)>,
    transcoder: &mut Option<InputTranscoder>,
    post: &mut Option<InputPostProcess>,
) -> anyhow::Result<()> {
    use retina::codec::CodecItem;

    let (url, creds) = session_target(config)?;
    // Connect, DESCRIBE, SETUP and PLAY within `timeout_secs`: retina bounds
    // none of them, so a server that accepts the connection and never
    // answers held the input in DESCRIBE for good, with no retry.
    let mut step = "the connection or DESCRIBE";
    let budget = std::time::Duration::from_secs(config.timeout_secs);
    let opened = tokio::select! {
        _ = cancel.cancelled() => return Ok(()),
        opened = tokio::time::timeout(budget, open_session(config, url, creds, &mut step)) => opened,
    };
    let Ok(opened) = opened else {
        anyhow::bail!("no answer to {step} within timeout_secs ({}s)", config.timeout_secs);
    };
    let (mut demuxed, layout) = opened?;

    tracing::info!("RTSP: connected and playing from {}", link.shown);
    link.playing();

    let mut ts_muxer = session_muxer(config, layout, *carried_cc);
    let mut seq_num: u16 = 0;

    // The receive watchdog: no video or audio frame within `timeout_secs`
    // of PLAY, or of the last one, ends the session into the normal retry
    // ([`NoMedia`]). retina reports a server that stops answering its
    // keepalives, but not one that answers them and sends no media — or
    // only RTP it drops, of a payload type the SDP does not name — and
    // such a session sat connected and silent for good. Only a frame feeds
    // it: an RTCP sender report proves the server alive, not the media.
    // The timer is re-armed when it fires, from the last frame, rather
    // than reset on every frame.
    let mut last_frame = tokio::time::Instant::now();
    let mut had_media = false;
    let watchdog = tokio::time::sleep_until(last_frame + budget);
    tokio::pin!(watchdog);

    // Receive loop
    let ended: anyhow::Result<()> = loop {
        let item = match next_or_due(cancel, &mut demuxed, watchdog.as_mut()).await {
            Next::Cancelled => break Ok(()),
            Next::Item(Some(Ok(item))) => item,
            Next::Item(Some(Err(e))) => break Err(e.into()),
            Next::Item(None) => break Err(anyhow::anyhow!("RTSP stream ended")),
            Next::Due => {
                let due = last_frame + budget;
                if due > tokio::time::Instant::now() {
                    watchdog.as_mut().reset(due);
                    continue;
                }
                break Err(NoMedia { timeout_secs: config.timeout_secs, since: last_frame, had_media }.into());
            }
        };
        if matches!(item, CodecItem::VideoFrame(_) | CodecItem::AudioFrame(_)) {
            last_frame = tokio::time::Instant::now();
            if !had_media {
                had_media = true;
                link.first_frame();
            }
        }

        match item {
            CodecItem::VideoFrame(frame) => {
                let is_keyframe = frame.is_random_access_point();
                let pts_90khz = rtsp_pts_90k(frame.timestamp().elapsed(), frame.timestamp().clock_rate().get());
                let data = frame.into_data();

                // FrameFormat::SIMPLE gives Annex B — TsMuxer expects this
                let ts_chunks = ts_muxer.mux_video(&data, pts_90khz, pts_90khz, is_keyframe);

                // Bundle all TS packets from this frame into a single RtpPacket
                // to reduce broadcast channel pressure (individual 188-byte packets
                // cause media analyzer lag and missed PAT/PMT detection)
                if !ts_chunks.is_empty() {
                    let total_len: usize = ts_chunks.iter().map(|c| c.len()).sum();
                    let mut combined = bytes::BytesMut::with_capacity(total_len);
                    for chunk in &ts_chunks {
                        combined.extend_from_slice(chunk);
                    }
                    let pkt = RtpPacket {
                        data: combined.freeze(),
                        sequence_number: seq_num,
                        rtp_timestamp: pts_90khz as u32,
                        recv_time_us: crate::util::time::now_us(),
                        is_raw_ts: true,
                        upstream_seq: None,
                        upstream_leg_id: None,
                        sender_timestamp_us: None,
                    };
                    seq_num = seq_num.wrapping_add(1);
                    stats.input_packets.fetch_add(1, Ordering::Relaxed);
                    stats.input_bytes.fetch_add(pkt.data.len() as u64, Ordering::Relaxed);
                    if !stats.bandwidth_blocked.load(Ordering::Relaxed) {
                        crate::engine::input_transcode::publish_input_packet_smoothed(transcoder, post, publisher, pkt);
                    } else {
                        stats.input_filtered.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            CodecItem::AudioFrame(frame) => {
                let pts_90khz = rtsp_pts_90k(frame.timestamp().elapsed(), frame.timestamp().clock_rate().get());
                let data = frame.data();

                // retina with `FrameFormat::SIMPLE` (set above) returns
                // each AAC access unit already wrapped in a 7-byte ADTS
                // header that bakes in the correct sample_rate_idx and
                // channel_cfg from the SDP. Use `mux_audio_pre_adts` to
                // wrap it directly in a PES — `mux_audio` would call
                // `build_adts_frame` and double-wrap the bytes, which
                // produces a stream that every downstream AAC decoder
                // rejects with "channel element X.X is not allocated"
                // (Bug #3, 2026-04-09 test report).
                let ts_chunks = ts_muxer.mux_audio_pre_adts(data, pts_90khz);

                if !ts_chunks.is_empty() {
                    let total_len: usize = ts_chunks.iter().map(|c| c.len()).sum();
                    let mut combined = bytes::BytesMut::with_capacity(total_len);
                    for chunk in &ts_chunks {
                        combined.extend_from_slice(chunk);
                    }
                    let pkt = RtpPacket {
                        data: combined.freeze(),
                        sequence_number: seq_num,
                        rtp_timestamp: pts_90khz as u32,
                        recv_time_us: crate::util::time::now_us(),
                        is_raw_ts: true,
                        upstream_seq: None,
                        upstream_leg_id: None,
                        sender_timestamp_us: None,
                    };
                    seq_num = seq_num.wrapping_add(1);
                    stats.input_packets.fetch_add(1, Ordering::Relaxed);
                    stats.input_bytes.fetch_add(pkt.data.len() as u64, Ordering::Relaxed);
                    if !stats.bandwidth_blocked.load(Ordering::Relaxed) {
                        crate::engine::input_transcode::publish_input_packet_smoothed(transcoder, post, publisher, pkt);
                    } else {
                        stats.input_filtered.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            _ => {} // RTCP (sender reports), MessageFrame: no media
        }
    };
    *carried_cc = Some(ts_muxer.current_cc());
    ended
}

/// What the receive loop of [`run_rtsp_session`] takes next.
enum Next<T> {
    Cancelled,
    /// The stream's next item, `None` when it ended.
    Item(Option<T>),
    /// The receive watchdog's deadline passed with no item ready.
    Due,
}

/// The receive loop's next step: cancelled, the stream's next item, or the
/// watchdog's deadline — in that order when more than one is ready
/// (`biased`). An item already received is taken before the watchdog is
/// judged, so it measures the camera's silence and not the loop's. An
/// iteration can outlast `timeout_secs` — the ingress transcode runs
/// inline (`block_in_place`), an encoder's open on the first IDR included
/// — and then the passed deadline and the frames queued behind it are
/// ready together: picked at random, the watchdog could be taken and end
/// a healthy session.
async fn next_or_due<S: futures_util::Stream + Unpin>(
    cancel: &CancellationToken,
    items: &mut S,
    watchdog: std::pin::Pin<&mut tokio::time::Sleep>,
) -> Next<S::Item> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Next::Cancelled,
        item = items.next() => Next::Item(item),
        () = watchdog => Next::Due,
    }
}

/// Connect, DESCRIBE, then SETUP and PLAY every H.264 / H.265 / AAC stream
/// the server describes. `step` names the request in flight (retina makes
/// the connection and DESCRIBE one call), so a caller that gives up on it
/// can say which one went unanswered.
async fn open_session(
    config: &RtspInputConfig,
    url: url::Url,
    creds: Option<retina::client::Credentials>,
    step: &mut &'static str,
) -> anyhow::Result<(retina::client::Demuxed, SessionLayout)> {
    use retina::client::{PlayOptions, SessionGroup, SetupOptions};
    use retina::codec::FrameFormat;

    let session_opts = retina::client::SessionOptions::default()
        .session_group(Arc::new(SessionGroup::default()))
        .creds(creds);
    let mut session = retina::client::Session::describe(url, session_opts).await?;

    // Select transport
    let transport = match config.transport {
        RtspTransport::Tcp => retina::client::Transport::Tcp(Default::default()),
        RtspTransport::Udp => retina::client::Transport::Udp(Default::default()),
    };

    // Discover streams and setup video/audio with Annex B framing
    let mut layout = SessionLayout::default();
    let mut streams_to_setup: Vec<(usize, &str)> = Vec::new();

    for i in 0..session.streams().len() {
        let stream = &session.streams()[i];
        let media = stream.media();
        let encoding = stream.encoding_name();

        if media == "video" && encoding.eq_ignore_ascii_case("h264") {
            streams_to_setup.push((i, "video"));
        } else if media == "video" && encoding.eq_ignore_ascii_case("h265") {
            streams_to_setup.push((i, "video"));
            layout.is_h265 = true;
        } else if media == "audio"
            && (encoding.eq_ignore_ascii_case("mpeg4-generic")
                || encoding.eq_ignore_ascii_case("aac"))
        {
            streams_to_setup.push((i, "audio"));
        }
    }

    *step = "SETUP";
    for (i, kind) in &streams_to_setup {
        let opts = SetupOptions::default()
            .transport(transport.clone())
            .frame_format(FrameFormat::SIMPLE);
        session.setup(*i, opts).await?;
        if *kind == "video" {
            layout.has_video = true;
        } else if *kind == "audio" {
            layout.has_audio = true;
        }
        tracing::info!("RTSP: setup {} stream {}", kind, i);
    }

    *step = "PLAY";
    let demuxed = session
        .play(PlayOptions::default())
        .await?
        .demuxed()?;
    Ok((demuxed, layout))
}

/// What a session set up, which lays out its TS.
#[derive(Clone, Copy, Debug, Default)]
struct SessionLayout {
    has_video: bool,
    has_audio: bool,
    is_h265: bool,
}

/// The muxer for one session, continuing the continuity counters the
/// previous session of this input left each PID on (`carried_cc`, from
/// [`TsMuxer::current_cc`]).
///
/// Every reconnect builds a fresh muxer, while what follows it — the
/// post-process chain, the flow and every output — carries on: started at
/// CC 0, each PID's first packet broke its sequence with no
/// `discontinuity_indicator`, which the flow's own TR 101 290 counted as a
/// `cc_errors` and a strict receiver reads, one reconnect in sixteen, as a
/// duplicate it drops (ISO/IEC 13818-1 §2.4.3.3). No packet of a PID is
/// lost across a reconnect — each frame is muxed whole — so the sequence
/// carries straight on, as the media player's does across a file splice
/// (`SpliceContinuity`). The new session's timestamps restart, which a
/// PCR's DI announces: the muxer-mode rewriter's on the step itself, or —
/// with `passthrough_clock` — the flow's source-discontinuity watch's, on
/// the PCR after it.
fn session_muxer(
    config: &RtspInputConfig,
    layout: SessionLayout,
    carried_cc: Option<(u8, u8, u8, u8)>,
) -> TsMuxer {
    let mut ts_muxer = TsMuxer::new();
    if let Some(po) = config.pid_overrides.as_ref()
        && let Some(entry) = po.get(&1) {
                ts_muxer.set_pids(entry.pmt_pid, entry.video_pid, entry.audio_pid, entry.pcr_pid);
            }
    ts_muxer.set_has_video(layout.has_video);
    ts_muxer.set_has_audio(layout.has_audio);
    if layout.is_h265 {
        ts_muxer.set_video_stream_type(super::rtmp::ts_mux::STREAM_TYPE_H265);
    }
    if let Some((pat, pmt, video, audio)) = carried_cc {
        ts_muxer.seed_cc(pat, pmt, video, audio);
    }
    ts_muxer
}

/// The URL a session connects to and the credentials it presents.
///
/// retina refuses a URL that carries credentials ("URL must not contain
/// credentials"), and an input given the form cameras document,
/// `rtsp://user:pass@camera/…`, retried every `reconnect_delay_secs` for
/// good. The userinfo is lifted out of the URL — percent-decoded, as a URL
/// carries it — into the credentials, unless `username` and `password` are
/// both set, which win.
fn session_target(
    config: &RtspInputConfig,
) -> anyhow::Result<(url::Url, Option<retina::client::Credentials>)> {
    let mut url = url::Url::parse(&config.rtsp_url)?;
    let embedded = (!url.username().is_empty() || url.password().is_some()).then(|| {
        let decode = |s: &str| percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned();
        retina::client::Credentials {
            username: decode(url.username()),
            password: decode(url.password().unwrap_or_default()),
        }
    });
    strip_userinfo(&mut url);
    let creds = match (&config.username, &config.password) {
        (Some(username), Some(password)) => Some(retina::client::Credentials {
            username: username.clone(),
            password: password.clone(),
        }),
        _ => embedded,
    };
    Ok((url, creds))
}

fn strip_userinfo(url: &mut url::Url) {
    // Both fail only for a URL that cannot carry userinfo at all.
    let _ = url.set_username("");
    let _ = url.set_password(None);
}

/// The byte range of `rtsp_url` that [`shown_url`] and [`scrub`] hide:
/// from just past its `://` (or its start, when it has none before the `@`)
/// to its last `@` — when a `:` lies in it.
///
/// Found in the text, not by url::Url: an unencoded `#`, `/` or `?` in a
/// password ends the authority early for the parser, which then reads
/// `rtsp://admin:1234#5@cam/live` as host `admin`, port 1234 and no userinfo
/// at all — and a redaction that cleared the parsed userinfo printed the
/// password whole. Only a `:` there can mean a password is there: with
/// none, the `@` is a path's or a query's (`rtsp://cam/live?x@y`), or ends
/// a username alone, and nothing is hidden. With one, a password may run to
/// the last `@` — written unencoded, a `/`, `?` or `@` in it reads as a
/// path's or query's — so all of it is hidden, and when that `@` is a path's
/// or a query's (`rtsp://user:pw@cam/stream@1`) the host and path ahead of
/// it with it: hiding a host is the safe error.
fn secret_span(rtsp_url: &str) -> Option<std::ops::Range<usize>> {
    let at = rtsp_url.rfind('@')?;
    let start = match rtsp_url.find("://") {
        Some(i) if i + 3 <= at => i + 3,
        _ => 0,
    };
    rtsp_url[start..at].contains(':').then_some(start..at)
}

/// `rtsp_url` as a log line, an event, the stats or the health may show it:
/// without its userinfo, which is a camera's password as often as not —
/// everything between its `://` and its last `@` is left out when a `:` lies
/// there ([`secret_span`]).
pub(crate) fn shown_url(rtsp_url: &str) -> String {
    match secret_span(rtsp_url) {
        Some(span) => format!("{}{}", &rtsp_url[..span.start], &rtsp_url[span.end + 1..]),
        None => rtsp_url.to_string(),
    }
}

/// `text` — an error's, which may quote the URL it was given — with the
/// part of `rtsp_url` [`shown_url`] hides taken out wherever it appears.
fn scrub(text: &str, rtsp_url: &str) -> String {
    match secret_span(rtsp_url).map(|span| &rtsp_url[span]) {
        Some(secret) if !secret.is_empty() => text.replace(secret, ""),
        _ => text.to_string(),
    }
}

/// What stops an `rtsp_url` being played at all.
///
/// The edits that name an input refuse each
/// ([`crate::config::validation::validate_input_edit`]); a whole config — the
/// load, the reload, `PUT /api/v1/config`, the WS `update_config` — keeps
/// the input and warns of it
/// ([`crate::config::validation::repair_rtsp_inputs`]), since refusing it
/// there stopped a node at boot, and a node that will not start has no
/// manager WebSocket to be fixed over. Such an input then fails once when
/// it starts, rather than every `reconnect_delay_secs`.
///
/// A URL url::Url reads, but whose password it may not read as written, is
/// not one of these: see [`userinfo_may_be_misread`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtspUrlProblem {
    /// `rtsps://`: the RTSP client (retina) speaks no TLS.
    Rtsps,
    /// url::Url cannot read it at all — `rtsp://admin:pa#ss@cam/live`
    /// is read as port `pa`.
    Unparseable(url::ParseError),
}

impl RtspUrlProblem {
    /// The problem with `rtsp_url`, if it has one.
    pub fn of(rtsp_url: &str) -> Option<Self> {
        if rtsp_url.starts_with("rtsps://") {
            return Some(Self::Rtsps);
        }
        url::Url::parse(rtsp_url).err().map(Self::Unparseable)
    }

    /// Why, for a refusal, a log line or an event. Never quotes the URL.
    pub fn describe(self) -> String {
        match self {
            Self::Rtsps => "rtsp_url: rtsps:// (RTSP over TLS) is not supported; use rtsp://".to_string(),
            Self::Unparseable(e) => format!("rtsp_url is not a URL the RTSP client can read ({e}): {ENCODE_USERINFO}"),
        }
    }

    /// `details.error_code` of the events that report it.
    pub fn error_code(self) -> &'static str {
        match self {
            Self::Rtsps => "rtsps_unsupported",
            Self::Unparseable(_) => "rtsp_url_unparseable",
        }
    }
}

/// What a user is told to do about a password a URL parser misreads.
const ENCODE_USERINFO: &str = "percent-encode a '#', '/', '?' or '@' in a username or password \
                               (%23, %2F, %3F, %40), or put them in the username and password fields";

/// Whether `rtsp_url` may carry a password url::Url does not read: a `:`
/// lies between its `://` and its last `@` ([`secret_span`]), yet url::Url
/// reads no username or password at all. `rtsp://admin:1234#5@cam/live` is
/// such a URL — read as host `admin`, port 1234 and fragment `5@cam/live` —
/// and so is a port ahead of an `@` in a path or query
/// (`rtsp://cam:554/live?x@y`), which plays as meant; no parser can tell the
/// two apart. So neither is refused: the input connects to what url::Url
/// reads and warns once as it starts, telling the operator to percent-encode
/// a password. One url::Url reads a username in
/// (`rtsp://user:pw@cam/stream@1`) is not flagged: its credentials are
/// presented as read.
pub(crate) fn userinfo_may_be_misread(rtsp_url: &str) -> bool {
    secret_span(rtsp_url).is_some()
        && url::Url::parse(rtsp_url).is_ok_and(|url| url.username().is_empty() && url.password().is_none())
}

/// A retina frame's PES timestamp (90 kHz): its time since the stream's
/// start, from the muxer's PCR lead — the PCR runs that far behind the
/// timestamps, so from 0 the first one sat just below the 33-bit wrap.
///
/// `elapsed` is in the stream's RTP clock (`clock_rate` Hz), not 90 kHz:
/// video runs at 90 kHz, but AAC (RFC 3640) runs at its sample rate. Taken
/// as 90 kHz, 48 kHz AAC advanced 0.533 s of PTS a second — 4.7 s behind
/// the video after 10 s, and an audio-only session's PCR (derived from
/// those PTS) ran at 0.53x the wall clock. With more than one stream set
/// up retina requires the PLAY response's `RTP-Info` `rtptime` for every
/// stream (`InitialTimestampPolicy::Default`), so each stream's start is
/// the same NPT and the streams stay aligned.
fn rtsp_pts_90k(elapsed: i64, clock_rate: u32) -> u64 {
    let ticks = elapsed.max(0) as u128 * 90_000 / u128::from(clock_rate.max(1));
    (super::rtmp::ts_mux::PCR_LEAD_90K + ticks as u64) & 0x1_FFFF_FFFF
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::rtmp::ts_mux::PCR_LEAD_90K;
    use bytes::Bytes;

    fn config(extra: serde_json::Value) -> RtspInputConfig {
        let mut v = serde_json::json!({"rtsp_url": "rtsp://camera.local:554/live?channel=1"});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        serde_json::from_value(v).expect("RTSP input config")
    }

    /// What a log line, an event or the stats show of the URL leaves out
    /// everything between its `://` and its last `@` when a `:` lies there,
    /// whether or not url::Url reads that as userinfo. A digits-first
    /// password with an unencoded `#`, `/` or `?` parses, as host `admin`
    /// and port 1234 with no userinfo at all, and a redaction that cleared
    /// the parsed userinfo printed it whole; one that does not parse
    /// (`s3/cret`) is cut too. With no `:` there, no password can be, and
    /// the URL is shown as it is.
    #[test]
    fn a_shown_url_never_carries_its_userinfo() {
        for (url, shown, secret) in [
            ("rtsp://admin:1234#5@cam/live", "rtsp://cam/live", "1234#5"),
            ("rtsp://admin:1234/x@cam.local/live", "rtsp://cam.local/live", "1234/x"),
            ("rtsp://admin:5555?q@cam.local/live", "rtsp://cam.local/live", "5555?q"),
            ("rtsp://admin:s3/cret@camera.local/live", "rtsp://camera.local/live", "s3/cret"),
            (
                "rtsp://admin:s3cret@camera.local:554/live?channel=1",
                "rtsp://camera.local:554/live?channel=1",
                "s3cret",
            ),
            ("rtsp://ad%40min:p%3Ass@camera.local/live", "rtsp://camera.local/live", "p%3Ass"),
            ("rtsp://ad@min:pw1@camera.local/live", "rtsp://camera.local/live", "pw1"),
            ("rtsp://:hunter2@camera.local/live", "rtsp://camera.local/live", "hunter2"),
            ("rtsps://admin:hunter2@camera.local/s", "rtsps://camera.local/s", "hunter2"),
            ("admin:hunter2@camera.local/s", "camera.local/s", "hunter2"),
            // An `@` in the path after a password: hidden to it, the host
            // with it — the safe way to be wrong.
            ("rtsp://user:pw@cam/stream@1", "rtsp://1", "pw"),
        ] {
            assert_eq!(shown_url(url), shown, "{url}");
            assert!(!shown_url(url).contains(secret), "{url}");
        }
        // No `:` before the last `@`: no password, nothing hidden — an `@`
        // in a path or query, or after a username alone.
        for url in [
            "rtsp://camera.local:554/live",
            "rtsp://cam/live?x@y",
            "rtsp://mediaserver/live/cam@1",
            "rtsp://admin@camera.local/live",
        ] {
            assert_eq!(shown_url(url), url);
        }
        // A port ahead of an `@` in a query reads the same as a misplaced
        // password: hidden.
        assert_eq!(shown_url("rtsp://camera.local:554/live?token=ab@cd"), "rtsp://cd");
    }

    /// An error that quotes the URL loses what [`shown_url`] hides, and
    /// nothing when it hides nothing.
    #[test]
    fn an_error_is_scrubbed_of_the_userinfo() {
        let url = "rtsp://admin:1234#5@cam/live";
        assert_eq!(scrub("Must specify host in rtsp url rtsp://admin:1234#5@cam/live", url), "Must specify host in rtsp url rtsp://@cam/live");
        assert_eq!(scrub("RTSP stream ended", url), "RTSP stream ended");
        assert_eq!(scrub("RTSP stream ended", "rtsp://cam/live"), "RTSP stream ended");
        assert_eq!(scrub("404 for rtsp://cam/live?x@y", "rtsp://cam/live?x@y"), "404 for rtsp://cam/live?x@y");
    }

    /// The URLs an input can never play, and why — never quoting the URL:
    /// `rtsps://` and what url::Url cannot read. A URL it reads is not one,
    /// whatever it reads of the userinfo.
    #[test]
    fn an_rtsp_url_problem_is_found_in_the_text() {
        use RtspUrlProblem::*;
        for (url, want) in [
            ("rtsps://admin:hunter2@camera.local/s", Some(Rtsps)),
            ("rtsps://camera.local/s", Some(Rtsps)),
            ("rtsp://admin:pa#ss@cam/live", Some(Unparseable(url::ParseError::InvalidPort))),
            ("rtsp://admin:1234#5@cam/live", None),
            ("rtsp://admin:1234/x@cam/live", None),
            ("rtsp://admin:5555?q@cam/live", None),
            ("rtsp://cam/live?x@y", None),
            ("rtsp://mediaserver/live/cam@1", None),
            ("rtsp://user:pw@cam/stream@1", None),
            ("rtsp://camera.local:554/live", None),
            ("rtsp://admin:s3cret@camera.local:554/live", None),
            ("rtsp://ad%40min:p%23ss%2Fw%3F@camera.local/live", None),
        ] {
            let got = RtspUrlProblem::of(url);
            assert_eq!(got, want, "{url}");
            if let Some(problem) = got {
                let said = problem.describe();
                assert!(!said.contains(&url["rtsp://".len()..]) && !said.contains("hunter2"), "{said}");
            }
        }
    }

    /// A URL whose password url::Url may not read as written: a `:` before
    /// the last `@` and no username or password read. A port ahead of an
    /// `@` in a query is the same text, and flagged with it. No `:`, or
    /// userinfo url::Url reads — however much of the rest it puts in the
    /// path — is not.
    #[test]
    fn a_password_the_parser_may_misread_is_found() {
        for (url, want) in [
            ("rtsp://admin:1234#5@cam/live", true),
            ("rtsp://admin:1234/x@cam/live", true),
            ("rtsp://admin:5555?q@cam/live", true),
            ("rtsp://cam:554/live?x@y", true),
            ("rtsp://cam/live?x@y", false),
            ("rtsp://mediaserver/live/cam@1", false),
            ("rtsp://user:pw@cam/stream@1", false),
            ("rtsp://admin:s3cret@camera.local:554/live", false),
            ("rtsp://:pw@camera.local/live", false),
            ("rtsp://admin@camera.local/live", false),
            ("rtsp://ad@min:pw@camera.local/live", false),
            ("rtsp://admin:a:b@camera.local/live", false),
            ("rtsp://admin:pw@[::1]:554/live", false),
            ("rtsp://camera.local:554/live", false),
            ("rtsp://admin:pa#ss@cam/live", false),
        ] {
            assert_eq!(userinfo_may_be_misread(url), want, "{url}");
        }
    }

    /// An input whose password url::Url may misread is not refused: it
    /// warns once as it starts — a Warning `rtsp` event naming the flow and
    /// the input, with the redacted URL, telling the operator to
    /// percent-encode the password and never quoting it — and connects to
    /// what url::Url reads, retrying as any input does with no second
    /// Warning. One url::Url reads userinfo in is not warned of.
    #[tokio::test]
    async fn a_password_the_parser_may_misread_is_warned_of_once() {
        let run = async |url: String, accepts: usize| {
            let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = url.replace("ADDR", &server.local_addr().unwrap().to_string());
            let cfg = config(serde_json::json!({ "rtsp_url": url, "timeout_secs": 1, "reconnect_delay_secs": 1 }));
            let (tx, _rx) = broadcast::channel(16);
            let stats = Arc::new(FlowStatsAccumulator::new("f".into(), "flow".into(), "rtsp".into()));
            let cancel = CancellationToken::new();
            let (events, mut raised) = crate::manager::events::event_channel();
            let input = spawn_rtsp_input(
                cfg, tx, stats, cancel.clone(), events, "f".into(), "in".into(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)), None,
            );
            // Each connection taken and dropped: the setup fails, and the
            // input retries after `reconnect_delay_secs`.
            for _ in 0..accepts {
                let accepted = tokio::time::timeout(std::time::Duration::from_secs(5), server.accept()).await;
                drop(accepted.expect("the input dials the host and port url::Url reads").unwrap());
            }
            cancel.cancel();
            tokio::time::timeout(std::time::Duration::from_secs(2), input).await.expect("a cancel ends the input").unwrap();
            std::iter::from_fn(|| raised.try_recv().ok()).collect::<Vec<_>>()
        };

        // `127.0.0.1:<port>#5` is a user and a password to the eye and a
        // host, a port and a fragment to url::Url: dialled as read.
        let raised = run("rtsp://ADDR#5@cam/live".into(), 2).await;
        let warned: Vec<_> = raised.iter().filter(|e| e.severity == EventSeverity::Warning).collect();
        assert_eq!(warned.len(), 1, "one Warning per start, not per attempt: {raised:?}");
        let event = warned[0];
        assert_eq!(event.category, "rtsp");
        assert_eq!((event.flow_id.as_deref(), event.input_id.as_deref()), (Some("f"), Some("in")));
        let details = event.details.as_ref().unwrap();
        assert_eq!(details["error_code"], "rtsp_userinfo_misread");
        assert_eq!(details["url"], "rtsp://cam/live");
        assert!(event.message.contains("percent-encode") && !event.message.contains("#5"), "{}", event.message);

        // The URL the review named: warned of, the password never shown.
        // Its host is `admin`, so the Warning — raised before the dial —
        // is all that is waited for.
        let cfg = config(serde_json::json!({ "rtsp_url": "rtsp://admin:1234#5@cam/live", "reconnect_delay_secs": 1 }));
        let (tx, _rx) = broadcast::channel(16);
        let stats = Arc::new(FlowStatsAccumulator::new("f".into(), "flow".into(), "rtsp".into()));
        let cancel = CancellationToken::new();
        let (events, mut raised) = crate::manager::events::event_channel();
        let input = spawn_rtsp_input(
            cfg, tx, stats, cancel.clone(), events, "f".into(), "in".into(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)), None,
        );
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), raised.recv())
            .await
            .expect("the Warning comes at the start")
            .unwrap();
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(5), input).await.expect("a cancel ends the input").unwrap();
        assert_eq!((event.severity, event.details.as_ref().unwrap()["error_code"].as_str()), (EventSeverity::Warning, Some("rtsp_userinfo_misread")));
        assert_eq!(event.details.as_ref().unwrap()["url"], "rtsp://cam/live");
        let all = format!("{event:?} {:?}", std::iter::from_fn(|| raised.try_recv().ok()).collect::<Vec<_>>());
        assert!(!all.contains("1234#5") && !all.contains(":1234"), "{all}");

        // Userinfo url::Url reads, ahead of an `@` in the path: dialled,
        // not warned of.
        let raised = run("rtsp://user:pw@ADDR/stream@1".into(), 1).await;
        assert!(raised.iter().all(|e| e.severity != EventSeverity::Warning), "{raised:?}");
    }

    /// An input whose URL can never be played fails once — one Critical
    /// event naming the flow and the input, with an error code and the
    /// redacted URL — and stops, rather than retrying every
    /// `reconnect_delay_secs` for good. It never dials.
    #[tokio::test]
    async fn an_unplayable_url_fails_the_input_once() {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        for (url, code) in [
            (format!("rtsps://cam:hunter2@{addr}/live"), "rtsps_unsupported"),
            (format!("rtsp://cam:hun#ter2@{addr}/live"), "rtsp_url_unparseable"),
        ] {
            let cfg = config(serde_json::json!({ "rtsp_url": url, "reconnect_delay_secs": 1 }));
            let (tx, _rx) = broadcast::channel(16);
            let stats = Arc::new(FlowStatsAccumulator::new("f".into(), "flow".into(), "rtsp".into()));
            let (events, mut raised) = crate::manager::events::event_channel();
            let input = spawn_rtsp_input(
                cfg, tx, stats, CancellationToken::new(), events, "f".into(), "in".into(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)), None,
            );
            tokio::time::timeout(std::time::Duration::from_secs(2), input)
                .await
                .expect("the input ends without a cancel")
                .unwrap();
            let raised: Vec<_> = std::iter::from_fn(|| raised.try_recv().ok()).collect();
            assert_eq!(raised.len(), 1, "{url}: {raised:?}");
            let event = &raised[0];
            assert_eq!(event.severity, EventSeverity::Critical);
            assert_eq!(event.category, "rtsp");
            assert_eq!((event.flow_id.as_deref(), event.input_id.as_deref()), (Some("f"), Some("in")));
            let details = event.details.as_ref().unwrap();
            assert_eq!(details["error_code"], code);
            assert_eq!(details["url"], format!("{}{addr}/live", if code == "rtsps_unsupported" { "rtsps://" } else { "rtsp://" }));
            assert!(!event.message.contains("hunter2") && !event.message.contains("ter2"), "{}", event.message);
            assert!(event.message.contains("not retried until its configuration changes"), "{}", event.message);
        }
        let dialled = tokio::time::timeout(std::time::Duration::from_millis(200), server.accept()).await;
        assert!(dialled.is_err(), "an unplayable URL is never dialled");
    }

    /// retina refuses a URL carrying credentials: the userinfo is lifted
    /// into the session's credentials, percent-decoded, and the URL it
    /// connects to carries none. `username` + `password` win over it.
    #[test]
    fn url_credentials_are_lifted_out_of_the_url() {
        let (url, creds) = session_target(&config(serde_json::json!({
            "rtsp_url": "rtsp://ad%40min:p%3Ass%2Fw@camera.local:554/live?channel=1"
        })))
        .unwrap();
        assert_eq!(url.as_str(), "rtsp://camera.local:554/live?channel=1");
        let creds = creds.expect("credentials from the URL");
        assert_eq!((creds.username.as_str(), creds.password.as_str()), ("ad@min", "p:ss/w"));

        let (url, creds) = session_target(&config(serde_json::json!({
            "rtsp_url": "rtsp://old:stale@camera.local/live",
            "username": "admin", "password": "s3cret"
        })))
        .unwrap();
        assert_eq!(url.as_str(), "rtsp://camera.local/live");
        let creds = creds.expect("the fields' credentials");
        assert_eq!((creds.username.as_str(), creds.password.as_str()), ("admin", "s3cret"));

        let (_, creds) = session_target(&config(serde_json::json!({}))).unwrap();
        assert!(creds.is_none());
    }

    /// A camera connected for longer than 26.5 h: its sound runs on over the
    /// 33-bit wrap with its pictures. Every frame after it was a tick past the
    /// last, until the connection ended.
    #[test]
    fn the_sound_runs_on_over_the_33_bit_wrap() {
        use crate::engine::ts_parse::{extract_pes_pts, ts_pid, ts_pusi};
        const WRAP: u64 = 1 << 33;
        let layout = SessionLayout { has_video: true, has_audio: true, is_h265: false };
        let mut muxer = session_muxer(&config(serde_json::json!({})), layout, None);
        let idr = [0u8, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x33];
        let adts = [0xFFu8, 0xF1, 0x50, 0x80, 0x02, 0x1F, 0xFC, 0x21, 0x00];
        // From a second short of it (a whole number of milliseconds in), AAC
        // at 48 kHz and 25 fps.
        let from = ((WRAP - PCR_LEAD_90K) as i64 - 90_000) / 90 * 90;
        let (mut audio, mut video) = (Vec::new(), Vec::new());
        let of = |packets: &[Bytes], pid: u16| {
            let pes = packets.iter().filter(|p| ts_pid(p) == pid && ts_pusi(p));
            pes.filter_map(|p| extract_pes_pts(p)).collect::<Vec<_>>()
        };
        for k in 0..100 {
            let pts = rtsp_pts_90k(from + k * 3_600, 90_000);
            let packets = muxer.mux_video(&idr, pts, pts, true);
            video.extend(of(&packets, 0x0100));
            let packets = muxer.mux_audio_pre_adts(&adts, rtsp_pts_90k(from * 48 / 90 + k * 1_024, 48_000));
            audio.extend(of(&packets, 0x0101));
        }
        let start = PCR_LEAD_90K + from as u64;
        let after = |pts: &[u64]| pts.iter().map(|p| (p + WRAP - start) % WRAP).collect::<Vec<_>>();
        assert_eq!(after(&video), (0..100).map(|k| k * 3_600).collect::<Vec<_>>());
        assert_eq!(after(&audio), (0..100).map(|k| k * 1_920).collect::<Vec<_>>());
    }

    /// [`session_muxer`] continues every PID's continuity counter from the
    /// counters it is handed, audio included (the camera of
    /// `a_reconnect_continues_every_pids_continuity_counter` sends none).
    #[test]
    fn a_session_muxer_continues_the_carried_counters() {
        use crate::engine::ts_parse::{ts_cc, ts_has_payload, ts_pid};
        let cfg = config(serde_json::json!({}));
        let layout = SessionLayout { has_video: true, has_audio: true, is_h265: false };
        let idr = [0u8, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x33];
        let adts = [0xFFu8, 0xF1, 0x50, 0x80, 0x02, 0x1F, 0xFC, 0x21, 0x00];
        let session = |muxer: &mut TsMuxer, frames: u64| -> Vec<Bytes> {
            let mut out = Vec::new();
            for f in 0..frames {
                let pts = PCR_LEAD_90K + f * 3_600;
                out.extend(muxer.mux_video(&idr, pts, pts, f == 0));
                out.extend(muxer.mux_audio_pre_adts(&adts, pts));
            }
            out
        };

        // 7 frames: the CCs end mid-sequence, nowhere near 0.
        let mut first = session_muxer(&cfg, layout, None);
        let mut packets = session(&mut first, 7);
        let mut second = session_muxer(&cfg, layout, Some(first.current_cc()));
        packets.extend(session(&mut second, 3));

        let mut last: std::collections::HashMap<u16, u8> = Default::default();
        for chunk in &packets {
            for pkt in chunk.chunks(188) {
                let (pid, cc) = (ts_pid(pkt), ts_cc(pkt));
                if let Some(prev) = last.get(&pid) {
                    let want = if ts_has_payload(pkt) { (prev + 1) & 0x0F } else { *prev };
                    assert_eq!(cc, want, "PID 0x{pid:X}: CC {prev} then {cc}");
                }
                last.insert(pid, cc);
            }
        }
        assert_eq!(last.len(), 4, "PAT, PMT, video and audio all checked: {last:?}");
    }

    /// A server that takes the connection and never answers DESCRIBE is
    /// given up on after `timeout_secs`, and the input retries after
    /// `reconnect_delay_secs` as it does for any lost session. retina bounds
    /// none of the setup requests: the input sat in DESCRIBE for good.
    #[tokio::test]
    async fn an_unanswered_describe_times_out_and_retries() {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let cfg = config(serde_json::json!({
            "rtsp_url": format!("rtsp://{addr}/live"),
            "timeout_secs": 1,
            "reconnect_delay_secs": 1
        }));
        let (tx, _rx) = broadcast::channel(16);
        let stats = Arc::new(FlowStatsAccumulator::new("f".into(), "flow".into(), "rtsp".into()));
        let cancel = CancellationToken::new();
        let (events, _events_rx) = crate::manager::events::event_channel();
        let input = spawn_rtsp_input(
            cfg,
            tx,
            stats,
            cancel.clone(),
            events,
            "f".into(),
            "in".into(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            None,
        );

        let started = tokio::time::Instant::now();
        let (_held, _) = tokio::time::timeout(std::time::Duration::from_secs(5), server.accept())
            .await
            .expect("the input connects")
            .unwrap();
        let retried = tokio::time::timeout(std::time::Duration::from_secs(6), server.accept()).await;
        assert!(retried.is_ok(), "no second attempt within 6 s: the first DESCRIBE was never given up");
        let waited = started.elapsed();
        assert!(
            waited >= std::time::Duration::from_millis(1_900),
            "retried after {waited:?}: before the 1 s timeout and the 1 s back-off"
        );

        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(2), input)
            .await
            .expect("a cancel ends the input mid-setup")
            .unwrap();
    }

    /// One request a client sent: its request line and `CSeq`. Interleaved
    /// data the client sends between requests (RTCP) is skipped. `None`
    /// when the client hangs up. Cancel-safe: what it has read is kept in
    /// `buf`.
    async fn read_request(
        conn: &mut (impl tokio::io::AsyncRead + Unpin),
        buf: &mut Vec<u8>,
    ) -> Option<(String, String)> {
        use tokio::io::AsyncReadExt;
        loop {
            if buf.first() == Some(&b'$') {
                if buf.len() >= 4 {
                    let len = 4 + usize::from(u16::from_be_bytes([buf[2], buf[3]]));
                    if buf.len() >= len {
                        buf.drain(..len);
                        continue;
                    }
                }
            } else if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                buf.drain(..end + 4);
                let cseq = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case("cseq"))
                    .map(|(_, v)| v.trim().to_string())
                    .unwrap_or_default();
                return Some((head.lines().next()?.to_string(), cseq));
            }
            let mut chunk = [0u8; 4096];
            match conn.read(&mut chunk).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    }

    /// What a [`camera`] session does once it has answered PLAY.
    #[derive(Clone, Copy)]
    enum AfterPlay {
        /// Send this many access units — an IDR, then non-IDR slices — at
        /// once, and hang up. `0` hangs up straight after PLAY.
        Frames(u16),
        /// Send this many, one every 40 ms, then no media the client keeps —
        /// an RTCP sender report every 200 ms, and between them RTP of a
        /// payload type its SDP does not name, which retina drops — until
        /// the client hangs up, answering what the client sends. `0` sends
        /// none from the start: a camera whose RTP payload type differs
        /// from its SDP's, with no `ssrc` in its SETUP reply.
        ThenSilent(u16),
    }

    /// Access unit `seq` of a [`camera`]'s stream as interleaved RTP on
    /// channel 0: an IDR first, non-IDR slices after it, 30 fps.
    fn camera_frame(seq: u16) -> Vec<u8> {
        let nal: &[u8] = if seq == 0 { &[0x65, 0x88, 0x84, 0x00, 0x33] } else { &[0x41, 0x9A, 0x00, 0x10] };
        let mut rtp = vec![0x80, 0x80 | 96];
        rtp.extend_from_slice(&seq.to_be_bytes());
        rtp.extend_from_slice(&(u32::from(seq) * 3_000).to_be_bytes());
        rtp.extend_from_slice(&0x5EED_u32.to_be_bytes());
        rtp.extend_from_slice(nal);
        interleaved(0, &rtp)
    }

    /// What a silent [`camera`] sends at tick `tick` (40 ms apart): an RTCP
    /// sender report for the stream's SSRC on channel 1 every fifth tick,
    /// RTP of payload type 97 from another SSRC on channel 0 otherwise.
    fn camera_silence(tick: u16) -> Vec<u8> {
        let rtp_time = u32::from(tick) * 3_000;
        if tick.is_multiple_of(5) {
            let mut sr = vec![0x80, 200, 0x00, 0x06];
            sr.extend_from_slice(&0x5EED_u32.to_be_bytes());
            sr.extend_from_slice(&[0; 8]); // NTP timestamp
            sr.extend_from_slice(&rtp_time.to_be_bytes());
            sr.extend_from_slice(&u32::from(tick).to_be_bytes()); // packet count
            sr.extend_from_slice(&0_u32.to_be_bytes()); // octet count
            interleaved(1, &sr)
        } else {
            let mut rtp = vec![0x80, 0x80 | 97];
            rtp.extend_from_slice(&tick.to_be_bytes());
            rtp.extend_from_slice(&rtp_time.to_be_bytes());
            rtp.extend_from_slice(&0x0BAD_u32.to_be_bytes());
            rtp.extend_from_slice(&[0x41, 0x9A, 0x00, 0x10]);
            interleaved(0, &rtp)
        }
    }

    /// `data` framed for interleaved channel `channel` (RFC 2326 §10.12).
    fn interleaved(channel: u8, data: &[u8]) -> Vec<u8> {
        let mut out = vec![b'$', channel];
        out.extend_from_slice(&u16::try_from(data.len()).unwrap().to_be_bytes());
        out.extend_from_slice(data);
        out
    }

    /// A camera: one connection after another, one for each of `plays`,
    /// answers DESCRIBE, SETUP and PLAY for one H.264 track over
    /// interleaved TCP, then does what its [`AfterPlay`] says. Returns
    /// every request line it was sent.
    async fn camera(server: tokio::net::TcpListener, plays: Vec<AfterPlay>) -> Vec<String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let base = format!("rtsp://{}/live/", server.local_addr().unwrap());
        let sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=camera\r\nc=IN IP4 0.0.0.0\r\nt=0 0\r\n\
                   a=control:*\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
                   a=fmtp:96 packetization-mode=1;profile-level-id=64001E;\
                   sprop-parameter-sets=Z2QAHqwsaoLA9puCgIKgAAADACAAAAMD0IAA,aO4xshsA\r\n\
                   a=control:trackID=0\r\n";
        let answer = |line: &str, cseq: &str| {
            let (headers, body) = match line.split(' ').next().unwrap_or_default() {
                "DESCRIBE" => (
                    format!(
                        "Content-Base: {base}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n",
                        sdp.len()
                    ),
                    sdp,
                ),
                "SETUP" => ("Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\nSession: 5EED;timeout=60\r\n".into(), ""),
                "PLAY" => (format!("Session: 5EED\r\nRTP-Info: url={base}trackID=0;seq=0;rtptime=0\r\n"), ""),
                _ => ("Session: 5EED\r\n".into(), ""),
            };
            format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{headers}\r\n{body}")
        };
        let mut requests = Vec::new();
        for after in plays {
            let (mut conn, _) = server.accept().await.unwrap();
            let (mut rd, mut wr) = conn.split();
            let mut buf = Vec::new();
            while let Some((line, cseq)) = read_request(&mut rd, &mut buf).await {
                requests.push(line.clone());
                wr.write_all(answer(&line, &cseq).as_bytes()).await.unwrap();
                if !line.starts_with("PLAY ") {
                    continue;
                }
                match after {
                    AfterPlay::Frames(frames) => {
                        for seq in 0..frames {
                            wr.write_all(&camera_frame(seq)).await.unwrap();
                        }
                        // Hang up after the last frame: a FIN, then whatever
                        // the client still sends, so no RST takes the frames
                        // with it.
                        let _ = wr.shutdown().await;
                        let mut sink = [0u8; 1024];
                        let drain = async { while matches!(rd.read(&mut sink).await, Ok(n) if n > 0) {} };
                        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), drain).await;
                    }
                    AfterPlay::ThenSilent(frames) => {
                        let mut tick = tokio::time::interval(std::time::Duration::from_millis(40));
                        let mut sent: u16 = 0;
                        loop {
                            tokio::select! {
                                request = read_request(&mut rd, &mut buf) => {
                                    let Some((line, cseq)) = request else { break };
                                    requests.push(line.clone());
                                    if wr.write_all(answer(&line, &cseq).as_bytes()).await.is_err() {
                                        break;
                                    }
                                }
                                _ = tick.tick() => {
                                    let data = if sent < frames { camera_frame(sent) } else { camera_silence(sent) };
                                    sent += 1;
                                    if wr.write_all(&data).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                break;
            }
        }
        requests
    }

    /// What one input did against [`camera`].
    struct CameraRun {
        config: RtspInputConfig,
        events: Vec<crate::manager::events::Event>,
        /// When each of `events` reached the test.
        arrived: Vec<tokio::time::Instant>,
        packets: Vec<RtpPacket>,
        requests: Vec<String>,
    }

    impl CameraRun {
        /// The video PES the input published.
        fn video_pes(&self) -> usize {
            use crate::engine::ts_parse::{ts_pid, ts_pusi};
            let packets = self.packets.iter().flat_map(|p| p.data.chunks(188));
            packets.filter(|pkt| ts_pid(pkt) == 0x100 && ts_pusi(pkt)).count()
        }
    }

    /// Run an input against a [`camera`] serving `sessions` sessions of
    /// five frames each, until it has reported the last hang-up.
    async fn run_against_camera(rtsp_url: impl Fn(std::net::SocketAddr) -> String, sessions: usize) -> CameraRun {
        run_against_playing_camera(rtsp_url, 5, vec![AfterPlay::Frames(5); sessions], 0).await
    }

    /// Run an input with `timeout_secs` against a [`camera`] serving
    /// `plays`, the last of them [`AfterPlay::Frames`], until it has
    /// reported as many hang-ups as `plays` holds of those that send a
    /// frame. One that sends none (`Frames(0)`) raises its hang-up only
    /// outside a no-media episode, so it is not counted: use one inside an
    /// episode only.
    ///
    /// `stalls` times, once the input has published its first packet, the
    /// input's runtime is blocked for `timeout_secs` + 200 ms, 100 ms
    /// apart, as an ingress transcode's inline work can block its loop. The
    /// camera runs on a thread and runtime of its own, so it sends on
    /// meanwhile.
    async fn run_against_playing_camera(
        rtsp_url: impl Fn(std::net::SocketAddr) -> String,
        timeout_secs: u64,
        plays: Vec<AfterPlay>,
        stalls: u32,
    ) -> CameraRun {
        let hang_ups = plays.iter().filter(|p| matches!(p, AfterPlay::Frames(n) if *n > 0)).count();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let cfg = config(serde_json::json!({
            "rtsp_url": rtsp_url(server.local_addr().unwrap()),
            "timeout_secs": timeout_secs,
            "reconnect_delay_secs": 1
        }));
        let (served, camera_done) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let requests = runtime.block_on(async { camera(tokio::net::TcpListener::from_std(server).unwrap(), plays).await });
            let _ = served.send(requests);
        });
        let (tx, mut rx) = broadcast::channel(1024);
        let mut published = tx.subscribe();
        let stall = tokio::spawn(async move {
            if stalls > 0 {
                let _ = published.recv().await;
            }
            for _ in 0..stalls {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                std::thread::sleep(std::time::Duration::from_millis(timeout_secs * 1_000 + 200));
            }
        });
        let stats = Arc::new(FlowStatsAccumulator::new("f".into(), "flow".into(), "rtsp".into()));
        let cancel = CancellationToken::new();
        let (events, mut raised) = crate::manager::events::event_channel();
        let input = spawn_rtsp_input(
            cfg.clone(), tx, stats, cancel.clone(), events, "f".into(), "in".into(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)), None,
        );
        let (mut events, mut arrived) = (Vec::new(), Vec::new());
        let hung_up = |events: &[crate::manager::events::Event]| {
            events.iter().filter(|e| e.message.starts_with("RTSP input disconnected")).count()
        };
        while hung_up(&events) < hang_ups {
            let event = tokio::time::timeout(std::time::Duration::from_secs(20), raised.recv())
                .await
                .unwrap_or_else(|_| panic!("the input reports each hang-up; it raised {events:?}"))
                .expect("the event channel stays open");
            events.push(event);
            arrived.push(tokio::time::Instant::now());
        }
        let requests = tokio::time::timeout(std::time::Duration::from_secs(10), camera_done)
            .await
            .expect("the camera served every session")
            .expect("the camera ran to the end");
        // A session given up early has its hang-up reported mid-stall.
        let stalled = std::time::Duration::from_secs(u64::from(stalls) * (timeout_secs + 1) + 2);
        tokio::time::timeout(stalled, stall).await.expect("the stalls end").unwrap();
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(2), input).await.expect("a cancel ends the input").unwrap();
        for event in std::iter::from_fn(|| raised.try_recv().ok()) {
            events.push(event);
            arrived.push(tokio::time::Instant::now());
        }
        let packets = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        CameraRun { config: cfg, events, arrived, packets, requests }
    }

    /// The receive watchdog: a camera that answers PLAY and then sends
    /// nothing the client keeps — RTP of a payload type its SDP does not
    /// name, which retina 0.4.22 drops, and RTCP sender reports — is given
    /// up `timeout_secs` after PLAY and retried, as a lost session is. A
    /// sender report proves the server alive, not the media, so it holds
    /// nothing off. Such a session sat connected and silent for good.
    ///
    /// And it is reported once per episode: the first session's Info
    /// `RTSP connected`, one Warning `rtsp_no_media` for every silent
    /// session after it, and one Info `rtsp_media_restored` when a session
    /// delivers a frame, standing for that session's `RTSP connected`.
    /// Reported as lost sessions, the silent ones raised the Info +
    /// Warning pair every `timeout_secs` + `reconnect_delay_secs` for good.
    #[tokio::test]
    async fn a_camera_that_plays_and_sends_no_media_is_retried_and_reported_once() {
        let plays = vec![AfterPlay::ThenSilent(0), AfterPlay::ThenSilent(0), AfterPlay::Frames(5)];
        let run = run_against_playing_camera(|addr| format!("rtsp://admin:s3cret@{addr}/live"), 1, plays, 0).await;
        let describes = run.requests.iter().filter(|r| r.starts_with("DESCRIBE")).count();
        assert_eq!(describes, 3, "each silent session given up and retried: {:?}", run.requests);
        assert_eq!(run.video_pes(), 5, "the third session's five frames published");

        let shown = shown_url(&run.config.rtsp_url);
        let said: Vec<_> = run.events.iter().map(|e| (e.severity, e.message.as_str())).collect();
        assert_eq!(run.events.len(), 4, "{said:#?}");
        let [connected, no_media, restored, lost] = &run.events[..] else { unreachable!() };
        assert_eq!((connected.severity, connected.message.clone()), (EventSeverity::Info, format!("RTSP connected to {shown}")));

        assert_eq!(no_media.severity, EventSeverity::Warning);
        assert_eq!((no_media.flow_id.as_deref(), no_media.input_id.as_deref()), (Some("f"), Some("in")));
        let details = no_media.details.as_ref().unwrap();
        assert_eq!(details["error_code"], "rtsp_no_media");
        assert_eq!(details["url"], shown.as_str());
        assert_eq!(details["transport"], "tcp");
        assert_eq!((details["timeout_secs"].as_u64(), details["reconnect_delay_secs"].as_u64()), (Some(1), Some(1)));
        assert_eq!(details["media_received"], false);
        assert!(
            no_media.message.contains("answered PLAY but sent no video or audio frame within timeout_secs (1s)"),
            "{}",
            no_media.message
        );
        let waited = run.arrived[1] - run.arrived[0];
        assert!(waited >= std::time::Duration::from_millis(900), "given up {waited:?} after PLAY, inside timeout_secs");

        assert_eq!(restored.severity, EventSeverity::Info);
        assert_eq!((restored.flow_id.as_deref(), restored.input_id.as_deref()), (Some("f"), Some("in")));
        let details = restored.details.as_ref().unwrap();
        assert_eq!(details["error_code"], "rtsp_media_restored");
        assert_eq!(details["url"], shown.as_str());
        assert_eq!(
            restored.message,
            format!("RTSP input 'in': media from {shown} resumed after {}s without video or audio", details["silent_secs"]),
        );
        // From the first session's PLAY: two silent sessions of 1 s and two
        // 1 s back-offs.
        assert!(details["silent_secs"].as_u64().unwrap() >= 4, "{details}");

        assert_eq!(lost.severity, EventSeverity::Warning);
        assert!(lost.message.starts_with("RTSP input disconnected: "), "{}", lost.message);
        let all = format!("{:?}", run.events);
        assert!(!all.contains("s3cret") && !all.contains("admin"), "{all}");
    }

    /// Frames hold the receive watchdog off however long a session plays:
    /// a camera that sends for 2.4 s against `timeout_secs` 1 is not cut.
    /// When they stop, with the camera still answering and sending sender
    /// reports, the watchdog ends the session `timeout_secs` after the last
    /// one, and the Warning says media had been received.
    #[tokio::test]
    async fn frames_hold_the_receive_watchdog_off_until_they_stop() {
        let plays = vec![AfterPlay::ThenSilent(60), AfterPlay::Frames(5)];
        let run = run_against_playing_camera(|addr| format!("rtsp://{addr}/live"), 1, plays, 0).await;
        let describes = run.requests.iter().filter(|r| r.starts_with("DESCRIBE")).count();
        assert_eq!(describes, 2, "{:?}", run.requests);
        assert_eq!(run.video_pes(), 65, "all 60 frames of the first session and 5 of the second");

        let said: Vec<_> = run.events.iter().map(|e| (e.severity, e.message.as_str())).collect();
        assert_eq!(run.events.len(), 4, "{said:#?}");
        let [connected, no_media, restored, lost] = &run.events[..] else { unreachable!() };
        assert!(connected.message.starts_with("RTSP connected to "), "{said:#?}");
        let details = no_media.details.as_ref().unwrap();
        assert_eq!((details["error_code"].as_str(), details["media_received"].as_bool()), (Some("rtsp_no_media"), Some(true)));
        assert!(no_media.message.contains("no video or audio frame from rtsp://"), "{}", no_media.message);
        assert!(
            no_media.message.ends_with(
                "for timeout_secs (1s). Reconnecting in 1s; further attempts are not reported until a frame arrives"
            ),
            "{}",
            no_media.message
        );
        // The last of 60 frames 40 ms apart, then `timeout_secs`.
        let played = run.arrived[1] - run.arrived[0];
        assert!(played >= std::time::Duration::from_millis(3_000), "given up {played:?} after PLAY");
        assert_eq!(restored.details.as_ref().unwrap()["error_code"], "rtsp_media_restored");
        assert!(lost.message.starts_with("RTSP input disconnected"), "{said:#?}");
    }

    /// The receive loop takes what is ready in order: a cancel, then an
    /// item, and the watchdog's deadline only when neither is. With the
    /// deadline long passed and items ready, every call takes an item;
    /// picked at random, the deadline was taken one call in three.
    #[tokio::test]
    async fn a_ready_item_is_taken_before_a_passed_deadline() {
        let cancel = CancellationToken::new();
        let watchdog = tokio::time::sleep(std::time::Duration::ZERO);
        tokio::pin!(watchdog);
        (&mut watchdog).await;
        let mut items = futures_util::stream::iter(0..100);
        for want in 0..100 {
            let next = next_or_due(&cancel, &mut items, watchdog.as_mut()).await;
            assert!(matches!(next, Next::Item(Some(got)) if got == want), "call {want} did not take the ready item");
        }
        let ended = next_or_due(&cancel, &mut items, watchdog.as_mut()).await;
        assert!(matches!(ended, Next::Item(None)), "the stream's end is taken before the deadline");
        let mut silent = futures_util::stream::pending::<i32>();
        assert!(matches!(next_or_due(&cancel, &mut silent, watchdog.as_mut()).await, Next::Due));
        cancel.cancel();
        let cancelled = next_or_due(&cancel, &mut items, watchdog.as_mut()).await;
        assert!(matches!(cancelled, Next::Cancelled), "a cancel is taken before the stream's end");
    }

    /// The watchdog judges the camera's silence, not the input loop's: a
    /// frame already received is taken before the watchdog is. Six times
    /// the input's runtime is blocked past `timeout_secs` while the camera
    /// sends on — as an ingress transcode's inline work, an encoder's open
    /// on the first IDR, can block the loop — so the passed deadline and
    /// the frames queued behind it are ready together. Picked at random,
    /// the watchdog could win and end a healthy session as `rtsp_no_media`,
    /// losing the frames still to come; the session now ends only once the
    /// camera stops, `timeout_secs` after its last frame.
    #[tokio::test]
    async fn frames_queued_behind_a_stalled_loop_hold_the_watchdog_off() {
        // 230 frames 40 ms apart: 9.2 s, past six stalls of 1.2 s 100 ms apart.
        let plays = vec![AfterPlay::ThenSilent(230), AfterPlay::Frames(5)];
        let run = run_against_playing_camera(|addr| format!("rtsp://{addr}/live"), 1, plays, 6).await;
        let describes = run.requests.iter().filter(|r| r.starts_with("DESCRIBE")).count();
        assert_eq!(describes, 2, "{:?}", run.requests);
        assert_eq!(run.video_pes(), 235, "every frame of the stalled session and 5 of the next");

        let said: Vec<_> = run.events.iter().map(|e| (e.severity, e.message.as_str())).collect();
        assert_eq!(run.events.len(), 4, "{said:#?}");
        let [connected, no_media, restored, lost] = &run.events[..] else { unreachable!() };
        assert!(connected.message.starts_with("RTSP connected to "), "{said:#?}");
        let details = no_media.details.as_ref().unwrap();
        assert_eq!((details["error_code"].as_str(), details["media_received"].as_bool()), (Some("rtsp_no_media"), Some(true)));
        // The last of 230 frames 40 ms apart, then `timeout_secs`.
        let played = run.arrived[1] - run.arrived[0];
        assert!(played >= std::time::Duration::from_secs(9), "given up {played:?} after PLAY, while the camera sent");
        assert_eq!(restored.details.as_ref().unwrap()["error_code"], "rtsp_media_restored");
        assert!(lost.message.starts_with("RTSP input disconnected"), "{said:#?}");
    }

    /// A no-media episode ends when the media returns: a camera that goes
    /// silent again later raises a second `rtsp_no_media`, and each return
    /// one `rtsp_media_restored`, with nothing for the sessions between. A
    /// session inside an episode that ends some other way — hung up
    /// straight after PLAY — raises nothing either. Left open by the first
    /// return, the episode would swallow the second silence and every later
    /// `RTSP connected` for good.
    #[tokio::test]
    async fn a_camera_that_goes_silent_again_is_reported_again() {
        let plays = vec![AfterPlay::ThenSilent(0), AfterPlay::Frames(0), AfterPlay::ThenSilent(5), AfterPlay::Frames(5)];
        let run = run_against_playing_camera(|addr| format!("rtsp://{addr}/live"), 1, plays, 0).await;
        let played = run.requests.iter().filter(|r| r.starts_with("PLAY")).count();
        assert_eq!(played, 4, "{:?}", run.requests);
        assert_eq!(run.video_pes(), 10, "the five frames of the third and fourth sessions");

        let said: Vec<_> = run.events.iter().map(|e| (e.severity, e.message.as_str())).collect();
        let raised: Vec<_> = run
            .events
            .iter()
            .map(|e| {
                let details = e.details.as_ref().unwrap();
                (e.severity, details["error_code"].as_str(), details["media_received"].as_bool())
            })
            .collect();
        assert_eq!(
            raised,
            [
                (EventSeverity::Info, None, None),
                (EventSeverity::Warning, Some("rtsp_no_media"), Some(false)),
                (EventSeverity::Info, Some("rtsp_media_restored"), None),
                (EventSeverity::Warning, Some("rtsp_no_media"), Some(true)),
                (EventSeverity::Info, Some("rtsp_media_restored"), None),
                (EventSeverity::Warning, None, None),
            ],
            "{said:#?}"
        );
        assert!(run.events[0].message.starts_with("RTSP connected to "), "{said:#?}");
        assert!(run.events[5].message.starts_with("RTSP input disconnected: "), "{said:#?}");
        // From the first session's PLAY: 1 s silent, two 1 s back-offs.
        let silent = |at: usize| run.events[at].details.as_ref().unwrap()["silent_secs"].as_u64().unwrap();
        assert!(silent(2) >= 3, "{said:#?}");
        // From the third session's last frame: 1 s silent, a 1 s back-off.
        assert!(silent(4) >= 2, "{said:#?}");
    }

    /// The session loop carries every PID's continuity counter from one
    /// session to the next: across a camera's hang-up and the reconnect,
    /// what the input publishes has no CC break for TR 101 290 to count
    /// and none a strict receiver reads as a duplicate. Each session's
    /// fresh muxer used to start every PID at 0.
    #[tokio::test]
    async fn a_reconnect_continues_every_pids_continuity_counter() {
        use crate::engine::ts_parse::{ts_cc, ts_has_payload, ts_pid, ts_pusi};
        let run = run_against_camera(|addr| format!("rtsp://{addr}/live"), 2).await;
        let describes = run.requests.iter().filter(|r| r.starts_with("DESCRIBE")).count();
        assert_eq!(describes, 2, "two sessions: {:?}", run.requests);

        let mut last: std::collections::HashMap<u16, u8> = Default::default();
        let mut video_pes = 0;
        for pkt in run.packets.iter().flat_map(|p| p.data.chunks(188)) {
            let (pid, cc) = (ts_pid(pkt), ts_cc(pkt));
            if pid == 0x100 && ts_pusi(pkt) {
                video_pes += 1;
            }
            if let Some(prev) = last.get(&pid) {
                let want = if ts_has_payload(pkt) { (prev + 1) & 0x0F } else { *prev };
                assert_eq!(cc, want, "PID 0x{pid:X}: CC {prev} then {cc}");
            }
            last.insert(pid, cc);
        }
        assert_eq!(video_pes, 10, "both sessions' five frames published");
        assert!(last.contains_key(&0) && last.len() >= 3, "PAT, PMT and video all checked: {last:?}");
    }

    /// Every place the input shows its URL — the start log line, the
    /// connected and lost log lines, the connected and disconnected events'
    /// message and `details.url`, and the stats' `rtsp_url` — goes through
    /// [`shown_url`]. The URL carries a password and an `@` in its query,
    /// where [`shown_url`] (everything from `://` to the last `@` hidden)
    /// and url::Url's userinfo differ, so each site is seen to use the one
    /// function rather than a parse of its own. And the URL the client
    /// connects to carries no userinfo.
    #[tokio::test]
    async fn every_url_the_input_shows_goes_through_the_redaction() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = || {
            tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(CaptureWriter(captured.clone()))
                    .with_max_level(tracing::Level::TRACE)
                    .with_ansi(false)
                    .finish(),
            )
        };
        let url = |addr: std::net::SocketAddr| format!("rtsp://admin:s3cret@{addr}/live?token=ab@cd");
        // Run twice and measure the second: `tracing` caches a callsite's
        // interest the first time it is hit, and one first hit by a test
        // running alongside with no subscriber can cache "never". See the
        // RTMP server's `the_stream_key_never_reaches_the_log_at_any_level`.
        let warm = subscriber();
        run_against_camera(url, 2).await;
        drop(warm);
        let _guard = subscriber();
        captured.lock().unwrap().clear();
        let run = run_against_camera(url, 2).await;
        let text = String::from_utf8_lossy(&captured.lock().unwrap()).into_owned();

        let shown = shown_url(&run.config.rtsp_url);
        assert_eq!(shown, "rtsp://cd");
        for line in [
            format!("RTSP input started, connecting to {shown}\n"),
            format!("RTSP: connected and playing from {shown}\n"),
            "RTSP connection lost: ".to_string(),
        ] {
            assert!(text.contains(&line), "no {line:?} in:\n{text}");
        }
        let connected: Vec<_> = run.events.iter().filter(|e| e.message.starts_with("RTSP connected")).collect();
        let lost: Vec<_> = run.events.iter().filter(|e| e.message.starts_with("RTSP input disconnected")).collect();
        assert_eq!((connected.len(), lost.len()), (2, 2), "{:?}", run.events);
        for event in connected.iter().chain(&lost) {
            assert_eq!(event.details.as_ref().unwrap()["url"], shown.as_str(), "{event:?}");
        }
        assert!(connected.iter().all(|e| e.message == format!("RTSP connected to {shown}")));
        let meta = super::super::flow::build_input_config_meta(&crate::config::models::InputConfig::Rtsp(run.config.clone()));
        assert_eq!(meta.rtsp_url.as_deref(), Some(shown.as_str()));

        let events = format!("{:?}", run.events);
        for secret in ["s3cret", "admin"] {
            assert!(!text.contains(secret), "{secret} logged:\n{text}");
            assert!(!events.contains(secret), "{secret} in an event: {events}");
        }
        assert!(
            run.requests.iter().all(|r| !r.contains("s3cret") && !r.contains("admin")),
            "the client was given the userinfo: {:?}",
            run.requests
        );
    }

    /// A `tracing` writer into a shared buffer.
    #[derive(Clone)]
    struct CaptureWriter(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("capture buffer poisoned").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
        type Writer = CaptureWriter;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// A second of any stream is 90 000 ticks of PTS, whatever its RTP
    /// clock: 48 kHz AAC advanced 48 000 (0.533 s a second) when its clock
    /// was taken for 90 kHz.
    #[test]
    fn a_second_of_any_rtp_clock_is_90000_ticks() {
        for rate in [90_000u32, 48_000, 44_100, 16_000, 8_000] {
            assert_eq!(rtsp_pts_90k(0, rate), PCR_LEAD_90K, "{rate} Hz");
            assert_eq!(rtsp_pts_90k(i64::from(rate), rate), PCR_LEAD_90K + 90_000, "{rate} Hz");
            assert_eq!(rtsp_pts_90k(i64::from(rate) * 3_600, rate), PCR_LEAD_90K + 3_600 * 90_000, "{rate} Hz");
        }
        // 1024 samples of 48 kHz AAC are 1920 ticks.
        assert_eq!(rtsp_pts_90k(1_024, 48_000), PCR_LEAD_90K + 1_920);
        assert_eq!(rtsp_pts_90k(-5, 48_000), PCR_LEAD_90K, "before the start: the start");
    }
}
