# bilbycast-edge Architecture

## System Context

```
                          ┌─────────────────────────────┐
                          │     bilbycast-manager        │
                          │  (centralized monitoring)    │
                          └──────────┬──────────────────┘
                                     │ WebSocket
                                     │ (registration, commands)
                                     │
  ┌──────────────┐          ┌────────▼─────────────────────────────────────────────┐
  │   Operators  │──REST──▶ │                  bilbycast-edge                      │
  │  (API/Web)   │◀─WS────│                                                       │
  └──────────────┘          │  ┌─────────────────────────────────────────────────┐  │
                            │  │              CONTROL PLANE                      │  │
                            │  │                                                 │  │
                            │  │  ┌──────────┐  ┌────────────┐  ┌────────────┐  │  │
                            │  │  │ REST API │  │  Auth/JWT  │  │  Config    │  │  │
                            │  │  │ (axum)   │──│  (OAuth2)  │  │ (JSON +   │  │  │
                            │  │  │          │  │  RBAC      │  │  secrets)  │  │  │
                            │  │  └────┬─────┘  └────────────┘  └─────┬──────┘  │  │
                            │  │       │                              │         │  │
                            │  └───────┼──────────────────────────────┼─────────┘  │
                            │          │                              │            │
                            │  ┌───────▼──────────────────────────────▼─────────┐  │
                            │  │              DATA PLANE                        │  │
                            │  │                                                │  │
                            │  │  ┌──────────────────────────────────────────┐  │  │
                            │  │  │           FlowManager (DashMap)          │  │  │
                            │  │  │                                          │  │  │
                            │  │  │   ┌─────────── Flow N ──────────────┐   │  │  │
                            │  │  │   │                                 │   │  │  │
                            │  │  │   │  ┌─────────┐ broadcast(16 384) │   │  │  │
                            │  │  │   │  │  Input  │──────┬──────────┐ │   │  │  │
                            │  │  │   │  │  Task   │      │          │ │   │  │  │
                            │  │  │   │  └─────────┘      ▼          ▼ │   │  │  │
                            │  │  │   │                ┌────────┐┌────────┐│  │  │
                            │  │  │   │                │Output-1││Output-N││  │  │
                            │  │  │   │                │  Task  ││  Task  ││  │  │
                            │  │  │   │                └────────┘└────────┘│  │  │
                            │  │  │   │                                 │   │  │  │
                            │  │  │   │  CancellationToken (parent)    │   │  │  │
                            │  │  │   │  StatsAccumulator (AtomicU64)  │   │  │  │
                            │  │  │   │  TR-101290 Analyzer            │   │  │  │
                            │  │  │   │  Media Analyzer (toggleable)   │   │  │  │
                            │  │  │   └─────────────────────────────────┘   │  │  │
                            │  │  │                                          │  │  │
                            │  │  └──────────────────────────────────────────┘  │  │
                            │  │                                                │  │
                            │  │  ┌────────────────┐    ┌───────────────────┐   │  │
                            │  │  │ StatsCollector │    │  TunnelManager   │   │  │
                            │  │  │ (lock-free     │    │  (QUIC relay/    │   │  │
                            │  │  │  AtomicU64)    │    │   direct)        │   │  │
                            │  │  └────────────────┘    └───────────────────┘   │  │
                            │  │                                                │  │
                            │  └────────────────────────────────────────────────┘  │
                            │                                                      │
                            │  ┌────────────────────────────────────────────────┐  │
                            │  │              MONITOR PLANE                     │  │
                            │  │  ┌──────────┐  ┌──────────────┐  ┌─────────┐  │  │
                            │  │  │Dashboard │  │ WS Stats     │  │Promethe-│  │  │
                            │  │  │(embedded │  │ (1/sec       │  │us /metr-│  │  │
                            │  │  │ HTML/JS) │  │  broadcast)  │  │ics     │  │  │
                            │  │  └──────────┘  └──────────────┘  └─────────┘  │  │
                            │  └────────────────────────────────────────────────┘  │
                            └──────────────────────────────────────────────────────┘

  ┌────────────────────────┐                          ┌────────────────────────┐
  │ NETWORK SOURCES        │                          │ NETWORK SINKS          │
  │  srt · rtp · udp       │                          │  srt · rtp · udp       │
  │  rist · rtmp · rtsp    │──┐                    ┌─►│  rist · rtmp · hls     │
  │  webrtc (WHIP) · whep  │  │                    │  │  cmaf / cmaf-LL        │
  │  bonded · rtp_audio    │  │   ┌─────────────┐  │  │  webrtc (WHEP)         │
  │  st2110_20/23/30/31/40 │  ├──►│  bilbycast  ├──┤  │  bonded · rtp_audio    │
  └────────────────────────┘  │   │    -edge    │  │  │  st2110_20/23/30/31/40 │
  ┌────────────────────────┐  │   │ (data plane)│  │  └────────────────────────┘
  │ LOCAL / SYNTHETIC SRC  │  │   └─────────────┘  │  ┌────────────────────────┐
  │  test_pattern          │  │                    │  │ LOCAL SINKS            │
  │  media_player · replay │──┘                    └─►│  display (HDMI/DP+ALSA)│
  │  mosaic (multiviewer)  │                          │  sdi (DeckLink)        │
  │  sdi (DeckLink)        │                          │  mxl_video/_audio/_anc │
  │  mxl_video/_audio/_anc │                          │                        │
  └────────────────────────┘                          └────────────────────────┘
```

23 `InputConfig` variants and 20 `OutputConfig` variants ship today
(`src/config/models.rs`). `mosaic` is the only `#[cfg]`-gated variant
(`multiviewer`); the `sdi` and `mxl_*` variants always parse, and are refused
at flow start when their Cargo feature is absent. Per-protocol
detail lives in [supported-protocols.md](supported-protocols.md),
[multiviewer.md](multiviewer.md) and [replay.md](replay.md) — this document
carries the structure only.

The `broadcast(16 384)` above is the `Standard` default. Fan-out capacity is
per-flow and chosen by the flow's `BandwidthProfile` — see
[Channel sizing](#channel-sizing-bandwidthprofile).

## Data Plane: Packet Flow

Inputs and outputs are independent top-level config entities referenced by
flows via `input_ids` and `output_ids`. A flow may have multiple inputs but at
most one is active at a time. At startup or on create/update,
`AppConfig::resolve_flow()` dereferences these IDs into a `ResolvedFlow`
(containing `Vec<InputDefinition>` + `Vec<OutputConfig>`), which is what
the engine's `FlowRuntime` receives. The engine never sees raw ID references.

```
  ┌─────────────────────────────────────────────────────────────────────────────┐
  │                              FlowRuntime                                   │
  │                                                                            │
  │  INGRESS                      FAN-OUT                      EGRESS          │
  │                                                                            │
  │  ┌──────────────┐                                                          │
  │  │  RTP Input   │  ┌────────────────┐                                      │
  │  │  ┌─────────┐ │  │  RP 2129       │                                      │
  │  │  │ UDP Recv │─┼──▶  Ingress      │                                      │
  │  │  └─────────┘ │  │  Filters       │     ┌───────────────────┐            │
  │  │  ┌─────────┐ │  │  ┌───────────┐ │     │  broadcast::      │            │
  │  │  │ FEC     │◀┼──┤  │ C5: Src IP│ │     │  channel(16 384)  │            │
  │  │  │ Decode  │ │  │  │ U4: PT    │ ├────▶│                   │            │
  │  │  │ (2022-1)│─┼──▶  │ C7: Rate  │ │     │  Sender ────┐    │            │
  │  │  └─────────┘ │  │  └───────────┘ │     │             │    │            │
  │  └──────────────┘  └────────────────┘     │             ▼    │            │
  │                                           │  ┌──────────────┐│  ┌────────┐│
  │  ┌──────────────┐                         │  │ subscribe()  ├┼─▶│RTP Out ││
  │  │  SRT Input   │                         │  └──────────────┘│  │+FEC Enc││
  │  │  ┌─────────┐ │  ┌─────────────────┐   │  ┌──────────────┐│  │+DSCP   ││
  │  │  │ Leg A   │─┼──▶  Hitless Merge  │   │  │ subscribe()  ├┼─▶└────────┘│
  │  │  ├─────────┤ │  │  (2022-7)       ├──▶│  └──────────────┘│  ┌────────┐│
  │  │  │ Leg B   │─┼──▶  Seq dedup      │   │  ┌──────────────┐│  │SRT Out ││
  │  │  └─────────┘ │  └─────────────────┘   │  │ subscribe()  ├┼─▶│+Redund.││
  │  │  AES decrypt │                         │  └──────────────┘│  └────────┘│
  │  │  Auto-reconnect                        │  ┌──────────────┐│  ┌────────┐│
  │  └──────────────┘                         │  │ subscribe()  ├┼─▶│RTMP Out││
  │                                           │  └──────────────┘│  └────────┘│
  │  ┌──────────────┐                         │  ┌──────────────┐│  ┌────────┐│
  │  │  RTMP Input  │                         │  │ subscribe()  ├┼─▶│HLS Out ││
  │  │  ┌─────────┐ │                         │  └──────────────┘│  └────────┘│
  │  │  │ FLV→TS  │─┼───────────────────────▶│  ┌──────────────┐│  ┌────────┐│
  │  │  │ Muxer   │ │                         │  │ subscribe()  ├┼─▶│WebRTC  ││
  │  │  └─────────┘ │                         │  └──────────────┘│  └────────┘│
  │  │  H.264+AAC   │                         │                   │            │
  │  └──────────────┘                         └───────────────────┘            │
  │                                                                            │
  │  ┌──────────────┐                                                          │
  │  │  RTSP Input  │─── retina client ── H.264+AAC ── TsMuxer ──────────────▶│
  │  │  (IP camera) │    auto-reconnect                                        │
  │  └──────────────┘                                                          │
  │                                                                            │
  │  ┌──────────────┐                                                          │
  │  │ test_pattern │                                                          │
  │  │ media_player │─ no socket: in-process encode / file demux ── TsMuxer ─▶│
  │  │ replay       │                                                          │
  │  └──────────────┘                                                          │
  │                                                                            │
  │  ┌──────────────┐                                                          │
  │  │    mosaic    │─ composites N node-local inputs ── encode ── TsMuxer ──▶│
  │  │ (multiviewer)│    engine/input_mosaic.rs                                │
  │  └──────────────┘                                                          │
  │                                                                            │
  │  ┌──────────────┐                                                          │
  │  │  TR-101290   │◀── subscribe() ── (independent quality analyzer)         │
  │  │  Analyzer    │                                                          │
  │  └──────────────┘                                                          │
  │  ┌──────────────┐                                                          │
  │  │  Media       │◀── subscribe() ── (codec/resolution/fps detection)       │
  │  │  Analyzer    │    toggleable per-flow via media_analysis config          │
  │  └──────────────┘                                                          │
  └─────────────────────────────────────────────────────────────────────────────┘
```

Every output subscribes to that one fan-out channel, so the egress column is
illustrative rather than exhaustive: `rist`, `cmaf` (CMAF / CMAF-LL),
`bonded`, `rtp_audio`, the `st2110_*` / `mxl_*` sinks and the local `display`
and `sdi` sinks all consume it the same way. Capacity is per-flow — see
[Channel sizing](#channel-sizing-bandwidthprofile).

## Input Switching & TS Continuity

When a flow has multiple inputs (one active, others standby), all inputs run
simultaneously ("warm passive"). Switching the active input is a single
`watch::send()` — no task restart, no reconnect gap. The per-input forwarder
tasks gate packets onto the main broadcast channel based on the current active
input ID.

A shared **TS continuity fixer** (`engine/ts_continuity_fixer.rs`) sits in the
forwarder path to ensure external receivers (hardware decoders, ffplay, VLC,
broadcast IRDs) do not lose lock during a switch:

```
  Input A (active)  ──▶  per-input broadcast  ──▶  Forwarder A ──┐
                                                                   │
                                                   ┌───────────┐  │
                                                   │ TS Contin- │◀─┘  (owned by ts_fixer_task)
                                                   │ uity Fixer │◀─┐
                                                   └─────┬─────┘  │
                                                         │        │
  Input B (passive) ──▶  per-input broadcast  ──▶  Forwarder B ──┘
                                                   (observe PSI
                                                    for cache)
                                                         │
                                                         ▼
                                                  broadcast::channel
                                                    (to outputs)
```

**What it does on switch:**

1. **CC passes through** — the new input's CCs give one jump per PID; loss on
   the new input still shows. The new input's original CC values pass through,
   creating a natural CC jump on all PIDs. Receivers detect this as "packet
   loss," flush their PES buffers, and resync on the next PES start (PUSI=1).
   This is more reliable than trying to maintain CC continuity — it gives
   receivers a clean break signal that works regardless of codec or stream
   structure. The fixer never rewrites a CC, before or after a switch, so every
   later gap downstream (and in the flow's TR 101 290 `cc_errors`) is real
   loss. Until edge#214 it renumbered every payload CC after the first switch
   or source PCR jump, for the rest of the flow, which erased that loss.
   One exception sits upstream of the fixer: under the default muxer-mode
   clock (`passthrough_clock` off) the per-input clock rewriter numbers PAT
   and PMT itself (`stamp_psi_cc`), so loss on those two PIDs never shows.

2. **Per-input PSI caching** — Each input has its own PAT/PMT cache (not
   shared). Passive inputs observe PSI tables while running warm. On switch,
   the *new* input's cached PAT and PMTs are immediately injected before the
   first data packet, so receivers can re-acquire the stream structure without
   waiting for the next natural PAT/PMT cycle (~200 ms). The forwarder hands
   the fixer task that first packet with the switch (`FixerCommand::Switch`),
   and the PSI goes out in its framing (`frame_switch_psi`): ahead of an
   RTP datagram, as RTP datagrams of up to six TS packets under the input's
   SSRC, payload type and timestamp, numbered up to the one before it —
   numbers of the input's own datagrams that never left the flow while it
   was passive. Injected as raw TS whatever the input's framing (until
   2026-10), it was the first datagram of the new input on an RTP-framed
   flow, which an SRT output passes through and a (re)connecting receiver
   that settles its framing on its first datagram took for raw TS.

3. **PSI version bump — monotonic, per-fixer.** Injected PAT/PMT packets have
   their `version_number` rewritten in place (with CRC32 recalculated) to a
   value drawn from a **per-fixer monotonic counter** advanced on every
   switch, not from `cached_version + 1`. This is the critical detail: every
   independently-generated stream (ffmpeg, srt-live-transmit, most camera
   SDKs) carries natural `version_number = 0`, so a naive `+1` produced two
   phantoms with identical `version = 1` for every input in a flow. After
   `A → B → A` the second phantom looked identical to the first and ffplay
   treated it as "already seen, don't re-parse" — keeping its audio decoder
   pointed at B's format and silently dropping every audio PES from the
   returning stream. The monotonic counter guarantees consecutive switches
   always produce a strictly-different version stamp, forcing re-parse every
   time. It also advances unconditionally on a switch to a dead input (one
   with no cached PSI and no phantom emitted), so the next real switch still
   gets a fresh stamp. Wraps at 32; each consecutive switch is still
   different from the previous. A stamp also skips every version a PAT or
   PMT last went out with (`TsContinuityFixer::fresh_version`): the first
   switch of a flow whose input sent its PMT at version 1 would otherwise
   stamp 1, the version downstream already holds, and a receiver keyed on
   the version change would miss the switch.

   **The new input's own PSI carries the same stamp** (edge#212). A few
   milliseconds after the injected PAT / PMT, the input sends its own, at
   the version its source gave them; passed as they came, they were a second
   version change, and every TS demuxer downstream took a second
   discontinuity from it — the CMAF output cut its PES assemblers and started
   its parameter-set table again, the display and SDI outputs re-armed their
   wait for a keyframe (a GOP frozen when the input's own PMT came after its
   first keyframe), and an IRD parsed the PMT twice. So after a switch each
   PAT / PMT section the active input sends whole in one packet goes out
   restamped with the switch's version, CRC recomputed
   (`TsContinuityFixer::process_packet`). A table whose version the input
   itself changes since — the source really changed its PSI — takes a fresh
   version from the counter, so downstream still sees that change; the next
   switch stamps past it. Four exceptions: a section that continues into
   another packet (a PMT over 183 bytes) goes out as it came, still a second
   change; a section whose CRC fails goes out as it came, its version
   unread, since restamped it would leave with a valid CRC over damaged
   bytes; a section announcing the table the source will apply next
   (`current_next_indicator` 0) goes out as it came, its version not the
   one in force (read as one, a source announcing a change alternated two
   versions under one table, and every repetition took a fresh one), and
   no stamp takes the version one went out with, so downstream never holds
   one version of a table with two contents; and
   nothing is restamped before the flow's first switch, so a flow that
   never switches sends its source's PSI byte for byte. Only tables in
   force are cached for a switch: an announced PMT is never what a switch
   injects (stamped as the switch's PMT, it was no switch to a receiver
   honouring the indicator, the edge's own TS demuxer included), and an
   announced PAT does not move the PMT PIDs the fixer restamps. The PAT is
   cached like the PMT: the whole PID-0 unit, kept only where a PAT in force
   with a valid CRC_32 completed (`ts_parse::PsiUnitCollector`), its PMT
   PIDs read from it. A damaged PAT used to be cached and read — a bit error
   in a PMT PID moved the fixer's PMT cache off the input's real PMT, and
   the next switch injected the damaged PAT with a CRC recomputed over it —
   and a PAT spanning packets was cached as its first packet alone. A unit
   carrying the next table beside the one in force is cached whole, and the
   switch stamps only the table in force. Where one edge feeds another,
   upgrade the upstream edge first: an older one still sends two version
   changes per switch.

   The switch also arms the `discontinuity_indicator` for the new input's
   first PCR and for the first PCR on every PCR PID its cached PMTs name, so
   each program of an MPTS marks its new clock (until 2026-10 only the first
   PCR of any program did, and the source-discontinuity watch added the
   others' a PCR late). A switch the fixer's full queue refuses goes with
   the input's next packet rather than being lost with the first.

4. **Immediate forwarding** — All packets (video, audio, data) are forwarded
   immediately after a switch. The CC jump signals receivers to flush and
   resync on the next PES start. **Fully format-agnostic**: inputs can use
   any codec, container, or transport — H.264, H.265/HEVC, JPEG XS,
   JPEG 2000, uncompressed video, SMPTE ST 2110-30/-31/-40, AAC, HE-AAC,
   Opus, MP2, AC-3, LPCM, SMPTE 302M, or any future format. Inputs do not
   need to share the same codec, resolution, frame rate, sample rate, channel
   count, or stream structure. For non-TS transports (raw ST 2110-30/-31/-40
   RTP, `rtp_audio`, MXL audio without `audio_encode`: every input
   `InputConfig::is_ts_carrier` says is not TS) the switch mechanism (watch
   channel) works identically, and the payload never reaches the fixer: the
   forwarder hands an active datagram over as `FixerCommand::OpaquePacket`,
   forwarded byte for byte, and a passive one not at all. While such an
   input is on air a source discontinuity arms nothing, and a flow whose
   inputs carry no TS runs no source-discontinuity watcher. Until 2026-10
   the fixer read such a payload as TS: while a DI was pending, a 188-byte
   stride that happened to start 0x47 and parse as a PCR had its
   discontinuity-indicator bit set.

   **One framing per flow.** The fixer task also keeps the flow's broadcast
   in one TS framing (`FlowFraming`): the framing of the first media
   datagram it forwards, RTP-wrapped or raw. A flow switching between an
   RTP-framed input and a raw-TS one converts the input in the other
   framing, once, for every output — an RTP datagram on a raw-TS flow loses
   its header; a raw-TS datagram on an RTP-framed flow is wrapped in the
   flow's own RTP header (its own SSRC and sequence numbers, one datagram
   to each item of up to seven TS packets, the 1328-byte datagram an RTP
   output builds from raw TS). That SSRC changes at the Take like any
   switch between two RTP inputs and is never interleaved with an input's.
   Outputs that pass framing through (SRT) therefore carry one framing
   while the flow's inputs do; outputs that strip (UDP, RIST, bonded) never
   cared, and outputs that re-wrap (RTP, single-leg and 2022-7) re-cut the
   TS into seven-packet datagrams of their own (`output_rtp::TsRealigner`),
   so a Take's PSI or a slate's loop-splice remainder goes out inside a full
   datagram rather than short. A flow whose inputs share a framing converts
   nothing. The framing settles again when an input's removal leaves no
   input of the flow in it (`FlowFraming::forget`), so an RTP input
   replaced in place by a raw-TS one goes out raw TS. An SRT output still
   has to fit each datagram to one 1316-byte live message: from the first
   RTP datagram that does not fit, it numbers the stream itself, six TS
   packets to a datagram (`KeepaliveGate::fit`).

5. **Force IDR on the newly-active ingress re-encoder** — When the incoming
   input has an `video_encode` stage (ingress transcoding), the forwarder
   asks its encoder to emit an IDR on the first post-switch frame via a
   one-shot `AVFrame.pict_type = AV_PICTURE_TYPE_I` hint honoured by
   libx264 / libx265 / NVENC. Without this, downstream decoders would have
   to wait up to a full GOP (default 2 s at 30 fps) for the next natural
   keyframe before they could display anything. Passthrough inputs (no
   `video_encode`) have no encoder to signal and are unaffected — their
   IDR cadence is whatever the upstream source chose.

6. **NULL-PID keepalive on the active forwarder.** When the active input
   has no packets to forward for 250 ms (typical when the operator has
   switched to an input whose source isn't currently transmitting — an
   RTP bind with nothing on the wire, an SRT caller to an unreachable
   host), the forwarder emits a single 1316-byte UDP datagram of seven
   NULL-PID (0x1FFF) TS packets. Sized to exactly one
   `TS_PACKETS_PER_DATAGRAM` batch so the UDP output's 7-packet aligner
   flushes it immediately rather than letting it sit in the buffer.
   Receivers are required by spec to drop NULL packets; the keepalive
   exists purely to keep sockets and decoder state alive during dead-
   input periods. Only an input that carries TS gets it: a PCM or ANC
   input's forwarder sends none (it used to). Without it, a 3 s+ silence on the output triggers
   time-out / EOF behaviour in several downstream receivers that cannot
   be recovered by later data resuming. The keepalive is raw TS whatever
   the input's framing; an SRT output keeps each packet's framing, so it
   sends the keepalive only once its media has gone out raw TS
   (`output_srt::KeepaliveGate`), and an SRT input never settles its
   payload format on one. It is not conformed to the flow's framing: an RTP
   output wraps it itself, under the same SSRC and numbers as the rest of
   what it sends.

With mechanisms 1–6 combined, the visible switch latency at the receiver is
one to two frames regardless of whether the target input is passthrough or
ingress-transcoded. The pre-fix behaviour (switching *to* an ingress-
transcoded input used to stall for up to one full GOP) is gone.

**Zero-cost when not switching:** every packet passes through unchanged
except the PCR that takes a pending DI (a switch's, or a source
discontinuity's on that PCR's PID) and, from a flow's first switch on, the
active input's own PAT / PMT sections when their version differs from the
one they go out with — no allocations, no copies, beyond the PSI the fixer
observes for its switch cache. Only a datagram carrying such a PCR or
section is copied, with the one DI bit set or the section's version and
CRC rewritten, and every other byte, and the datagram's metadata, as it
arrived.

**Downstream safety:** The fixer operates strictly at the TS packet level
(188-byte boundaries). RTP headers are preserved unchanged. No output, FEC
encoder, delay buffer, program filter, or analyzer is affected — they all
treat TS payloads as opaque bytes or maintain independent state.

## Concurrency & Shutdown Model

```
  main() shutdown signal (SIGTERM / Ctrl+C)
  │
  ├─▶ API server graceful shutdown
  │
  ├─▶ FlowManager.stop_all_within(10 s) — every flow at once
  │     │
  │     ├─▶ Flow-1 cancel_token.cancel()
  │     │     ├─▶ input_task (child token) ──▶ exits select! loop
  │     │     ├─▶ tr101290_task (child)    ──▶ exits select! loop
  │     │     ├─▶ media_analysis (child)  ──▶ exits select! loop (if enabled)
  │     │     ├─▶ output-A (child token)   ──▶ exits select! loop
  │     │     └─▶ output-B (child token)   ──▶ exits select! loop
  │     │
  │     └─▶ Flow-N cancel_token.cancel()
  │           └─▶ (same hierarchy)
  │
  ├─▶ TunnelManager.stop_all() — every QUIC tunnel connection closed with
  │     CLOSE_SHUTTING_DOWN, ≤ 1 s for the closes to go out (none waited
  │     with no QUIC tunnel up)
  │
  └─▶ BondRouteManager.teardown_all()

  Hot-add/remove (runtime, no restart):
  ├─ add_output()    ──▶ new child token + subscribe to broadcast
  └─ remove_output() ──▶ cancel child token only, others unaffected
```

## Security Layers

```
  External Request
  │
  ▼
  ┌────────────────────────────────────────┐
  │  Layer 1: TLS (default on)              │
  │  rustls + ring crypto                  │
  └────────────┬───────────────────────────┘
               ▼
  ┌────────────────────────────────────────┐
  │  Layer 2: OAuth 2.0 + JWT (HS256)     │
  │  /oauth/token → client_credentials    │
  │  Bearer token → HMAC-SHA256 verify    │
  │  Role-based: admin | monitor          │
  └────────────┬───────────────────────────┘
               ▼
  ┌────────────────────────────────────────┐
  │  Layer 3: Browser-origin write guard  │
  │  guard_cross_origin_write on          │
  │  /api/v1/** and /x-nmos/**            │
  │  403s browser-initiated POST/PUT/     │
  │  DELETE even when auth is OFF         │
  │  No router-wide CORS layer; explicit  │
  │  not-found fallback                   │
  │  WHIP/WHEP exempt (own CORS layer +   │
  │  per-flow bearer_token)               │
  └────────────┬───────────────────────────┘
               ▼
  ┌────────────────────────────────────────┐
  │  Layer 4: Route-level RBAC            │
  │  Public:    /health, /oauth/token,   │
  │             /setup (gated by config) │
  │  Read-only: GET /api/v1/* (any role)  │
  │  Admin:     every non-GET/HEAD/       │
  │             OPTIONS on /api/v1/*      │
  │             (method-keyed router      │
  │             layer + RequireAdmin)     │
  │  NOT admin-gated: WHIP/WHEP and NMOS  │
  │             (own routers)             │
  └────────────┬───────────────────────────┘
               ▼
  ┌────────────────────────────────────────┐
  │  Layer 5: Data plane ingress filters  │
  │  (RP 2129 / SMPTE trust boundaries)  │
  │  C5: Source IP allow-list (HashSet)   │
  │  U4: Payload type filter             │
  │  C7: Rate limiter (token bucket)     │
  └────────────────────────────────────────┘

  Tunnel Security:
  ┌────────────────────────────────────────┐
  │  QUIC + TLS 1.3 (quinn/rustls)        │
  │  E2E: ChaCha20-Poly1305 (AEAD)       │
  │  32-byte shared key per tunnel        │
  │  Manager generates + distributes keys │
  │  Relay is stateless (no auth/ACL)     │
  │  28 bytes overhead (12 nonce+16 tag)  │
  │  Per-tunnel PSK (direct mode)         │
  └────────────────────────────────────────┘

  SRT Security:
  ┌────────────────────────────────────────┐
  │  AES-128/192/256 encryption           │
  │  Passphrase auth (10-79 chars)        │
  └────────────────────────────────────────┘
```

Layer 3 is what the private API leans on when auth is off — which it is
unless the config carries an `auth` block: with no auth state there is no role
to check, so the role layer and `RequireAdmin` both pass every request, and
route-level RBAC alone would let any page the operator has loaded take a flow
off air. Detail
and the exact browser fingerprint tests:
[api-security.md — Browser-origin policy](api-security.md#browser-origin-policy).

## Module Dependency Graph

```
                             ┌──────────┐
                             │  main.rs │
                             └────┬─────┘
    ┌────────┬────────┬───────────┼───────────┬────────┬─────────┐
    ▼        ▼        ▼           ▼           ▼        ▼         ▼
┌───────┐┌───────┐┌──────┐  ┌────────┐  ┌────────┐┌───────┐┌─────────┐
│  api  ││manager││config│  │ engine │  │ tunnel ││ setup ││ monitor │
└───┬───┘└───┬───┘└──────┘  └───┬────┘  └───┬────┘└───────┘└─────────┘
    │        │                  │           │
    └────────┴─────────────────►│◄──────────┘
                                │
   ┌───────┬─────┬──────────────┼──────────┬─────────┬──────────┐
   ▼       ▼     ▼              ▼          ▼         ▼          ▼
┌─────┐ ┌───┐ ┌──────────┐ ┌─────────┐ ┌───────┐ ┌────────┐ ┌───────┐
│stats│ │fec│ │redundancy│ │ display │ │ media │ │ replay │ │  srt  │
└─────┘ └───┘ └──────────┘ └─────────┘ └───────┘ └────────┘ └───────┘

           ┌──────┐  ┌───────────────┐  ┌─────────┐
           │ util │  │ observability │  │ upgrade │
           └──────┘  └───────────────┘  └─────────┘
```

The graph depicts `src/main.rs`; `src/lib.rs` declares the same set **minus
`monitor`**, which is binary-only. Roles of the modules the older version of
this diagram omitted:

- `manager` — WebSocket client to bilbycast-manager: registration, health /
  stats push, and command dispatch (`manager/client.rs::execute_command`).
  What keeps the link from stranding a node — the staged dial, the handshake
  backstop, the ping-learned silence watchdog, the write bound and the
  credentials carried across reconnects — is `manager/link.rs`; see
  [configuration-guide.md](configuration-guide.md#connection-resilience).
  Event catalogue: [events-and-alarms.md](events-and-alarms.md).
- `display` — local HDMI / DisplayPort + ALSA playout. Behind the `display`
  feature, Linux only.
- `media` — media-library storage (list / upload-chunk / delete) backing the
  `media_player` input.
- `replay` — rolling flow recording + playback, behind the `replay` feature.
  See [replay.md](replay.md).
- `upgrade` — Sigstore-verified binary upgrade driven by the manager's
  `upgrade_binary` command. See [upgrade.md](upgrade.md).
- `observability` — structured-JSON log shipper for SIEM / NMS pickup,
  alongside the manager event stream and Prometheus. See
  [configuration-guide.md](configuration-guide.md).
- `monitor` — the node's own dashboard on its own listener
  (`monitor/server.rs`): the HTML page plus `/api/stats`, `/api/health`,
  `/api/thumbnail/*`, `/api/tunnels` and `/api/ws`. Prometheus `/metrics`
  is **not** here — that route is registered in `api::server`.

`util` and `srt` are leaf helpers used by `engine` and `tunnel`.

## Audio gateway pipeline (`engine::audio_transcode`, `engine::audio_302m`)

Two engine modules implement Bilbycast's audio gateway feature set,
inserted between the broadcast channel and the per-output send loop:

```
broadcast::channel<RtpPacket> (per flow)
        │
        │  per-output subscribe
        ▼
┌─────────────────────────────────────────────────────────┐
│ engine::audio_transcode::TranscodeStage (per output)    │
│   PcmDepacketizer → decode_pcm_be (BE PCM → planar f32) │
│     → apply_channel_matrix (IS-08 watch::Receiver       │
│       sampled per packet, single atomic load)           │
│     → rubato SRC (SincFixedIn or FastFixedIn)           │
│     → encode_pcm_be (planar f32 → BE PCM with TPDF)     │
│     → PcmPacketizer (RTP framing at target packet time) │
│   stats: TranscodeStats { input_packets, output_packets │
│          dropped, format_resets, last_latency_us }      │
└────────┬────────────────────────────────────────────────┘
         │
         ▼
  ┌─────────────────────────┐
  │ output backend          │
  │  • st2110_30 / -31 RTP  │  → byte-identical RTP send (Red + Blue)
  │  • rtp_audio RTP        │
  │  • engine::audio_302m   │  → S302mPacketizer (302M bit packing)
  │       S302mOutputPipe   │     → TsMuxer (BSSD reg descriptor in PMT)
  │                         │       → 7×188 byte chunk bundling
  │                         │         → SRT / UDP / RTP-MP2T (PT 33)
  └─────────────────────────┘
```

Key invariants:

- **Lock-free hot path.** No `Mutex` is taken on per-packet processing
  inside `TranscodeStage` or `S302mOutputPipeline`. All counters are
  `AtomicU64`. The IS-08 `watch::Receiver::has_changed()` check is a
  single atomic load; the per-output channel matrix is cached and only
  recomputed when an IS-08 activation arrives (typically operator
  action, never per packet).
- **No back-pressure on the input task.** When the transcoder can't
  keep up, it drops packets via `TranscodeStats::dropped` rather than
  signaling backpressure to upstream. Same rule as every other output
  in the codebase.
- **Passthrough is free.** When a flow's outputs don't set a `transcode`
  block, no `TranscodeStage` is constructed and the existing
  byte-identical passthrough path runs unchanged. The stage is purely
  opt-in per output.
- **Compressed-audio outputs share the same transcoder.** On RTMP, HLS,
  WebRTC, and the TS-carrying SRT / UDP / RTP / RIST outputs, a slim
  planar-f32-only variant — `engine::audio_transcode::PlanarAudioTranscoder`
  — sits between the AAC decoder and the target encoder inside the
  `audio_encode` pipeline (see `ts_audio_replace.rs`, `output_rtmp.rs`,
  `output_hls.rs`, `output_webrtc.rs`). It reuses `ChannelMatrix`,
  `apply_channel_matrix`, `expand_preset`, and rubato SRC, but skips the
  RTP PCM wire encoding (encoders accept f32 directly) and skips
  bit-depth / dither (irrelevant for compressed codecs). Same fast-paths
  — empty block is a full passthrough, identity matrix skips the
  mul, rate match skips rubato.
- **SMPTE 302M bit packing matches ffmpeg.** `S302mPacketizer` and
  `S302mDepacketizer` follow ffmpeg's `libavcodec/s302menc.c` /
  `s302mdec.c` byte-for-byte; round trips are sample-exact at 16-bit
  and within ±1 LSB at 24-bit (verified by 11 unit tests in
  `engine::audio_302m::tests`).

For the operator-facing description, configuration syntax, presets,
and worked use cases, see the [Audio Gateway Guide](audio-gateway.md).

## Configuration Model: Independent Inputs/Outputs

Config version 2 separates inputs, outputs, and flows into three independent
top-level arrays. Inputs and outputs are standalone entities with stable IDs;
flows connect one or more inputs (one active at a time) to N outputs by reference (`input_ids` + `output_ids`).

```
  config.json (version 2)
  ┌──────────────────────────────────────────────���───────┐
  │  "inputs": [                                         │
  │    { "id": "srt-in",  "type": "srt", ... }           │
  │    { "id": "bars-in", "type": "test_pattern", ... }  │
  │    { "id": "sdi-in",  "type": "sdi", ... }           │
  │  ]                                                   │
  │                                                      │
  │  "outputs": [                                        │
  │    { "id": "udp-out",  "type": "udp", ... }          │
  │    { "id": "cmaf-out", "type": "cmaf", ... }         │
  │    { "id": "disp-out", "type": "display", ... }      │
  │  ]                                                   │
  │                                                      │
  │  "flows": [                                          │
  │    { "id": "flow-1",                                 │
  │      "input_ids": ["srt-in"],      ◄── reference      │
  │      "output_ids": ["rtp-out", "rtmp-out"] }         │
  │  ]                                                   │
  └──────────────────────────────────────────────────────┘
```

**Resolution boundary:** `AppConfig::resolve_flow()` dereferences the IDs
into a `ResolvedFlow` containing the full `InputDefinition` and
`Vec<OutputConfig>`. The engine only ever sees `ResolvedFlow` — the
reference-resolution boundary lives in the API/config layer, not the engine.

**Assignment constraints:**
- An input can only be assigned to one flow at a time.
- An output can only be assigned to one flow at a time.
- Unassigned inputs/outputs are configured but not running.

**REST API surface:**
- `GET/POST /api/v1/inputs`, `GET/PUT/DELETE /api/v1/inputs/{id}`
- `GET/POST /api/v1/outputs`, `GET/PUT/DELETE /api/v1/outputs/{id}`
- Flows reference inputs/outputs by ID; `add_output` and `remove_output`
  assign/unassign existing outputs rather than creating inline definitions.

## Adding New Input/Output Types

Current pattern requires changes in these locations:

| Step | File | Change |
|------|------|--------|
| 1 | `src/config/models.rs` | Add variant to `InputConfig` or `OutputConfig` enum |
| 2 | `src/config/validation.rs` | Add validation rules for the new variant |
| 3 | `src/config/secrets.rs` | Add secret fields to `InputSecrets`/`OutputSecrets`, update `extract_from`/`merge_into`/`strip_secrets`/`has_secrets` |
| 4 | `src/engine/input_xxx.rs` or `output_xxx.rs` | Create the new task module |
| 5 | `src/engine/mod.rs` | Declare `pub mod` |
| 6 | `src/engine/flow.rs` | Add `match` arm in `start()` or `start_output()` |
| 7 | `src/engine/flow.rs` | Add config metadata extraction |

The spawn function signature convention — this four-parameter prefix, in this
order:
```rust
pub fn spawn_xxx_output(
    config: XxxOutputConfig,
    broadcast_tx: &broadcast::Sender<RtpPacket>,
    output_stats: Arc<OutputStatsAccumulator>,
    cancel: CancellationToken,
) -> JoinHandle<()>
```

There is no fixed arity beyond that prefix: the output spawn functions run
from 4 to 8 parameters, each appending the plumbing it actually needs.
`spawn_st2110_40_output` is the minimum (the prefix alone);
`spawn_udp_output`, `spawn_rist_output`, `spawn_display_output` and
`spawn_webrtc_output` are the widest at eight;
`spawn_srt_output` packs its extras into a single `SrtOutputCtx` struct
rather than growing the list. The two near-universal extras are
`flow_id: String` and an event sender —
`event_sender: EventSender`, spelled `events` on the UDP path and carried
inside `SrtOutputCtx` on SRT. The pacing pair
`frame_rate_rx: Option<watch::Receiver<Option<f64>>>` and
`active_input_rx: watch::Receiver<String>` reaches only the three wire-paced
TS outputs (`udp`, `rtp`, `rist`); no output takes the flow's
`AvSyncPacer` — the transcode chains read no clock (2026-09);
`input_format: Option<InputFormat>` only
the four that need the upstream audio shape (`udp`, `rtp_audio`,
`st2110_30`, `st2110_31`). Take an event sender unless the output will never
raise an operational event — `spawn_rtp_audio_output` and the
`spawn_st2110_30/31/40_output` trio are the only ones that take none, and
without it the output is event-silent, which is invisible until an operator
asks why a failure never reached the manager.

## Cross-node egress alignment (`epoch_lock`)

An `epoch_lock` block on a UDP or RTP output (`EpochLockConfig`,
`src/config/models.rs`) moves that output's release instant off "as soon as
the pipeline hands it over" and onto a wall-clock target derived from the
datagram's own PCR — `engine::epoch_lock` inverts the PCR → wall mapping,
`engine::wire_emit` schedules the release at `that instant + egress_offset`.
Two edges forwarding the same feed then emit it together, giving a
downstream switcher a clean **cut** (not a seamless 2022-7 merge — RTP
sequence numbers stay per-node counters).

The scope is narrow and `validate_flow_epoch_lock` (`src/config/validation.rs`)
**refuses the config** rather than degrading quietly: exactly one input, no
`assembly`, no `video_encode` / `audio_encode` / `transcode` on the locked
output, no `cbr_pad_to_kbps`, an explicit `egress_pacing: "pcr"`, an
unambiguous PCR PID, `egress_offset_ms` within 150–800 ms, and every input
either `bonded` or `passthrough_clock: true` — so alignment and PCR/PTS
regeneration are mutually exclusive. The shared `source_anchor` is minted by
the manager, not by the node; without it the emitter falls back to the
closed-form UNIX-epoch inversion, which only aligns when the source is itself
epoch-locked. The capability bit is `epoch_lock`; an edge that lacks it
ignores the field silently, which looks exactly like success.

Arithmetic and the alignment-group workflow: [clocking.md](clocking.md).

## PID bus (Flow Assembly — SPTS / MPTS synthesis)

When a flow's `FlowConfig.assembly` selects `spts` or `mpts`, the flow no longer forwards the active input's bytes. Instead, a parallel ES-level data plane builds a fresh MPEG-TS from elementary streams pulled off **any of the flow's inputs** and publishes it onto the same broadcast channel every existing output subscribes to — so UDP, RTP (with / without 2022-1 FEC, 2022-7), SRT (incl. bonded / 2022-7), RIST (incl. ARQ), RTMP, HLS, CMAF, WebRTC all consume the assembled TS unchanged.

```
  Input A (TS)                                  NodeEsBus (keyed by (input_id, source_pid))
    ├── forwarder → broadcast_tx                 ┌──────────────────────────────────────────┐
    └── TsEsDemuxer ──────────publishes──────────►  (A, 0x100) → broadcast<EsPacket>          │
                                                │  (A, 0x101) → broadcast<EsPacket>          │
                                                │  ...                                       │
  Input B (TS)                                  │                                            │
    ├── forwarder → broadcast_tx ─► SUPPRESSED  │                                            │
    └── TsEsDemuxer ──────────publishes──────────►  (B, 0x100) → broadcast<EsPacket>          │
                                                │  (B, 0x101) → broadcast<EsPacket>          │
                                                └──────────────────────────────────────────┘
  Input C (ST 2110-30 + audio_encode=aac_lc)                │
    └── input_pcm_encode (decoded-ES cache) ────────────────┘
                                                            │
                                                            ▼
                                          ┌──────────────────────────────────┐
                                          │ ts_assembler (spawn_spts_assembler)
                                          │ ─────────────────────────────────
                                          │ fan-in per slot via broadcast::Receiver
                                          │ rewrite PID → out_pid (+ CC stamp)
                                          │ bundle 7 × 188 B = 1316 B RTP packet
                                          │ synthesise PAT + PMT(s) @ 100 ms
                                          │ per-program PCR byte-for-byte
                                          │ PAT/PMT version_number bumps (mod 32)
                                          └──────────────────────────────────┘
                                                            │
                                                            ▼
                                                 broadcast::Sender<RtpPacket>
                                                            │
                            ┌───────────────────────────────┼───────────────────────────────┐
                            ▼                               ▼                               ▼
                         UDP output                      SRT output                      RTMP output
                      (passthrough TS)                 (passthrough TS)            (re-mux via TsDemuxer)
```

The runtime never forwards the inputs' original TS bytes directly onto `broadcast_tx` when the flow is assembled — it publishes each input's ES onto the bus and lets the assembler drive the flow broadcast channel.

### Per-ES bus primitives (`engine/ts_es_bus.rs`)

- **`EsPacket`** — one 188-byte TS packet (source bytes untouched) + `source_pid`, PMT `stream_type`, PUSI flag, `has_pcr`, extracted 27 MHz PCR value (when present), and the upstream `recv_time_us`. The source CC stays in-band for the assembler to rewrite.
- **`NodeEsBus`** — node-wide `DashMap<(input_id, source_pid), broadcast::Sender<EsPacket>>`. Lazily creates the channel on first observation of a PID; channel capacity is stream-type aware (see `bus_capacity_for_stream_type` — 8192 slots for video, 1024 for audio/data, 512 for SCTE-35). Slow consumers see `RecvError::Lagged(n)` and drop — no cascade backpressure. PAT / PMT / NULL-PID packets are not published, save the PCR of a PMT PID its PMT names as the PCR PID, which goes out alone in an adaptation-field-only packet. **Publication is bounded per input by the demuxer**: at most 256 distinct PIDs, of which at most 32 may be undeclared at once — announced by no PSI table: the PAT declares the PMT PIDs, a PMT its ES and its PCR PID (a PID carrying the PCR alone is in no ES loop), and a PID counted before the PSI was read stops counting once it is declared (`TsEsDemuxer::declare`; up to 0.118.0 the count never went down and a PCR-only PID was never declared, so an MPTS whose first packets spent the 32 had its PCR PIDs refused for the life of the input). A breach drops that PID and every further new PID, and raises a latched Warning `pid_bus_pid_cap_reached`. The guard exists because a stream that is not 188-byte-aligned walks the PID space — a 204-byte Reed-Solomon capture read with a 188-byte stride yields hundreds of bogus PIDs — and would otherwise mint a permanent ring per bogus PID in a map with no eviction path. It is a cap and deliberately **not** a "publish only PMT-declared PIDs" rule: `ingest_pmt` parses only the first TS packet of a PMT section, so a multi-packet PMT's tail entries never reach `stream_types`, and a whitelist would silently drop those ES.
- **`TsEsDemuxer`** — the per-input bridge. Parses the input's TS, maintains a per-input PSI catalogue via `ts_psi_catalog` (Phase 2), and publishes every ES packet onto its bus key. One demuxer per input; active whenever the flow is assembled. It keeps its own per-PID `Sender` cache so the shared `NodeEsBus` map is touched once per PID rather than once per packet, and it caches **positive resolutions only** — the cap is checked before the cache is written, so a PID refused during the pre-PMT window is re-evaluated on its next packet rather than being negatively cached.

### Decoded-ES cache for non-TS audio (`engine/input_pcm_encode.rs`)

PCM / AES3-transparent inputs (ST 2110-30, ST 2110-31, `rtp_audio`) become TS carriers when the operator sets `audio_encode` on the input. The input task runs AAC-LC / HE-AAC v1/v2 (fdk-aac) or SMPTE 302M wrapping over the PCM samples, wraps the encoded audio into a synthetic audio-only TS via the shared `TsMuxer`, and publishes onto the bus like any native-TS input. First-light runtime codecs: `aac_lc`, `he_aac_v1`, `he_aac_v2`, `s302m`. ST 2110-31 is valid only with `s302m` — its 337M sub-frames ride bit-for-bit.

### Pre-bus Hitless merger (`engine/ts_es_hitless.rs`)

A `SlotSource::Hitless { primary, backup }` spawns a merger task that subscribes to both legs on the bus and republishes onto a synthetic `hitless:{flow_id}:{generation}:{uid}` bus key the assembler's slot then points at. The generation is counted node-wide per run of the flow (`ts_es_hitless::hitless_scope`, taken once in `FlowRuntime::start`), so a restarted flow's merger never publishes onto, nor its swaps release, a channel of the run before. The default strategy is **primary-preference with a stall timer** (`stall_ms`, 200 ms by default): primary packets forward verbatim; no primary for the stall window → flip to backup; primary traffic resumes → switch back. `mode: seq_aware` instead runs SMPTE 2022-7 dedup + gap-fill on `EsPacket.upstream_seq`: the upstream datagram's sequence number (stamped by `input_rtp` / `input_rist`, and lost by a packet through an ingress transcode or post-process stage — validation refuses a seq-aware leg that would reach the bus without it, `hitless_seq_aware_leg_unsequenced`, and a merger that meets one regardless falls back to the primary-preference stall timer for the rest of its life, held on the flow's health as a Warning of that code) and the packet's index among that datagram's packets of its PID (counted by `TsEsDemuxer`). The index is what tells apart the several TS packets of a video PID one datagram carries, which share its sequence number. `redundancy::merger::HitlessRunMerger` keeps a `HitlessMerger` over the sequence numbers, with its gap-fill window of `reorder_window`, and beside each window slot the index of the next packet of that datagram to forward: a packet is forwarded when it is that one, from either leg, so each is forwarded once and in order within its datagram, and a datagram a leg lost or cut short (its bus channel lagged) is completed from the other. With `path_differential_ms` the same merge runs behind the hold of `BufferedHitlessMerger::with_runs`, keyed by `(sequence number, index)`. Either merger's stale time — how long it accepts nothing before a packet too far behind, from a leg whose sequence broke, re-anchors it — is a second past how far the legs lag each other by configuration (`PendingHitlessSlot::leg_lag`, a `ts_es_hitless::LegLag`: the difference of the legs' `ts_es_hitless::leg_receive_hold` as each leg's input last started with it, whichever flow owns it — `ts_es_hitless::LegHoldRegistry` on the `FlowManager`, published at every input spawn and seeded from the node config (`ts_es_hitless::LegHolds`) for an input that has not run — followed by the running merger as the inputs start again, so an edit to a hosted leg's input reaches the slot's merger when its host flow applies it, and compared equal in a plan swap, which never restarts a merger for it), behind a hold that and the hold together (the hold budgets the legs' networks, on top of the lag their configuration sets), so a leg that only lags is never taken for a moved stream while it is still a window behind. Each leg must be `Pid`: the routes that write an assembly refuse an `Essence` leg (`config::validation::AssemblyRefusal`, `pid_bus_hitless_leg_not_pid`), and `build_assembly_plan` refuses, at its flow's start, one a `config.json` already holds; nested Hitless is rejected at config-save time.

### Operator-driven Switch slot

A `SlotSource::Switch { legs, initial_input_id }` spawns one fan-in per input it has a leg on — the first leg on each input, in the order of `legs` (`AssemblySlot::forwarding_legs`), all subscribed to the bus concurrently (warm) so cutover is instant — but the assembler's main `select!` loop drops packets whose leg `input_id` doesn't match the slot's currently-active leg pointer. A Take names an input, not a leg, so a second leg on one input never goes out: the write routes refuse one (`AssemblyRefusal`, `pid_bus_switch_legs_share_input`), and a plan `config.json` already holds with one raises a Warning of that code at the assembler's start and at a swap that brings the slot (`warn_legs_sharing_input`). Up to 0.119.0 each leg had a fan-in, and every leg on the active input went out onto the one `out_pid`. The pointer flips on `PlanCommand::SwitchActiveInput { new_input_id, catalog, splice_mode_override, reply }`, which `FlowManager::switch_active_input` sends for an assembled flow before it moves the flow's active-input watch, waiting at most 3 s (`ASSEMBLER_ACK_TIMEOUT`) for room in the queue and for the assembler's answer (`take_on_assembler`): the watch moves, and a caller saves the `active` flags, only for a Take the assembler made. The assembler judges the Take first and refuses it whole, nothing moved, where a slot it would move has a leg whose input's PMT — `catalog`, the input's PSI catalogue, which the Take brings — gives it another codec than the slot's PMT names (`take_codec_mismatches` / `carries_codec_of`, Warning `pid_bus_take_stream_type_mismatch`, answered as a `TakeRefused` of that code). With no answer in 3 s the caller stops waiting, and the assembler, which answers before it moves anything, makes no Take (`take_unanswered`, Warning `pid_bus_assembler_unresponsive`, `awaiting: "take"`). Up to 0.119.0 the Take was `try_send`ed after the watch had moved, and a full queue dropped it. On flip, the assembler bumps the affected program's `PMT.version_number` (mod 32, monotonic — same discipline as `ReplacePlan`), arms `pending_di_for_out_pid[out_pid] = true` so the next PCR-bearing packet on that `out_pid` carries the discontinuity indicator, and emits a fresh PSI burst. CC stays monotonic on `out_pid` because only the active leg writes packets through the rewriter; receivers re-anchor STC on the DI=1 PCR without re-tuning. The plumbing is per-out-PID, so a switch on slot X doesn't false-trigger DI on a sibling slot Y; the prior global `pending_di_on_pcr` flag was replaced by a `HashMap<u16, bool>` keyed by `out_pid` for exactly this reason. Restart-persistence rides on `flow.active_input_id` (already round-tripped by passthrough mode) — `build_assembly_plan` reads it on bring-up and seeds the slot's active leg from whichever leg matches, falling back silently to the slot's declared `initial_input_id` if the saved input is no longer in the leg list.

The legs may be on different master clocks: they never play together. `check_assembly_clock_compatibility` judges the pairs of inputs two slots of one program can be on at once — the pair they start on, and what a Take leaves, which moves the slots with a leg on its input and no others — at flow start and on every plan swap (`pid_bus_master_clock_mismatch`). The clock of a Hitless slot or of another flow's input is not known, only that it is one, so beside either no Switch slot may change clock. A Take between clocks is a cut whatever its `splice_mode`, since the PTS a splice compares mean nothing across two clocks, and it holds the program until the first PCR of the new leg on the slot that carries its PCR: the assembled output's one clock anchor follows that slot's PCR, and a PES ahead of it would be stamped on the old leg's clock. Where the input's PMT names no PCR PID for that leg (`pcr_not_to_come`), no PCR is to come: a cut to it — a Take, or a PES-aligned splice's commit or fall-back — holds nothing and ends a hold for the leg before, and the program goes out without a PCR (`pid_bus_program_no_pcr`); up to 0.119.0 such a Take held it off air until the next Take or swap. While a PES-aligned splice is pending, a packet of the old leg that the splice drops, on the slot that carries the program's PCR, still sends its PCR, alone, as an adaptation-field-only packet (`pcr_only_packet`), so the `PCR_PID` stays on the old leg's clock up to the commit, whose first PCR of the new leg carries the discontinuity; up to 0.119.0, where the old leg carried the PCR in the slot's own packets, it carried none for the whole wait, up to the splice budget (a PCR fed from a PID of its own, which no leg gating holds back, went on as it does).

`SwitchLeg` is a flat enum (`Pid` or `Essence`) — Switch nested inside Hitless and Switch nested inside another Switch are both type-system rejected. Essence legs of a Switch slot resolve through the same PSI-catalogue path as top-level `SlotSource::Essence` slots; `PendingEssenceSlot.leg_idx = Some(li)` tells the resolver to patch `slot.switch_legs[li]` (and refresh `slot.source` if the patched leg is the active one) instead of the slot's top-level `source`.

### Assembler (`engine/ts_assembler.rs`)

- **Subscribe**: one fan-in task per slot, each draining a `broadcast::Receiver<EsPacket>` and forwarding into a single `mpsc` queue, under its index. Slow fan-in loses packets at the bus edge, not in mpsc backpressure — keeps the no-cascade invariant.
- **Egress**: one `select!` loop rewrites each 188-byte packet's PID to the configured `out_pid`, stamps a per-out-PID monotonic CC, and batches seven packets into a 1316-byte RTP bundle that gets published to `broadcast_tx`. One `BytesMut::with_capacity(1316)` allocation per bundle; zero per-TS-packet allocations.
- **PSI synthesis**: PAT + one PMT per program on a 100 ms cadence, with `mpeg2_crc32` for the CRC32 trailer. Each section goes out in one TS packet, which holds a `section_length` of 180: so at most 42 programs (`MAX_ASSEMBLED_PROGRAMS`) and 33 streams a program (`MAX_STREAMS_PER_PROGRAM`), with a stream's carried-through descriptors kept only while its PMT still fits. Every route that writes an assembly refuses one past either that it brings or changes (`pid_bus_psi_too_large`; an edit that leaves a held one as it is is taken); `build_assembly_plan` refuses to start one a `config.json` already holds, the rest of the node starting; and `build_pat` / `build_pmt` return `PsiTooLarge` rather than write past the packet, so no plan reaches the assembler thread that would panic it. A 10 ms safety-net flush keeps partially-filled bundles shipping during sparse audio-only / keyframe-gap periods.
- **Versioning**: `PAT.version_number` bumps (mod 32, monotonic) when the program list changes; each program's `PMT.version_number` bumps when its slot composition, `pcr_source`, number or PMT PID changes, to the one after the last sent for its number and the last sent on its PID (`PmtVersions`). Same monotonic-counter pattern as `TsContinuityFixer` — avoids the phantom-version collision the passthrough switcher already had to solve.
- **State**: everything kept of a slot is keyed by its `out_pid` — the leg a Switch slot is on, a splice pending in it, the PTS and codec parameters the next splice is measured against, the discontinuity due on its next PCR, its CC, its liveness, its copied descriptors and its corrected `stream_type`. Validation makes `out_pid` unique in the transport stream, and different from every `pmt_pid`, on every route a plan comes in by. It does so within one plan: a swap may hand an `out_pid`, a `pmt_pid` or a program number to another program, so a swap pairs the programs of the two plans first (`programs_before`: the same slots, else the same number, else a shared `out_pid`, else the only program of each).
- **Hot-swap**: `PlanCommand::ReplacePlan { plan }` via an mpsc channel. The handler diffs old vs new, keeps every fan-in whose source the new plan reads (a slot its own first, since two slots on one source are not at one place in it), spawns one for each other source, cancels the rest, bumps PMT versions accordingly, and emits a fresh PSI burst immediately so receivers never see ES bytes on an unknown PID. What the cancelled fan-ins had queued goes out before the swap, on the plan it was for; a packet one of them still sends is dropped. What the swap does not edit keeps its state, wherever the plan has it now.
- **Hold**: a program moved to another clock waits for the first PCR of its new leg on the slot that carries its PCR (`PcrHold`). A Take's holds the whole program until that PCR (nothing is held where the leg's input has none by its PMT, above). A plan swap's, where the PCR moves between two inputs not known to share a clock, withholds the slots the swap takes to another clock or adds, while one that stays on its clock, as far from the last PCR as it was, plays on (a Hitless slot with the legs it had, or with the leg its merger forwards, `slot_on_air`, still on that clock: a new merger's is its primary). Where the input's catalogue has no PCR for it (`PcrCarriage::Nowhere`: the PMTs that list the slot's PID name no PCR PID), nothing is held and `pid_bus_swap_no_pcr` is raised at once. Elsewhere the hold ends 2 s after the first packet it withheld, with that event: without an end it would leave those slots off air for good. A hold whose leg's catalogue comes to say `Nowhere` later — read on a PSI tick, the PMT of an input that was not running at the Take or swap, or one that changed — ends then, a swap's with `pid_bus_swap_no_pcr` and a Take's with no event. A Take's hold for a PMT that names a PCR PID that never carries one still has no end (`pid_bus_take_no_pcr` after 2 s).
- **PCR on a PID of its own**: many broadcast muxes carry the PCR on a PID no slot reads (`pcr_source` must name a slot's PID, or an input an Essence slot reads, which is then remapped to a slot on that input). The `PCR_PID` of the program's PMT is the out_pid of the slot that reads `pcr_source`, as ever. For each input that slot can play (each input a Switch slot has a leg on, by its first leg there) the assembler reads that input's catalogue (`pcr_carriage`): where the PMT that lists the slot's PID names another PID as its PCR PID (the lowest-numbered such program, should the PID be in several), it subscribes that PID as well (a PCR feed, `sync_pcr_feeds`) and sends each of its PCRs, with its `discontinuity_indicator` and nothing else of the packet, as an adaptation-field-only packet on the PCR slot's out_pid, stamped with that slot's last payload CC — while that input is on air on the slot (`slot_on_air`), so a Take or a PES-aligned commit moves the program's clock with it and the new leg's first fed PCR ends the hold and takes the slot's discontinuity. A feed yields to PCRs in the slot's own packets: an input's goes out only once that input's packets on the slot, read on air or not, have carried none for 200 ms (`PCR_FEED_YIELDS`, `PcrWatch::own_pcr`), so a source that has the PCR on the slot's PID as well goes out as it did, not with two PCR sequences interleaved on one PID (two fan-ins reach the assembler in no set order). The one exception is the first PCR after a swap that subscribes the slot and the feed at once: it may be the feed's, the slot's own taking over from their first, a step of at most the two fan-ins' skew. The yield gets one input wrong: one an input-host flow owns with its muxer-mode clock rewriter running (no `passthrough_clock: true`). `TsPtsRewriter` regenerates the PCR only on the PCR PIDs its PMTs name (`is_pcr_pid`) and moves the PES timestamps of every PID it has learned, so the PCRs a source also carries on the slot's PID reach the bus on the source clock under timestamps on the master clock, and the yield sends those, as the slot alone did up to 0.118.0; the configuration guide has the operator set `passthrough_clock: true` on such an input. The feed is not made the authority over the slot's own PCRs (strip them on the PCR `out_pid`, feed always), which would put that input right without it, because that would change the program of every source whose slot's own PCRs are right. Its fan-in hands the assembler the packets that carry a PCR alone (`slot_fanin`'s `pcr_only`), so a PCR riding a video the program does not carry costs the queue the slots share nothing. The feeds are reconciled at start, by every plan swap (which keeps those it still wants at their place in their source, outside `reuse_fanins`) and on every PSI tick, which is how a catalogue that comes late or changes its PCR PID is followed — the catalogue the assembler was handed at its start or last swap, or since by `PlanCommand::Catalog`: an input that restarts gets a new one (`FlowManager::unregister_input_publisher` drops the store, `register_input_publisher` makes another), which reaches the assembler as the input comes back — another flow's input through `FlowRuntime::take_foreign_demuxers`, an input that joins the running flow, or an edited one swapped back in, through `FlowRuntime::add_input`, each sent without waiting, so with no room in the queue it waits for the next Take or swap that carries it — and a Take brings its input's (`SwitchActiveInput.catalog`), in the command the Take waits up to 3 s to queue; up to 0.119.0 the assembler read a new one only at its next swap or restart, a feed following the PMT read before; a fed packet is no ES of the slot (`pid_bus_slot_stalled` still judges the slot's own). Nothing changes where the PMT has the PCR on the slot's PID, or has not been read, and the PAT and PMT are the same either way, so the 42-program / 33-stream PSI limits are untouched. Up to 0.118.0 such a program went out with no PCR at all (edge#233).
- **No PCR on air**: a program whose ES goes out while its `PCR_PID` carries no PCR is reported by the 1 s scan once it has lasted 1 s, judged only by a scan that follows one that saw the program's ES go out too (`PcrWatch::es_flowed`: ES that comes back after none went out has its first PCR a moment behind its first packet, and a scan between the two is no silence) (`PcrWatch`; Warning `pid_bus_program_no_pcr`, naming where its input has the PCR by its PMT), once an episode, and cleared at the next PCR there (Info `pid_bus_program_pcr_restored`); not while a hold waits for one, which has events of its own. The assembled output's clock rewriter (`TsPtsRewriter`, muxer mode) reports its source-clock fallbacks (`clock_rewrite_no_pcr`, `clock_rewrite_pmt_not_learned`) against the flow (`set_flow_event_sink`); up to 0.118.0 it had no event sink, and said so only to the log.

### Per-ES analyser (`engine/ts_es_analysis.rs`)

One lightweight task per bus key maintains a `PerEsAccumulator` on `FlowStatsAccumulator.per_es_stats`. Tracks packets, bytes, rolling 1 Hz bitrate, CC errors, PCR discontinuities (100 ms threshold matching flow-level TR-101290), and last-seen `stream_type`. Snapshot path annotates each entry with its current `out_pid` from `FlowStatsAccumulator.pid_routing` (refreshed on every plan change) so operators can pivot off the egress PID. Shipped on `FlowStats.per_es[]`.

### Output-side PCR accuracy sampler (`stats/pcr_trust.rs`)

Fixed-size rotating reservoir (4096 samples) on every UDP/RTP output's wire emitter (SRT, RIST, HLS and the other TS-carrying outputs are not sampled). On each successful send of a datagram carrying a PCR on the emitter's anchor PCR PID, the sampler records `|ΔPCR_µs − Δwall_µs|` — so an MPTS output's figure covers one program — then exposes exact percentiles (p50 / p95 / p99 / max) on snapshot. Sample-skip rule: Δ > 500 ms on either side discards and resets state (filters startup jitter, keyframe gaps, restarts, 33-bit wrap). Wired from `engine/wire_emit.rs`, the release path of every UDP/RTP output, in every pacing mode. Flow-level rollup on `FlowStats.pcr_trust_flow` aggregates across outputs. `engine/av_quality_watch.rs` watches it on forward-paced outputs that re-encode video (Warning `egress_pcr_accuracy_exceeded` above 30 ms p99).

### Runtime plumbing (`engine/flow.rs`)

- `FlowRuntime::start` builds the initial `AssemblyPlan` via `build_assembly_plan()` — enforces input-side TS-eligibility, resolves `Essence` slots against each input's PSI catalogue, wires Hitless mergers, cross-checks PCR sources against program slots, and fails the flow bring-up with a specific `pid_bus_*` error code (shipped as a Critical event with structured `details`) when anything is unresolvable.
- `FlowRuntime::begin_assembly_swap` → `AssemblySwap::replace` handles the `UpdateFlowAssembly` WS command (and the `PUT /api/v1/flows/{id}/assembly` REST mirror). Re-runs the validator + essence resolver on the incoming plan, brings the Hitless mergers in line with it (`ts_es_hitless::HitlessMergers::apply`: a slot the swap leaves alone, known by its `out_pid` wherever the plan has it, or whose `out_pid` alone it changes, keeps its running merger, its bus key and its forwarding-leg flag, a slot changed on the primary input it had gets a new one on its key, once the old is stopped and awaited, every other slot a new one on a new key, which the plan before does not read; the merger such a slot had on another primary, like a dropped slot's, runs until the assembler acknowledges the new plan, so that the plan before plays on — one publisher per `hitless:{flow_id}:{generation}:{uid}` key), sends `PlanCommand::ReplacePlan` to the assembler, and the handler persists the new assembly to `config.json` only once the swap has gone through — through `AssemblySwap::record`, under the config write lock, which refuses (`pid_bus_assembly_swap_superseded`) a swap whose runtime is no longer the flow's or has been cancelled, since a restart that replaced it mid-swap persists its own plan after replacing it. Each wait on the assembler — for room in its queue (taken before the mergers change), then for its acknowledgement — is bounded at 3 s (`ASSEMBLER_ACK_TIMEOUT`), past which a Warning `pid_bus_assembler_unresponsive` is raised and the swap fails. No room in the queue refuses it with nothing changed, under that code. No acknowledgement leaves it standing unconfirmed (`SwapOutcome::Unconfirmed`, code `pid_bus_assembly_unconfirmed`): the mergers already run the new plan and the stalled assembler holds it, to put on air when it resumes, and nothing withdraws it, so `current_assembly` records it and the handler saves it through `AssemblySwap::record` before reporting the error — a re-send of the old plan is then a swap back, not a no-op answered while the new plan goes on air. The mergers of the slots dropped or taken to another primary stop; their bus channels are kept for the flow's stop to release, since a stalled assembler's fan-ins may still read them. The REST swap runs on a task of its own, as a WS command does, so a client that closes its connection does not drop it part-way, on air and unsaved. The handler's no-op check (`AssemblySwap::runs`), the swap and the persist all run under the flow's merger lock, so two swaps at once — one over REST, one over the WebSocket — run one after the other and `config.json` always names the plan that runs (lock order: mergers, `current_assembly`, node config; nothing takes the config lock and then the mergers'). Transitions across the passthrough boundary (passthrough ↔ assembled) are rejected — those need a full `UpdateFlow` because the plumbing on the flow changes (bus + assembler spawn vs. direct broadcast).

**Production-safety invariant.** Flows without an `assembly` block — or with `assembly.kind = passthrough` — run exactly as before. Assembled flows fail loudly with a Critical `pid_bus_*` event on any unresolvable state; no silent misbehaviour.

### Input-host flows

A flow with `output_ids: []` and `input_ids: [...]` is an **input-host flow** — it owns the input lifecycle, runs media analysis / thumbnail / recording on it, and exposes its elementary streams to sibling flows via the Node Bus Matrix. The engine has no special code path for it: `engine::flow.rs` validates `output_ids` for format / uniqueness only (no non-empty check), and `for out in &flow.outputs` is a tolerant iteration over `vec![]`. Sibling flows reference the host's input through their own `assembly` slots. The host, a passthrough flow, runs no demuxer, so each assembled flow holds the input's node-wide `TsEsDemuxer` while its plan reads the input (`FlowRuntime::foreign_demuxers`): taken at the flow's start and by every plan swap that brings the input, before the plan reaches the assembler; let go by the swap whose plan no longer reads it, once that plan is on air (an unconfirmed swap keeps it, the stalled assembler still running the plan before, for the next swap or the stop to let go), and by the flow's stop. A Switch slot's legs and a Hitless slot's two legs are held alike (the Hitless slot's own source is its merger's bus key, which no input publishes); a Take moves nothing. `FlowManager::acquire_demuxer` refcounts the demuxer per input id, so one serves every flow that reads the input, and the last to let go stops it. An input whose host is not running is skipped, and so is a held demuxer that has stopped, the host having stopped or restarted; the flow takes it as soon as the host starts the input, and every swap tries again (see **Lifecycle dependency**). Up to 0.118.0 only a start took these, and not for a Hitless slot's legs, so a plan swapped onto an input-host flow's input — a Node Bus Swap, a `bus_route`, the assembly REST / WS edit — stayed dark (edge#232). The PSI catalogue is shared via `FlowManager::psi_catalog_for_input` (Phase 2.2b).

The pattern is the operator-friendly answer to "share one input across multiple flows" without lifting input lifecycle out of `FlowRuntime` (Phase 2.2a, deferred). Trade-offs:

| Aspect | Standard flow | Input-host flow |
|---|---|---|
| `output_ids` | ≥ 1 | `[]` |
| `input_ids` | ≥ 1 | ≥ 1 |
| Owns input lifecycle | Yes | Yes |
| Runs analysis / thumbnail / recording | Yes | Yes |
| Exposes ES to siblings via Node Bus | Yes (concurrent OK) | Primary purpose |
| Stopping the flow drops siblings? | Only siblings referencing its inputs | Same — but more likely to have many |
| UI badge | (none) | `INPUT HOST` (purple) on flow card + master flows page + Node Bus Sources pane chip |

**Lifecycle dependency.** When the host flow is stopped, the input task is cancelled and stops publishing. Sibling flows referencing the host's input via assembly slots go silent, and each affected slot latches a Warning `pid_bus_slot_stalled` within ~5 s — `details = { error_code, flow_id, program_number, out_pid, input_id, source_pid, seconds_since_data }` — cleared by Info `pid_bus_slot_recovered` when packets resume. They resume by themselves when the host starts again, with no plan swap. The host, a passthrough flow, runs no demuxer, and the one each sibling holds ends with the input's publisher, which the restart replaces under a new generation (`FlowManager::register_input_publisher` cancels a demuxer built on an older one). A flow's stop, a hot removal of the input, or the unwind of a failed start takes out only the registration that flow made (`register_input_publisher` hands the flow its generation, `FlowRuntime::registered_publishers` keeps it, and `FlowManager::unregister_input_publisher` removes the entry only while it is still that registration), never one another flow has made since, taking the input on; up to 0.119.0 it took out whatever was registered, so a flow that let an input go after another had started it left the input with no publisher, and every consumer looking it up took it for not running (edge#244). As the input's runtime comes up, `FlowManager::input_publisher_started` has every other running flow take the input's demuxer again (`FlowRuntime::take_foreign_demuxers`, over the inputs its plan reads, `ForeignDemuxers::wanted`; `hold_foreign_demuxers` lets go of a held demuxer that has stopped — `DemuxerHandle::stopped` — and takes the live one) and hands its assembler the input's new PSI catalogue (`PlanCommand::Catalog`); a flow just created makes the same catch-up once it is registered (`take_foreign_demuxers(None)`), for a publisher that came up while it started. Boot, `PUT /api/v1/config`, `POST /api/v1/config/reload` and the WS `update_config` start the enabled flows hosts first (`AppConfig::flows_in_start_order`: `config.json` order, save that a flow owning an input another enabled flow's assembly reads starts ahead of that flow, one flow of a cycle first; `update_config` holds a flow's start back while another running flow still holds one of its inputs, or an input its assembly reads of another flow is still to be added or started there, as where the push moves the input from one flow to its new host — `HeldBack` in `manager/client.rs`, see [configuration-guide.md](configuration-guide.md#flow-configuration)), so a sibling's start finds the input running — an `Essence` slot on it resolves against its PMT, and a `pcr_source` on it is what the flow's PCR sampler subscribes to, at the start alone. A sibling still starts ahead of its host when the host is started later (`start_flow`, `create_flow`, `update_flow`, or enabled by a later whole-config push) or the two read each other's inputs; its slots on the host then come on air as the host starts. Up to 0.119.0 the slots stayed dark after a passthrough host's restart until the sibling's next plan swap that still read the input, or its restart, and at boot a sibling listed in `config.json` ahead of its host stayed dark the same way, flows starting in file order. A host that is itself an assembled flow runs the input's demuxer again at its restart, and its siblings' slots recover with no step. The `broadcast::Sender<EsPacket>` itself is **not** dropped: `NodeEsBus::channels` is append-only for input keys for the life of the node, so the sender outlives every producer. (The one key ever removed is a Hitless slot's merger output, `hitless:{flow_id}:{generation}:{uid}` — when its flow stops, after the flow's cancel, or when a plan swap drops the slot or takes its primary to another input, after the assembler acknowledges the new plan — so no fan-in still reads it. A channel a swap's merger takes after the flow's stop has released the rest is released at once (`HitlessOutputs::register`), and subscribing to a released key hands back a closed channel rather than minting a new one that nothing would release. A key is a merger's by its whole shape and PID 0 — `ts_es_hitless::is_hitless_bus_key` — so an input whose id merely starts with `hitless:` is an input key like any: judged on the prefix, a Pid slot on such an input subscribed before its first packet got the closed channel and stayed dark. A new input may not take the prefix (`config::validation::validate_new_input_id`, `input_id_reserved`); a whole config that holds one is warned of.) `slot_fanin`'s `RecvError::Closed` arm — and the Warning `pid_bus_slot_source_closed` it guards — is therefore a defensive tripwire that cannot fire in production; it is catalogued as such in [`events-and-alarms.md`](events-and-alarms.md). The bus channel re-arms by itself when the host restarts; what publishes on it, for a passthrough host, is the sibling's demuxer, taken again as above.

**One owner per input.** Validation enforces that an input ID is in at most one **enabled** flow's `input_ids` (`config/validation.rs`). Disabled flows are exempt — operators can stage alternative wiring on a disabled flow and toggle `enabled` to switch. Cross-flow input *references* happen via `assembly`, never via duplicating the ID into a second flow's `input_ids`.

**No schema field.** The "input-host" status is purely UI-derived from `output_ids.length === 0` (with `input_ids.length > 0` as a sanity gate). There is no `flow_kind` field on the wire; `WS_PROTOCOL_VERSION` is unchanged. Round-trip safe — adding outputs to a host flow flips it back to standard automatically.

## MPTS → SPTS program filtering

When an input carries an MPTS (Multi-Program Transport Stream) and an output wants only a single program, a per-output **program filter** runs between the broadcast receiver and the output's send path. Two implementations share the heavy lifting:

```
  MPTS input ──▶ broadcast channel ──▶ subscribe()
                                            │
                                            ▼
                                  ┌──────────────────┐
                                  │ program_filter   │    (only when program_number is set)
                                  │ ───────────────  │
                                  │ TS-native output │    TsProgramFilter: rewrites PAT,
                                  │ (UDP/RTP/SRT/HLS)│    drops non-target PMT/ES/PCR PIDs,
                                  │                  │    preserves RTP header on wrapped
                                  │                  │    packets. Output becomes SPTS.
                                  │                  │
                                  │ Re-muxing output │    TsDemuxer(target_program):
                                  │ (RTMP/WebRTC)    │    picks video/audio PIDs from the
                                  │                  │    selected program's PMT only.
                                  │                  │    Default = lowest program_number.
                                  └──────────────────┘
                                            │
                                            ▼
                                  protocol-specific send
```

- **TS-native path** (`engine/ts_program_filter.rs`): `TsProgramFilter` consumes raw 188-byte TS packets and emits only those belonging to the selected program. It reads the PAT to find the target's PMT PID, parses that PMT to derive the allowed-PID set (PMT + each ES PID + PCR PID), generates a fresh single-program PAT (using the existing `mpeg2_crc32` for the CRC32 trailer), and drops everything else. State persists across calls so PAT version bumps and programs coming/going mid-stream are handled.
- **Re-muxing path** (`engine/ts_demux.rs`): `TsDemuxer::new(target_program: Option<u16>)` honours the same selector. When `None`, it reads the PAT, sorts programs by `program_number`, and locks onto the lowest — a deterministic default that replaces the previous "first PMT seen" race. When `Some(N)`, non-target PMTs are ignored entirely. Each PMT of the locked program re-selects its video, audio and SCTE-35 PIDs: a stream a PMT update drops is let go (nothing more is demuxed off its PID, and its partial PES or section is discarded), and one a later PMT lists again is picked up afresh. Until 2026-10 a dropped stream's PID stayed selected, and whatever still came on it was demuxed as that stream. The video's cached parameter sets and stream type are kept until a video stream is picked up again, as across a codec change, for the replay export, which reads the type once a window is demuxed. A PMT version change of the locked program, or the program moving to another PMT PID, is a stream discontinuity (`DemuxedFrame::Discontinuity`), and the demuxer cuts there (edge#212): what each PID has in flight comes out ahead of it when provably whole and is dropped otherwise, and each PID's packets continuing a PES begun before it are dropped until its next PES start, so no access unit is made of two sources. It cannot tell an input switch from a PMT change the source makes itself, so the latter costs the same — usually one picture and one audio frame, in every output that reads the flow through the demuxer (RTMP, WebRTC, CMAF, display, SDI, thumbnails); on CMAF passthrough the video up to the source's next random-access point, on the display and SDI outputs up to its next keyframe, and in the thumbnails up to its next anchor (or, once that wait has run 10 s, an access unit carrying parameter sets), the ring cleared and the warm decoder dropped to open afresh there (`takes_after_discontinuity`), the last thumbnail staying up meanwhile and flagged `frozen` once it has stayed up 30 s; before edge#212 the demuxer carried on across it and lost nothing. A PMT announcing the table the source will apply next (`current_next_indicator` 0) is no change and is ignored, as ffmpeg's demuxer ignores it: read as the table's version beside the one in force, every repetition was cut. So is a PAT so announced: read as the PAT, one naming another PMT PID for the program moved the demuxer there and back at every repetition, a discontinuity each way. The other readers of PSI in the engine (the clock rewriter, the transcode and PID stages, the analysers, the media player's scans) likewise read the tables in force only. See [cmaf.md](cmaf.md#after-an-input-switch).
- **Thumbnail generator** (`engine/thumbnail.rs`): accepts an optional `thumbnail_program_number` on `FlowConfig`. When set, the buffered TS goes through `TsProgramFilter` before being piped to ffmpeg so the manager UI preview matches the chosen program.

FEC (2022-1) and hitless redundancy (2022-7) run **after** the filter, so the receiver's recovery layer protects the filtered SPTS bytes — not the original MPTS.

`program_number` is per-output, so one flow can fan an MPTS out to multiple outputs, each locked onto a different program, alongside a sibling output that still passes the full MPTS unchanged.

## Backpressure & QoS

```
  Input ──▶ broadcast::channel(per-flow-capacity) ──▶ Output subscribers

  Slow output?
  ├─ recv() returns RecvError::Lagged(n)
  ├─ Output increments packets_dropped (AtomicU64)
  ├─ Input is NEVER blocked (other outputs unaffected)
  └─ No cascading backpressure

  SRT output inner buffer:
  ├─ send_queue() — bounded in BOTH slots and bytes, whichever binds first:
  │    SRT_SEND_QUEUE_CAPACITY = 4096 slots
  │    SRT_SEND_QUEUE_MAX_BYTES = 8 MiB
  ├─ try_send() (non-blocking) — drops if either bound would be exceeded
  ├─ Slot count sized to absorb one IDR access unit: on the 188-B-per-item
  │  SDI/WebRTC publish path a 123–144 KB IDR is 654–766 items, which overran
  │  the previous 256 once per GOP (see SRT_SEND_QUEUE_CAPACITY)
  ├─ Byte ceiling exists because a slot count is not a memory bound — an item
  │  is a whole RtpPacket whose size the publisher sets, so 4096 slots is
  │  ~5.4 MB of TS-class traffic but up to ~164 MB of RTMP/RTSP whole-AU
  │  items. Crossover is 2048 B/item: below it the slots bind, above it the
  │  bytes do (reachable from config — ts_packets_per_datagram goes to 348,
  │  i.e. 65 424 B, which is 128 items rather than 4096)
  ├─ An EMPTY queue always admits one item whatever its size, so the real
  │  bound is max(8 MiB, largest single item). Without that exemption an
  │  oversized item is permanently un-sendable rather than transiently
  │  dropped, and in 2022-7 mode both legs reject it in lockstep — which the
  │  redundant loop reads as "all legs lost" and answers by closing two
  │  healthy sockets, forever
  └─ Separate from broadcast backpressure

  RTP output:
  └─ Direct send from broadcast receiver (no intermediate buffer)
```

### Channel sizing (`BandwidthProfile`)

The flow-level broadcast channel capacity is per-flow and scales with
the essence bitrate class via [`crate::config::models::BandwidthProfile`]:

| Profile | Slots | Memory / channel | Headroom @ 50 Mbps | @ 500 Mbps | @ 3 Gbps | @ 12 Gbps |
|---|---:|---:|---:|---:|---:|---:|
| `Standard` (default) | 16 384 | 21 MB | 3.4 s | 344 ms | 56 ms | 14 ms |
| `HighBitrate` | 32 768 | 43 MB | 6.9 s | 690 ms | 115 ms | 28 ms |
| `Uncompressed` | 65 536 | 86 MB | 13.8 s | 1.38 s | 230 ms | 57 ms |

Each slot holds one `RtpPacket`. The memory column above assumes ≈1316 B
per slot (7×188 TS in RTP), which holds for the UDP / RTP / SRT passthrough
publishers, and since edge#166 for SDI, WebRTC, MXL and ST 2110-20/-23
video too, which mux their own TS and publish seven packets per slot
(`packet::bundle_ts_packets`; until then one 188-byte packet per slot, ~7×
smaller) — the bound is on *items*, not bytes,
while RTMP and RTSP bundle a whole access unit per slot (tens of KB — the
figure is then an order of magnitude *larger*). Tracked in #98, which is
**still open for these channels**: the SRT egress queue above now carries a
companion byte ceiling, but this flow-level broadcast ring does not. It is
the dominant term (~655 MB for an RTMP-sourced `Standard` flow against the
21 MB above) and needs either a different channel type or a publisher-side
item-size contract — `tokio::broadcast` fixes its capacity at construction,
so the same wrapper trick does not apply.
`engine::bandwidth_profile::resolve_for_flow` picks the tier:

- **ST 2110-20**, **ST 2110-23**, **MXL video** → `Uncompressed`
- Everything else → `Standard`
- Flow takes the widest class across its inputs (Hitless dual-leg with
  one ST 2110-20 leg promotes the whole flow's channels)
- Operator override on `FlowConfig.bandwidth_profile` wins
  unconditionally — set explicitly for the rare HEVC 4K compressed
  contribution case where Standard's 56 ms @ 3 Gbps is tight

The resolved capacity is applied to **every broadcast-class channel on
the flow**: the main fan-out, each per-input pre-broadcast, and the
fixer command channel. Transcode chain in/out queues stay at the
Standard tier (`16 384` slots) since they're per-output and downstream
of the encoder's pacing budget — buffering past that produces nothing
useful.

### PID-bus channel sizing (per-PID, by stream type)

`NodeEsBus` creates one `broadcast::Sender<EsPacket>` per
`(input_id, source_pid)` pair. Capacity is now stream-type aware —
audio and data PIDs run at 1/8 to 1/16 the video size since their
bitrates are 1000× lower:

| Stream class | Capacity | Memory |
|---|---:|---:|
| Video (H.264, HEVC, MPEG-2, JPEG 2000, etc.) | 8 192 slots | ~768 KiB / PID |
| Audio (MP2, AAC, AC-3, E-AC-3, DTS, etc.) | 1 024 slots | ~96 KiB / PID |
| Data, private, DSM-CC | 1 024 slots | ~96 KiB / PID |
| SCTE-35 (`0x86`) | 512 slots | ~48 KiB / PID |
| Unknown / pre-PMT | 8 192 slots | ~768 KiB / PID (safe video fallback) |

The ring is a `Box<[Mutex<Slot<EsPacket>>]>` allocated **eagerly** at
construction, and `Mutex<Slot<EsPacket>>` measures 96 B — so the memory
column is `slots × 96 B`, paid in full the moment the channel is minted
and retained for the life of the process, because the map is
append-only for input keys. A Hitless slot's merger output — 8 192 slots,
since its stream type is unknown when it is minted, keyed by flow, run and
slot — is released when its flow stops or a plan swap drops the slot or
takes its primary to another input (`NodeEsBus::remove_if_same`); before that, every Hitless slot any flow
ever started kept its ring for the life of the node. An earlier version of this table quoted ~480 KB / ~60 KB /
~30 KB, which understated every row by a factor of 1.6.

A typical SCTE-35 broadcast feed (1 video + 4 audio + 4 captions + 1
SCTE-35) therefore costs ~1.6 MiB of bus-channel memory against ~7.5 MiB
in the uniform-8192 model — about 79 % saved with no functional change
(the source comment rounds this to ~75 %). See
[`bus_capacity_for_stream_type`](../src/engine/ts_es_bus.rs) for the
exact stream-type → capacity table.
