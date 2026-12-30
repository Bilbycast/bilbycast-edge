# Supported Protocols and Capabilities

## Overview

bilbycast-edge is a media gateway supporting multiple transport protocols for professional broadcast and streaming workflows. The transport/protocol logic is Rust throughout, but the **default build is not C-free**: it links libsrt (via `bilbycast-libsrt-rs`), Fraunhofer FDK AAC (the default `fdk-aac` feature), and FFmpeg/libavcodec (the default `media-codecs` feature). **There is no fully C-free build today.** The sibling pure-Rust SRT implementation, `bilbycast-srt`, is not a drop-in: the edge references libsrt socket-group types (`SrtGroup`, `SrtGroupBuilder`, `GroupMode`, `GroupMemberStats`, `MemberStatus`) unconditionally for native SRT bonding, so swapping the backend fails to compile — 9 errors, all of that shape (edge issue #102). Restoring the swap would mean feature-gating the entire bonding surface. Disabling the default codec features (`--no-default-features --features tls,webrtc,replay,aac-symphonia` — the pure-Rust symphonia AAC decoder stands in for FDK AAC) does build and removes FDK AAC + FFmpeg, but libsrt stays linked. RIST and the tunnel/relay stack are pure Rust regardless.

## Input Protocols

### RTP (SMPTE ST 2022-2)
- **Direction:** Input
- **Transport:** UDP unicast or multicast, IPv4 and IPv6
- **Payload:** MPEG-2 Transport Stream in RTP per SMPTE ST 2022-2
- **Features:**
  - SMPTE 2022-1 FEC decode (column + row parity); a single-leg input publishes only the repairs that arrive ahead of what it has already published, a 2022-7 input with `path_differential_ms` releases every repair in order
  - IGMP/MLD multicast group join with interface selection
  - Source IP allow-list filtering (RP 2129 C5)
  - RTP payload type filtering (RP 2129 U4)
  - Per-flow ingress rate limiting (RP 2129 C7)
  - DSCP/QoS marking on egress (RP 2129 C10)
  - VSF TR-07 mode: auto-detects JPEG XS streams

### UDP (Raw MPEG-TS)
- **Direction:** Input
- **Transport:** UDP unicast or multicast, IPv4 and IPv6
- **Payload:** Raw MPEG-TS datagrams (no RTP headers required)
- **Features:**
  - Accepts any UDP datagram (no RTP v2 header filtering)
  - IGMP/MLD multicast group join with interface selection
  - Compatible with OBS, ffmpeg `udp://` output, srt-live-transmit, VLC

### SRT (Secure Reliable Transport)
- **Direction:** Input
- **Transport:** UDP with ARQ retransmission
- **Modes:** Caller, Listener, Rendezvous
- **Features:**
  - AES-128/192/256 encryption (AES-CTR default, AES-GCM authenticated encryption selectable via `crypto_mode`)
  - Stream ID access control (`stream_id`, max 512 chars per SRT spec; supports `#!::r=name,m=mode,u=user` structured format)
  - FEC (Forward Error Correction) via `packet_filter` — XOR-based row/column parity, staircase layout, ARQ integration modes (`always`/`onreq`/`never`), wire-compatible with libsrt v1.5.5
  - Configurable latency buffer (symmetric or asymmetric receiver/sender latency)
  - Retransmission bandwidth capping (Token Bucket shaper via `max_rexmit_bw`)
  - SMPTE 2022-7 hitless redundancy merge (dual-leg input), each leg re-acquired on its own; optional `redundancy.path_differential_ms` holds each packet and releases in sequence order, as on the RTP input, so a leg running ahead with a hole is merged in order while its lead stays within the hold and under 1024 packets
  - Automatic reconnection
  - **Payload format auto-detection** — RTP/TS (SMPTE ST 2022-2, an RTP version 2 header) or raw TS (at least 188 bytes starting with the 0x47 sync byte), settled once, on the first datagram that can tell, and kept across reconnects (a 2022-7 pair settles once per pair, afresh only after both legs are lost). A datagram made only of NULL-PID (0x1FFF) packets cannot tell — it is a sender's idle keepalive, raw TS whatever framing the media takes — so until the format is settled such datagrams are dropped, uncounted, and the next datagram decides. Data that is neither is taken for raw TS and settles it — on a 2022-7 pair too, with one `redundancy_failover_mode` Warning for the settle, where it used to be looked at again datagram by datagram, one Warning each. Once settled, an RTP/TS input drops any datagram that is not RTP. Until 2026-10 a keepalive arriving first settled raw TS, and every RTP datagram after it was published with its RTP header inside the TS. A single-socket input (listener, caller or bonded) re-settles after 50 datagrams in a row clearly in the other framing (an RTP v2 header over whole TS packets, or whole non-NULL TS packets alone), with a Warning `srt_payload_format_changed`, dropping such datagrams until then, so it follows a sender that changes framing; a 2022-7 pair is not rechecked. Until 2026-10 the first settle held for the input's life
  - **`transport_mode: "audio_302m"`** (deferred — see [audio-gateway.md](audio-gateway.md#limitations-and-deferred-items)): demux SMPTE 302M LPCM-in-MPEG-TS from `ffmpeg -c:a s302m`, `srt-live-transmit`, or hardware encoders, and republish as RTP audio packets onto the broadcast channel

### RIST Simple Profile (VSF TR-06-1:2020)
- **Direction:** Input and Output
- **Transport:** UDP (RTP on even port P, RTCP on P+1) with RTCP NACK retransmission
- **Implementation:** Pure-Rust `bilbycast-rist` v0.3.1 (zero C deps, wire-verified interop with librist 0.2.11 `ristsender` / `ristreceiver`)
- **Features:**
  - Reliable RTP transport with NACK-based retransmission, configurable jitter / retransmit buffer depth
  - RTCP SR/RR/SDES and RTT echo, TR-06-1-compliant (RTCP interval ≤ 100 ms)
  - Dynamic RTCP source-address learning — no P+1 assumption on the receive side, so librist senders bound to ephemeral RTCP ports interop cleanly
  - SMPTE 2022-7 dual-leg hitless redundancy (two RistSockets merged via the shared `HitlessMerger`)
  - Payload carried as `RtpPacket { is_raw_ts: true }` — the RIST layer strips RTP before delivery, so the flow pipeline sees raw MPEG-TS
- **Limitations (v1):**
  - No PSK or DTLS encryption yet (stubbed in bilbycast-rist; use QUIC tunnels or a trusted network segment for confidentiality)
  - No FEC (RIST Main Profile / TR-06-2 is deferred pending a GRE-over-UDP encapsulation)
  - Input accepts both single-leg and SMPTE 2022-7 dual-leg; Output also supports SMPTE 2022-7 dual-leg (duplicates outbound packets to both sockets)

### `rtp_audio` (RFC 3551 PCM over RTP, no PTP)
- **Direction:** Input and Output
- **Transport:** UDP unicast or multicast, IPv4 and IPv6
- **Payload:** Big-endian L16 or L24 PCM in standard RFC 3551 RTP
- **Why it exists:** Wire-identical to SMPTE ST 2110-30 but with relaxed
  constraints — sample rates 32 / 44.1 / 48 / 88.2 / 96 kHz, no PTP
  requirement, no RFC 7273 timing reference, no NMOS `clock_domain`
  advertising. Use this for radio contribution feeds over the public
  internet, talkback between studios that don't share a PTP fabric, and
  ffmpeg / OBS / GStreamer interop where ST 2110-30's PTP assumption
  is overkill.
- **Features:**
  - Same `transcode` block as ST 2110-30 outputs (sample-rate / bit-depth
    / channel routing — see [audio-gateway.md](audio-gateway.md))
  - SMPTE 2022-7 dual-leg redundancy
  - Source IP allow-list filtering
  - **Output also supports** `transport_mode: "audio_302m"` to wrap the
    audio as SMPTE 302M-in-MPEG-TS inside RFC 2250 RTP/MP2T (PT 33)
    — useful for hardware decoders that consume MPEG-TS over RTP

### Bonded (multi-path aggregation)
- **Direction:** Input and Output
- **Transport:** N heterogeneous aggregation legs over UDP or QUIC
  (RFC 9221 DATAGRAM), chosen per-leg. (RIST is unidirectional at the
  bond layer, so it is not selectable as an aggregation leg.)
- **Payload:** Any bytes — MPEG-TS, RTP, or raw — framed inside a 12-byte
  bond header with 32-bit sequence across all paths
- **Scheduler:** `adaptive` (default — capacity-aware, congestion-controlled:
  discovers each leg's usable bandwidth and splits the stream to track
  measured capacity while duplicating H.264/HEVC IDR frames across the two
  best paths), `media_aware` (legacy RTT-only split, superseded by
  `adaptive`), `weighted_rtt`, or `round_robin`
- **Why it exists:** Peplink-class path aggregation for broadcast —
  outperforms per-protocol bonding (SRT groups, RIST 2022-7) on mixed-link
  heterogeneous scenarios (5G + Starlink + fibre), with frame-accurate
  failover through IDR duplication rather than stream-wide doubling
- **Features:**
  - NACK-driven ARQ over a 32-bit sequence space with per-path retransmit
    targeting
  - Reassembly buffer with configurable `hold_ms` for late-arrival
    tolerance
  - Per-path keepalives → live RTT, jitter, loss, throughput stats
    exposed through the manager UI and Prometheus
  - QUIC paths negotiate ALPN `bilbycast-bond` (self-signed dev mode
    and production PEM mode both supported)
  - `program_number` filter on the output side for MPTS → SPTS
    down-selection before bonding
- **When not to use it:** For two SRT legs to the same SRT receiver use
  libsrt socket groups — the SRT input/output `bonding` block (`mode`:
  `broadcast` | `backup`, plus 2–8 `endpoints[]`), libsrt backend only and
  mutually exclusive with `redundancy`, which is the separate app-layer
  2022-7 duplicate over two independent SRT sessions; see
  [configuration-guide.md](configuration-guide.md#native-libsrt-srt-bonding-socket-groups).
  For two RIST legs use RIST native SMPTE 2022-7. Bonded is the
  universal option for N ≥ 2 heterogeneous links carrying any inner
  protocol — see [bonding.md](bonding.md) for the full config schema,
  worked examples, and tuning guidance.

### Synthetic / local inputs (`test_pattern`, `media_player`, `replay`, `mosaic`)
- **Direction:** Input
- **`test_pattern`** — generates a synthetic colour-bar / test raster with
  optional screen-ID text, tone/beep ident, and an A/V-sync sweep, muxed as
  a paced MPEG-TS on the flow's broadcast channel. No source required.
- **`media_player`** (default-on `replay`/`media-codecs` build) — replays a
  playlist of local assets (TS / MP4 / MOV / still image — the `mp4` kind is
  ISO Base Media / QuickTime only; Matroska `.mkv` is **not** supported) from the
  edge's media library (`BILBYCAST_MEDIA_DIR`) as a paced fresh MPEG-TS.
  Supports `loop_playback`, `shuffle`, optional `paced_bitrate_bps`
  (TS-only), and optional MPTS→SPTS `program_number` down-selection.
- **`replay`** (default-on `replay` feature) — plays a recorded clip or
  recording back into the flow as a fresh input, driven by the replay
  command channel (cue / play / scrub). See [replay.md](replay.md).
- **`mosaic`** (behind the off-by-default `multiviewer` feature, and needs a
  `video-encoder-*` feature to run — all three published release artefacts
  carry both) — composites N node-local inputs into one canvas and muxes it
  as a fresh MPEG-TS on the flow's broadcast channel, so a multiviewer wall
  is an ordinary flow source. Its tiles reference other inputs on the same
  node by id: the only input type in the tree that consumes other inputs.
  **Video only** — the PMT declares no audio PID, deliberately. Tiles render
  H.264 / HEVC / MPEG-2 sources; anything else leaves the tile at NO SIGNAL.
  Canvas capped at 1920x1080 and 64 tiles in phase 1. The node advertises
  `mv-compositor` and one `mv_heads` entry when an encoder resolves. See
  [multiviewer.md](multiviewer.md).

## Output Protocols

### RTP (SMPTE ST 2022-2)
- **Direction:** Output
- **Transport:** UDP unicast or multicast
- **Payload:** RTP-wrapped MPEG-TS packets with RTP headers — under the output's own SSRC and contiguous sequence numbers, seven TS packets to a datagram, single-leg and 2022-7 alike, whatever the flow's framing or datagram sizes (a 2022-7 output forwarded an RTP-framed flow's upstream headers until 2026-10, and both re-wrapped an RTP-framed flow datagram for datagram until 2026-11)
- **Features:**
  - SMPTE 2022-1 FEC encode (column + row parity over the datagrams as sent; bilbycast `BCFE` framing on the media port, read by a bilbycast `fec_decode` input, not by third-party 2022-1 decoders; columns and rows 0-7 only, so at most `8 x 8` is fully protected — see [configuration-guide.md](configuration-guide.md#smpte-2022-1-fec-configuration))
  - DSCP/QoS marking (default: 46 Expedited Forwarding)
  - Multicast with interface selection
  - **MPTS passthrough** (default) or optional MPTS→SPTS program filter via `program_number`

### UDP (Raw MPEG-TS)
- **Direction:** Output
- **Transport:** UDP unicast or multicast
- **Payload:** Raw MPEG-TS datagrams (7×188 = 1316 bytes, no RTP headers)
- **Features:**
  - Strips RTP headers when input is RTP-wrapped
  - TS sync detection and packet alignment
  - DSCP/QoS marking
  - Compatible with ffplay, VLC, multicast distribution
  - **MPTS passthrough** (default) or optional MPTS→SPTS program filter via `program_number`
  - **`transport_mode: "audio_302m"`**: when the upstream input is an audio
    essence, run the per-output transcode + SMPTE 302M packetizer +
    TsMuxer pipeline and emit 7×188-byte MPEG-TS chunks containing
    48 kHz LPCM (16/20/24 bit, 2/4/6/8 channels) as plain UDP datagrams.
    Useful for legacy hardware decoders that consume raw MPEG-TS over
    UDP. Mutually exclusive with `program_number`. See
    [audio-gateway.md](audio-gateway.md) for the full pipeline.

### SRT (Secure Reliable Transport)
- **Direction:** Output
- **Modes:** Caller, Listener, Rendezvous
- **Features:**
  - AES encryption (AES-CTR or AES-GCM via `crypto_mode`)
  - Stream ID access control (`stream_id`, max 512 chars; callers send during handshake, listeners filter)
  - FEC (Forward Error Correction) via `packet_filter` — same capabilities as SRT input
  - Asymmetric latency support (independent receiver/sender latency)
  - Retransmission bandwidth capping (Token Bucket shaper)
  - SMPTE 2022-7 hitless redundancy duplication (dual-leg output)
  - Non-blocking mpsc bridge prevents TCP backpressure from affecting other outputs
  - Automatic reconnection
  - Sends each packet in the framing it reached the flow in (an RTP input's with its RTP header, raw TS as raw TS; raw TS whenever the output transcodes). A flow carries one framing whichever input is on air — a multi-input flow converts an input in the other framing, stripping or wrapping its RTP header — so the output does too. An RTP datagram larger than one 1316-byte live message (an RTP/UDP sender's seven-packet 1328-byte datagram) makes the output number the stream itself: from then on every RTP datagram goes out in six-packet datagrams under the output's own SSRC and contiguous numbers (until 2026-10 such a datagram was cut into 1316 bytes and a 12-byte tail). The flow's idle keepalive — seven NULL-PID packets, raw TS, sent while the active input is silent — goes out only once the last media datagram this output sent was raw TS: never into an RTP-framed stream, and not before the first media datagram, when the framing is still unknown (per connection; for the life of the output on a 2022-7 output). SRT keeps the connection up with its own transport keepalive meanwhile. Until 2026-10 the keepalive went out whatever the framing, and a receiver that settles its format on the first datagram could take a keepalive arriving first for the stream's framing
  - **MPTS passthrough** (default) or optional MPTS→SPTS program filter via `program_number`
  - **`transport_mode: "audio_302m"`**: when the upstream input is an
    audio essence, run the per-output transcode (force 48 kHz, even
    channels, 16/20/24-bit) + SMPTE 302M packetizer + TsMuxer (BSSD
    registration descriptor in PMT) + 1316-byte chunk bundling
    pipeline. Interoperable with `ffmpeg -c:a s302m`,
    `srt-live-transmit`, and broadcast hardware decoders that expect
    302M LPCM in MPEG-TS over SRT. Mutually exclusive with
    `packet_filter`, `program_number`, and 2022-7 redundancy. See
    [audio-gateway.md](audio-gateway.md) for the full pipeline,
    interop tests, and worked use cases.

### RIST Simple Profile (VSF TR-06-1:2020)
- **Direction:** Output
- **Transport:** UDP (RTP on even port P, RTCP on P+1) with RTCP NACK retransmission
- **Implementation:** Pure-Rust `bilbycast-rist` v0.3.1 (zero C deps, wire-verified against librist 0.2.11)
- **Features:**
  - Reliable RTP transmission, NACK-driven retransmit with configurable buffer depth
  - RTCP SR/SDES emission, RTT echo, NTP-aligned RTP timestamps for precise receiver output timing
  - SMPTE 2022-7 dual-leg red/blue duplication (two RistSockets, one per `remote_addr`)
  - **MPTS passthrough** or optional MPTS→SPTS program filter via `program_number`
  - Shared `TsAudioReplacer` / `TsVideoReplacer` stages (same `audio_encode` / `video_encode` matrix as SRT / UDP / RTP outputs)
  - Output delay block for stream synchronisation (fixed ms, target latency ms, or target frames)

### RTMP/RTMPS
- **Direction:** Input (publish) and Output (publish)
- **Transport:** TCP (RTMP); TLS over TCP (RTMPS) on the output only
- **Use case:** Delivering to Twitch, YouTube Live, Facebook Live; ingesting from OBS, Wirecast, ffmpeg
- **Features:**
  - Pure Rust RTMP protocol implementation (handshake, chunking, AMF0)
  - Demuxes H.264 or HEVC and AAC from MPEG-2 TS, muxes into FLV
  - Automatic AVC / HEVC sequence header and AAC config generation
  - **H.264 rides classic FLV; HEVC rides Enhanced RTMP v2** (extended VideoTagHeader, `hvc1` FourCC). Both passthrough and re-encode (`video_encode`) HEVC take the E-RTMP path
  - **Every parameter set (passthrough):** the `avcC` / `hvcC` carries every SPS and PPS (and HEVC VPS) the source has sent, one entry per id, from a table fed each access unit in decode order. The header is re-sent on each key picture, renewed ahead of the next picture when a new id appears, and renewed at the next key picture when a set's bytes change. An id stays in it across key pictures that leave it out, and through a renewal for another reason, until a new or changed SPS / VPS starts a new coded sequence, or a stream discontinuity (an input switch) starts the table again and the header is replaced from the new source's sets (the table's rule, `cmaf::param_sets`; before edge#212 any renewal rebuilt the header without the ids the last key picture had left out). Both codecs keep their parameter sets in-band in the coded frames, and the `hvcC` says so (`array_completeness` 0), as FFmpeg's FLV muxer writes it; an HEVC access unit with no picture in it sends no tag. The `hvcC` header (profile, tier, level, compatibility and constraint flags, chroma format, bit depths, temporal layers) is read from the SPS RBSP, on the re-encode too. Before edge#211, HEVC passthrough sent the last VPS / SPS / PPS the demuxer had seen and stripped them from the coded frames, so a source whose slices name any other PPS (the 770_H capture: PPS0-2 at every IRAP, slices naming PPS0 and PPS1) decoded nothing at the receiver; its `hvcC` header said profile, level and compatibility 0 and 8-bit 4:2:0 whatever the source
  - **Decode order on a B-frame source (passthrough):** each FLV tag goes out at its picture's decode time (the PES DTS) with its composition time (PTS − DTS) — in the AVC tag's SI24 field, and for HEVC as an Enhanced-RTMP `CodedFrames` tag (a picture presenting at its decode time goes out as `CodedFramesX`), as OBS / x264 and FFmpeg publish. Before edge#205 every picture was tagged at its PTS with composition time 0, so the tags stepped back at each reordered picture. A re-encode (`video_encode`) runs without B-frames and writes composition time 0
  - **Keyframes on passthrough:** a tag is flagged a keyframe, with the sequence header re-sent ahead of it, at every H.264 IDR and HEVC IRAP (IDR / CRA / BLA). On H.264 the same applies to an intra picture carrying a recovery-point SEI, which is how IDR-less open-GOP DVB sources mark random access. Before edge#211 those went out with no keyframe, and the header was sent once. On an open GOP the leading pictures after a key still reference the previous GOP: a receiver joining there drops them, and one already decoding is unaffected unless it re-opens its decoder on every sequence header. Still not keyed: a recovery-point SEI on a P picture (gradual decoding refresh / intra refresh); an open-GOP I picture whose recovery-point SEI was stripped upstream; and a random-access picture that is not the first picture of its PES. Such a stream still starts, because the first header goes out with the first parameter sets, but a receiver that waits for a keyframe finds none
  - **One continuous FLV timeline per connection:** every tag, audio and video, passthrough and re-encoded, is placed on a timeline of the connection's own — CMAF's (`cmaf::timeline::CmafTimeline`), unwrapped to 64 bits, the video mapped by its decode time. It keeps the source's timestamps where they are continuous and continues a jump one frame on, both tracks taking one offset so the new feed keeps its own A/V relation: the 33-bit PTS wrap (every 26.5 h), a loop the PTS rewriter passes through (an MPTS input with no `program_number`, or `passthrough_clock: true`), a switch onto another clock, a stray timestamp. A picture whose PES carried no PTS takes the previous picture's time; a picture whose decode time a join steps back goes out a ms after the last; an AAC frame at or behind one already sent, or before the epoch, is dropped. Transcoded audio is placed on the same timeline — re-anchored where the source leaves it, silence laid to the picture — by the rule CMAF's re-encoder applies. Before edge#211 the epoch was set once and every tag stamped from the raw PTS: after a backward jump every tag stepped back or went out at 0, after the wrap every tag went out at 0 for up to 26.5 h, a PES with no PTS was stamped 0, and transcoded audio ran on across every seam. Limits: a pause of a track with nothing beside it (a video-only source) is kept up to 10 s and closed past it; an outage of both tracks past the timeline's 3 s cross window is closed, the FLV clock falling behind the wall clock by it; and FLV's own clock wraps at 2^32 ms (49.7 days), as any long-running publisher's does
  - Reconnection with configurable delay and max attempts, both starting over once a publish has run for 10 s. A server that takes no connection, sets up no session or stops reading what it is sent is given up on after 30 s (`rtmp_connect_failed`)
  - The server is read while it is published to: its pings are answered, with or without media to send, and an `onStatus` of level `error`, or of no level and an error's code, ends the publish, which then starts again on a new connection; one about the server's own recording (`NetStream.Record.*`) does not
  - Non-blocking: uses mpsc bridge pattern, never blocks other outputs
  - **MPTS-aware:** on an MPTS input, selects program by `program_number` or (default) locks onto the lowest-numbered program in the PAT
  - **Audio track:** the program's first audio stream RTMP can publish — without `audio_encode`, the first AAC stream it passes through, ahead of one it would have to re-encode — unless `audio_encode.source_audio_pid` pins another. RTMP publishes AAC, and MP2 / AC-3 / E-AC-3 / AAC-LATM re-encoded through `audio_encode` (a `media-codecs` build; without the block they are dropped with `codec_needs_encode`) — never AC-4 or Opus-in-TS, and on a build without `media-codecs` only AAC. Releases up to 0.116.0 took the first audio stream whatever its codec, so an MPTS whose first audio track is AC-4 published silence; it now publishes the track behind it (through `audio_encode` unless that is AAC). A pin is taken only onto a track it can publish: one the PMT does not carry, or in a codec it cannot publish, leaves the output on the track it takes unpinned, with the Warning `audio_source_pid_not_found` whenever that is not the pin, and a later PMT that carries it moves the output back onto it (releases up to 0.116.0 ignored the pin). When the program has no audio stream RTMP can publish, the output is on its first audio stream, the publish carries none of the source's audio and the output raises the Warning `audio_codec_unpublishable` naming the PID and codec, once per episode, where it used to say nothing; `silent_fallback` then lays silence, which an AC-4 track used to hold off. See [transcoding.md](transcoding.md#source_audio_pid--pinning-the-source-track).
  - **Optional `audio_encode` block (Phase B):** re-encodes the input AAC so the operator can normalise bitrate / sample rate / channel count or upgrade to HE-AAC v1/v2 (`aac_lc`, `he_aac_v1`, `he_aac_v2`). With the default `fdk-aac` feature these AAC profiles encode **in-process** via Fraunhofer FDK AAC — no ffmpeg dependency. (ffmpeg is only needed as a subprocess fallback when `fdk-aac` is off.) Same-codec passthrough fast path skips both decoder and encoder when the source is already AAC-LC and no overrides are set (disabled when `transcode` is set); an HE-AAC source, whose ADTS header names AAC-LC too, is told by its decoded rate / channels and re-encoded — before edge#210 it was passed through as HE-AAC. Outputs without `audio_encode` need no codec libraries at all. Re-encoded AAC, and `silent_fallback` silence, goes out as raw access units in AACPacketType 1 tags, the encoder's ADTS header removed, as a passed-through frame's is; the sequence header announces the format that header names — for HE-AAC its core (24 kHz for a 48 kHz output, and v2's mono core), SBR / PS signalled implicitly, as passthrough of an HE-AAC source announces it. Before edge#210 every re-encoded tag carried its 7-byte ADTS header and an HE-AAC header named the output rate: ffmpeg read past the header, GStreamer faad refused it. See [audio-gateway.md](audio-gateway.md#the-audio_encode-block--compressed-audio-egress-rtmp--hls--webrtc).
  - **PCE-signalled AAC** (channel configuration 0, ISDB-T 1seg): the sequence header carries the program_config_element the source sends, copied from the first frame that opens with one; until that frame the audio is held back, and after five seconds without one the output raises Warning `aac_channel_layout_missing`. A re-encode builds its decoder from the same configuration. A 7.1 AAC target (`channels: 8`) is announced as channel configuration 0 with its PCE. A source whose AAC configuration changes mid-connection (a switch to another feed) gets a new sequence header with its first frame, and a re-encode a decoder for it; an AAC source wider than stereo is re-encoded through the channel stage, where it used to be refused. Before edge#210 the header was two bytes naming channel configuration 0 and no PCE, which no decoder opens, and a re-encode refused the source with only a log line. See [transcoding.md](transcoding.md#aac-channel-layouts-the-header-does-not-name).
  - **Optional companion `transcode` block:** channel shuffle / sample-rate conversion applied to the decoded PCM before re-encoding. See [transcoding.md](transcoding.md#transcode--channel-shuffle--sample-rate-conversion).
- **Limitations:**
  - VP9 / AV1 not supported via RTMP (H.264 + HEVC video, AAC audio only).
  - RTMPS uses the `tls` feature (enabled by default; a build without it sends nothing to an `rtmps://` URL). The server's certificate must be valid for the URL's host and come from a public certificate authority, or the output raises `rtmp_certificate_refused` and sends nothing. The port is 443 unless the URL names one. There is no fallback to plain RTMP: a server that sets up no TLS within 10 s raises `rtmp_tls_failed`. Releases up to 0.119.0 opened a plain TCP connection for `rtmps://` too, on port 1935 by default.
  - An RTMP input takes plain RTMP only.
  - Single-program by spec — only one program can be published per output.

### CMAF / CMAF-LL
- **Direction:** Output only
- **Transport:** HTTP PUT (standard) or HTTP PUT with chunked transfer encoding (LL-CMAF)
- **Use case:** AWS MediaStore, Fastly OA, Akamai MSL, Wowza, nimble — any modern CDN ingest accepting fragmented-MP4 push
- **Features:**
  - ISO/IEC 23000-19 CMAF media profile (`cmfc` brand) with hand-rolled fMP4 muxer (no external MP4 crate dep)
  - **Video:** H.264 + HEVC passthrough; optional `video_encode` block (libx264 / libx265 / NVENC, feature-gated); the operator's `gop_size` is honoured and segments cut on that GOP's IDRs, so a set one should divide `segment_duration_secs × fps`; unset, the GOP tiles the segment at the source's measured frame rate (50 frames for 2 s segments at 25 fps)
  - **Audio:** AAC-LC / HE-AAC v1 / HE-AAC v2 passthrough or re-encode (in-process via fdk-aac). A re-encode's samples are raw access units and its `esds` names what the encoder's ADTS header does (for HE-AAC its core, SBR / PS implicit) — before edge#210 every sample kept its ADTS header and the track named the output rate under AAC-LC. A PCE-signalled source's `esds` carries its program_config_element, the track built once a frame carrying one arrives (Warning `aac_channel_layout_missing` after five seconds without); a 7.1 target's carries the PCE of its layout ([transcoding.md](transcoding.md#aac-channel-layouts-the-header-does-not-name)). The track is chosen as on RTMP above: the program's first audio stream CMAF can publish (releases up to 0.116.0 took the first whatever its codec), unless `audio_encode.source_audio_pid` pins another, which is taken and falls back as there (releases up to 0.116.0 ignored the pin). When the program has no audio stream CMAF can publish — it cannot publish AC-4 or Opus-in-TS, or anything but AAC on a build without `media-codecs` — the output raises the Warning `audio_codec_unpublishable` once per episode, where it used to publish no audio without a word
  - **Manifests:** HLS `manifest.m3u8` and/or DASH `manifest.mpd` over the same fMP4 segments — emit either or both
  - **Low-Latency CMAF:** `low_latency: true` + `chunk_duration_ms` (100-2000) emits one `moof+mdat` chunk per chunk_duration into a single chunked-transfer PUT per segment; HLS `#EXT-X-PART` rows + DASH `availabilityTimeOffset` advertise parts to LL-aware players. Targets <3 s glass-to-glass with 500 ms chunks
  - **CENC encryption** (ISO/IEC 23001-7): `cenc` (AES-128 CTR) or `cbcs` (AES-128 CBC pattern 1:9 — FairPlay) with subsample encryption for H.264 / HEVC video, whole-sample encryption for AAC. ClearKey `pssh` emitted automatically; operators may add Widevine / PlayReady / FairPlay PSSH boxes via `pssh_boxes` (verbatim wrap into `moov`)
  - **MPTS passthrough** or optional MPTS→SPTS program filter via `program_number`
  - Optional Bearer token authentication via `auth_token`
  - Codec work runs in `tokio::task::block_in_place`; each output reads the broadcast through an intake that queues up to 32 MiB while the output waits on the origin, so a slow upload costs latency rather than video; LL chunked PUT uses a per-segment `mpsc` of two segments' chunks with `try_send` + drop-on-full, so the output never waits on it
- **Limitations:**
  - Output only. Standard mode adds 1-4 s latency; LL targets <3 s
  - Source must emit a random-access point (an IDR, an H.264 intra picture carrying a recovery point of count 0, an HEVC IRAP) at least every `segment_duration_secs` unless `video_encode` is set; a passthrough output with none for max(10 s, three segments) raises `cmaf_no_random_access`, and a passthrough segment no random-access point closes is closed at 60 s or 48 MiB, the source's video dropped until the next one
  - LL ingests must accept HTTP/1.1 chunked transfer encoding on PUT (every major CDN does; static nginx does not)
- **Reference:** [`docs/cmaf.md`](cmaf.md)

### HLS Ingest
- **Direction:** Output only
- **Transport:** HTTP PUT/POST over TCP
- **Use case:** YouTube HLS ingest (supports HEVC/HDR content)
- **Features:**
  - Segments MPEG-2 TS data into time-bounded chunks
  - Generates rolling M3U8 playlist
  - Configurable segment duration (0.5-10 seconds)
  - Optional Bearer token authentication
  - Async HTTP upload, non-blocking to other outputs
  - **MPTS passthrough** (default) or optional MPTS→SPTS program filter via `program_number` — filtered segments carry a rewritten single-program TS
  - **Optional `audio_encode` block (Phase B):** re-encodes the segment audio before HTTP PUT. Allowed codecs: `aac_lc`, `he_aac_v1`, `he_aac_v2`, `mp2`, `ac3`. With the default `media-codecs` (+ `fdk-aac`) features this runs **in-process** — AAC via Fraunhofer FDK AAC, MP2/AC-3 via libavcodec — with no ffmpeg dependency. Only when `media-codecs` is off does the output fall back to a per-segment `ffmpeg` subprocess remux; in that fallback mode the output refuses to start if ffmpeg is missing and emits a Critical `audio_encode` event.
  - **Optional companion `transcode` block:** channel shuffle / sample-rate conversion applied to the decoded PCM before re-encoding. Honoured only on the in-process remux path (`media-codecs` feature, default); the subprocess fallback ignores it with a warning. See [transcoding.md](transcoding.md#transcode--channel-shuffle--sample-rate-conversion).
- **Limitations:**
  - Output only. Segment-based transport inherently adds 1-4 seconds of latency.
  - Uses a minimal built-in HTTP client (not a full HTTP/2 client).

### RTSP
- **Direction:** Input only
- **Transport:** TCP (interleaved) or UDP
- **Client library:** `retina` (pure Rust)
- **Features:**
  - Pull H.264 or H.265/HEVC video and AAC audio from IP cameras and media servers
  - Digest and Basic authentication support — `username` / `password`, or credentials in the URL (`rtsp://user:pass@camera/…`, a `#` `/` `?` `@` in them percent-encoded), which are taken off it; the edge's logs, events and stats show the URL with everything between `://` and its last `@` left out when a `:` lies there
  - TCP interleaved (default, works through firewalls) or UDP transport
  - Automatic reconnection with configurable delay; session setup (connect, DESCRIBE, SETUP, PLAY) bounded by `timeout_secs`, and so is the wait for each video or audio frame once a session plays (a receive watchdog: a camera that answers PLAY and sends no media, or stops sending, is reconnected, with one Warning `rtsp_no_media` per episode)
  - Received media is muxed into MPEG-TS with proper PAT/PMT program tables
  - Audio-only streams supported (PAT/PMT emitted even without video)
- **Limitations:**
  - Input only (no RTSP server mode)
  - No RTSP over TLS: an edit of the input refuses `rtsps://`; a whole config keeps it with a Warning, and the input reports it once and does not connect
  - AAC audio is passed through as ADTS in MPEG-TS

### SMPTE ST 2110-30 / -31 (PCM / AES3 audio)
- **Direction:** Input and Output
- **Transport:** RFC 3551 RTP/UDP, multicast or unicast, with
  IGMP/MLD multicast group join and interface selection
- **Payload:** Big-endian L16/L24 PCM (-30) or AES3 sub-frames (-31,
  always 24-bit, transparent to Dolby E and AES3 user/channel-status
  bits)
- **Wire constraints:** sample_rate 48000 / 96000 Hz; bit_depth 16 or
  24; channels 1, 2, 4, 8, 16; packet_time 125 / 250 / 333 / 500 / 1000
  / 4000 µs; payload_type 96–127
- **PTP:** best-effort PTP slave via the external `ptp4l` daemon's
  management Unix socket. PTP state surfaces through stats; no
  in-process PTP daemon ships with the edge.
- **Features:**
  - SMPTE 2022-7 dual-network ("Red"/"Blue") bind on input and output,
    with hitless merge on input via `engine::st2110::redblue::RedBluePair`
  - Source IP allow-list filtering (single-leg only)
  - **Per-output PCM transcode** (`transcode` block): sample-rate / bit-depth
    / channel-routing conversion via the lock-free `engine::audio_transcode`
    stage. IS-08 channel-map activations propagate without flow restart
    via a `tokio::sync::watch` channel — see
    [audio-gateway.md](audio-gateway.md) for the full feature set,
    presets, and worked examples.
- **NMOS:** advertised as `urn:x-nmos:format:audio` in IS-04, with
  BCP-004 receiver caps reflecting the configured sample rate, channel
  count, and sample depth

### SMPTE ST 2110-40 (ancillary data)
- **Direction:** Input and Output
- **Transport:** RFC 8331 RTP/UDP
- **Payload:** Bit-packed RFC 8331 ANC (SCTE-104 ad markers, SMPTE 12M
  timecode, CEA-608/708 captions, AFD, CDP)
- **Features:**
  - Same SMPTE 2022-7 dual-network and source allow-list options as -30/-31
  - SCTE-104 messages auto-detected and emitted as `scte104` events
- **NMOS:** advertised as `urn:x-nmos:format:data` in IS-04

### SMPTE ST 2110-20 (uncompressed video, Phase 2)
- **Direction:** Input and Output
- **Transport:** RFC 4175 RTP/UDP
- **Pixel formats:** YCbCr-4:2:2 at 8-bit (pgroup=4 bytes/2 pixels) and
  10-bit LE (pgroup=5 bytes/2 pixels). Other RFC 4175 formats are
  validated-and-rejected in Phase 2.
- **Non-blocking pipeline:**
  - **Input:** RedBluePair → `Rfc4175Depacketizer` → bounded mpsc →
    `spawn_blocking` worker running `video-engine::VideoEncoder`
    (x264/x265/NVENC, selected by `video_encode.codec`) →
    `TsMuxer` → `RtpPacket { is_raw_ts: true }` onto the flow's
    broadcast. The `video_encode` block is **mandatory** — ingress is
    always a pixel-to-compressed conversion.
  - **Output:** broadcast → `TsDemuxer` → bounded mpsc →
    `spawn_blocking` worker running `video-engine::VideoDecoder` +
    `VideoScaler::new_with_dst_format` (new 4:2:2 8/10-bit targets)
    → pgroup pack → `Rfc4175Packetizer` → `UdpSocket::send_to`
    (Red + optional Blue). No encoder block is accepted.
- **2022-7 Red/Blue:** per-input and per-output via the existing
  `redundancy` field.
- **Feature gating:** ST 2110-20 **inputs** require a compile-time
  `video-encoder-*` feature (x264 / x265 / NVENC / QSV / VAAPI) or the
  `video-encoders-full` composite. The default `cargo build` has no
  software video encoders, so it will deserialize the config but the
  encode worker logs an error and drops frames. The `*-full`
  release binary bundles every encoder. ST 2110-20 **outputs**
  only need the `media-codecs` feature (default on).
- **NMOS:** advertised as `urn:x-nmos:format:video` in IS-04 with
  BCP-004 receiver caps declaring `video/raw`,
  `color_sampling=YCbCr-4:2:2`, `component_depth` ∈ {8, 10},
  `frame_width`, `frame_height`, and `grain_rate` (from the configured
  `frame_rate_num`/`frame_rate_den`).

### SMPTE ST 2110-23 (single video essence over multiple -20 streams)
- **Direction:** Input and Output
- **Transport:** N independent RFC 4175 RTP/UDP sub-streams carrying
  partitions of one essence
- **Partition modes (Phase 2):** `two_sample_interleave` (2SI),
  `sample_row`. `sample_column` is validated-and-rejected.
- **Reassembler / partitioner:** lives in
  `src/engine/st2110/video.rs` and reuses the same encode / decode
  workers as ST 2110-20 once the essence is reassembled / before it
  is split. The reassembler is timestamp-keyed with `max_in_flight=4`
  to bound memory under asymmetric loss.
- **2022-7 Red/Blue:** configurable per sub-stream.
- **NMOS:** advertised as `urn:x-nmos:format:video` with BCP-004 caps
  identical to the -20 shape (the multi-stream decomposition is a
  transport detail, not a format difference).

### WebRTC (WHIP/WHEP)
- **Direction:** Input and Output
- **Transport:** UDP (ICE-lite/DTLS/SRTP) via `str0m` pure-Rust WebRTC stack
- **Status:** Fully implemented. The `webrtc` feature is enabled by default.
- **Four modes:**
  - **WHIP input** (server): Accept contributions from OBS, browsers — endpoint at `/api/v1/flows/{id}/whip`
  - **WHIP output** (client): Push media to external WHIP endpoints (CDN, cloud)
  - **WHEP output** (server): Serve browser viewers — endpoint at `/api/v1/flows/{id}/whep`
  - **WHEP input** (client): Pull media — H.264 video and Opus audio — from external WHEP servers, another edge's WHEP output among them
- **Video:** H.264 only (RFC 6184 RTP packetization/depacketization)
- **SDP negotiation:** every offer or answer the edge produces carries **H.264 and Opus only**. H.264 is str0m's seven built-in profile / packetization-mode variants (Baseline, Constrained Baseline and Main in packetization-mode 1 and 0, High in mode 1) on str0m's own payload types, each advertised at **level 5.1** (`profile-level-id` `420033`, `42e033`, `4d0033`, `640033`) with `level-asymmetry-allowed=1`, so a 1080p or 4K contribution is never refused for its level; the edge's own offers put Opus on PT 111. Whatever else a peer offers — VP8, VP9, AV1, H.265, RED, ulpfec, G.722, PCMU/PCMA, telephone-event — is declined. When the peer's payload types are binding (a browser WHEP viewer's `recvonly` offer, or a server's answer to the edge's own offer) the answer keeps the peer's own H.264 and Opus PTs, and the edge writes audio on the Opus PT and video on a packetization-mode=1 H.264 PT (a mode-0 one only if the peer accepted no other) chosen from the stream's own SPS (`h264_pt_for_sps`, identical in bilbycast-relay): the peer's PT of the stream's profile (profile_idc and constraint flags; the level is not compared, as every entry carries `level-asymmetry-allowed=1`), else of a profile whose decoders decode it (Constrained Baseline on Baseline, Main on High), else of the most capable profile the peer accepted (`H264_FALLBACK_ORDER`: High, then Constrained High, then Main, then Constrained Baseline, then Baseline) — a High 10 stream, or a High one to Chrome, which offers no High. Before the first access unit carrying an SPS it is the first negotiated mode-1 PT, which is what every access unit went out on until 2026-11: an x264 Main stream went to Chrome on its Baseline PT with its Main PT negotiated beside it. A source that changes profile is followed at its next SPS. The output's `bytes_sent` counts what goes to str0m, after the filler strip (until 2026-11 each access unit with its filler). A publisher's offer (FFmpeg, a browser) is answered on its own H.264 and Opus PTs too — FFmpeg sends on PT 106 whatever the answer says. The answer advertises level 5.1 whatever level was offered (str0m does not narrow an H.264 level in an answer). bilbycast-relay's viewer distribution registers exactly the same set, since the edge's WHIP output publishes into it.
  - Through edge 0.114.0 the edge kept str0m's whole default set and added four level-5.1 H.264 entries beside its level-3.1 ones. That made str0m (up to 0.24; 0.26 warns and ignores the second claim) **panic** on every Chrome WHEP offer — taking the WHEP output down for all later viewers until the flow restarted — and on a server's single-PT H.264 answer (WHIP output, WHEP input); it answered a High 5.1 FFmpeg publish on a PT FFmpeg never sends, answered a Chrome publish with VP8 first and Opus off its own PT; edge to edge, a WHIP output wrote its H.264 on VP8's PT 96 and its Opus on PT 104, and a WHEP input's pull from another edge's WHEP output panicked the same way a browser's did.
  - A str0m panic while negotiating one peer now fails that peer alone: the request gets an error (the client modes back off and retry) and a `webrtc_negotiation_panic` Warning is raised (see [events-and-alarms.md](events-and-alarms.md#webrtc-webrtc)). Other peers, and later ones, are unaffected. Since str0m 0.26 this is defence in depth: no panic a peer's SDP reaches is known. An offer whose one RTX payload type repairs two H.264 ones, the last that panicked, is refused by str0m's SDP parser instead (400 `… SDP parse error: the offer is not valid SDP`, with `PT 103 has conflicting apt values 102 and 104 for mid: 0` in the edge's log).
  - **The edge's own WHIP / WHEP endpoints answer an offer at fault 400**, with a short `text/plain` reason (`WHEP offer refused: SDP parse error: …`, `… SDP accept error: …`, `… it accepts no H.264 video, and no Opus audio this output sends`), as the relay does. A fault of the edge's own (no socket, no input or output for the flow) stays a bare 500. Until 2026-10 every failure was the bare 500, empty-bodied.
  - **str0m 0.26** (up from 0.24.1) checks three things in an offer **and in an answer** that 0.24.1 let through: unique mids, a BUNDLE group listing the m-lines in number and in order, and an RTX payload type repairing only one payload type. (0.24.1 already refused, as it parsed it, an m-line without exactly one direction or without an `a=rtpmap` for a dynamic payload type; 0.26 now accepts a rejected m-line that lists no payload type.) A third-party peer's SDP that 0.24.1 took can be refused now — an offer with a 400 (`… SDP accept error: …` for the mids or the BUNDLE group, `… SDP parse error: the offer is not valid SDP` for the RTX payload type), an endpoint's answer as a failed WHIP publish or a WHEP input's `whep_answer_unusable`. Chrome 124's captured offers and FFmpeg 8.0 / 9.0's offer templates pass, in tests; OBS, GStreamer and hardware encoders are untested. On receive (WHIP input, WHEP input) an incomplete video frame waits for a complete one after it, its retransmission attempts and three round trips, and a sender that never sets the RTP marker bit on a frame's last packet is delivered **no video at all** (0.24 took such a frame at the next timestamp; Chrome, FFmpeg and OBS set it). H.264 filler data (NAL unit type 12), which str0m sends since 0.25, is stripped before str0m packetizes an access unit, as 0.24 dropped it: a CBR source's padding is not sent to a viewer.
  - **A peer that accepts no H.264** (a browser without it, a server that takes VP8 only) is decided at answer time, never after a 201. A WHEP viewer that offers Opus is admitted and **sent audio only** if the output has Opus to send (an `audio_encode`, or an Opus-in-TS source) and the viewer's audio m-line leads its offer's BUNDLE group; otherwise it is refused 400 — as is one with nothing this output sends (no Opus either, or a `video_only` output). One that comes before the output has read its source's PMT, with no `audio_encode`, is refused 400 `source_audio_unknown`, to retry: whether the source's audio is Opus is not known yet. Browsers put video first, and the BUNDLE tag is an m-line an answer may not reject (RFC 8843 §7.3.3): Chrome refuses such an answer ("Failed to setup RTCP mux"). The WHIP input refuses the same offers 400 — nothing it takes, or its BUNDLE tag refused — rather than answering 201 and holding the input for its setup deadline. The WHIP output deletes the session's resource and retries after its exponential backoff (1 s doubling to 30 s). Each raises a Warning `webrtc_no_h264`. Until 2026-10 such a viewer got a 201 and then nothing at all, and the WHIP output reconnected at once, endlessly, never deleting the resource. An m-line the answer rejects (port 0) lists format `0`, as Pion writes one. str0m writes it so itself since 0.25; up to 0.24 it left the line with no format, which RFC 3264 §6 forbids and its own parser refuses — no peer could apply that answer, not even for the audio it accepted — and the edge put the `0` in.
  - **Ended sessions are let go.** A WHEP viewer or a WHIP endpoint that closes its session (DTLS `close_notify`) is let go at once. A WHEP viewer that vanishes is let go once ICE has not heard from it for 15 s and a 15 s grace has run — about 30 s. The output's ICE-Lite agent recovers on the viewer's next nomination, so the grace keeps a viewer whose browser was suspended or backgrounded (verified up to 20 s), or whose network came back before the browser gave up; Chrome fails a connection about 15 s into unanswered checks and never recovers it (no ICE restart), so a longer network loss is not survived either way. Nothing is sent to a viewer while its ICE is down: str0m keeps the last nominated address, so a departed viewer used to be sent its full bitrate for the whole grace. Its audio and video are still encoded meanwhile, and only not written, so a viewer that comes back is sent both on one clock (an encoder stopped for the outage would resume where it stopped, and its audio would be late by the whole outage). A viewer's keyframe request (PLI / FIR) is answered with an IDR when `video_encode` runs on libx264, NVENC, QSV or VAAPI; RKMPP ignores the request (see [codec-matrix.md](codec-matrix.md)), so its viewers wait for the encoder's next natural IDR, and passed-through H.264 waits for the source's next one. NVENC and QSV answer only with ffmpeg-video-rs#7 in the build: before it they coded a non-IDR intra picture, which a browser does not take as a keyframe, and were left to their next natural IDR like RKMPP. A WHIP output's own agent is a full one, which gives an endpoint that vanishes up about 24 s after its last answered check; its session ends there, with no grace (an ICE-Lite endpoint never re-creates the pruned pair), and it publishes again after its backoff. Both send loops drive their session once a second when nothing is being sent, so a stalled source does not stop it. A WHEP viewer that has not connected is closed within 15–30 s — at the 30 s deadline, or when ICE gives up on the candidates its offer carried — with a Warning `webrtc_setup_timeout`. The client modes (WHIP output, WHEP input) back off 1 s, doubling to 30 s, before each new attempt, starting over only after a session that lasted 10 s: an endpoint that accepts each session and closes it is not reconnected to once a second for good. The WHEP input releases each pull's resource on the server (`DELETE` to the answer's `Location`) when the pull ends, however it ends — a session that closes, a handshake or answer that fails, the input stopping — and the WHIP output each publish's, however it ends, the output stopping included. Both wait for the reply inside their own task, bounded to 2 s, so a flow stop or a node shutdown sends the `DELETE` before the process exits; a 404 or 410 (the server has ended the session already) counts as released. Until 2026-10 the WHEP input sent no `DELETE`, and a server that caps its viewers kept a dead one for every reconnect; until 2026-11 it sent it in the background, which a node shutdown cut short, and a stopping WHIP output sent none, so the endpoint held the session until its ICE timed out (about 15 s on bilbycast-relay). Until 2026-10 str0m's report of either end was thrown away by the send loops: a departed viewer was sent the stream until the flow stopped, and a WHIP output whose endpoint closed the session never published again until the flow restarted.
  - **Upgrade order.** An edge built before this codec set — any tree before the codec-fix merge `5f71c4c` (main through `8f4bf2c`), and every release up to v0.113.0 — **panics in its WHIP output** on the answer a relay or an edge with this set gives it (`Pt locked multiple times: 110`, in `accept_answer`, which that build does not isolate), and the output stops until the flow restarts. A fixed WHIP output publishing into an old relay or edge works. **Upgrade every edge that carries a WHIP output first**, then the relays and the edges with WHIP inputs it publishes into. (Reproduced live, edge → relay and edge → edge. A WHEP pull between edges of the two generations was not tested across versions; an old WHEP output already panicked on another edge's pull, above, so upgrade both ends of one.)
- **Audio:** Opus passthrough by default. A WHIP or WHEP input's Opus is muxed into MPEG-TS for SRT/RTP/UDP outputs (the WHEP input muxed its video alone until 2026-10, so a pull lost its audio and a pull of a server sending no video published nothing; its layout now follows what the server sends — see [configuration-guide.md](configuration-guide.md#whep-input)) as stream_type `0x06` with the "Opus" registration descriptor and the Opus extension descriptor (`7F 02 80 code`, as ffmpeg writes it) naming one mono (`channel_config_code` 1) or stereo (2) stream. It is stereo when the sender's SDP declares `sprop-stereo=1` (RFC 7587; OBS does, Chrome does not), and otherwise what the session's first Opus packet's TOC says: a session that negotiated audio and whose video arrives first — every WHEP pull from bilbycast-relay, which primes a viewer with its cached IDR — has that video held until the packet comes, for 300 ms and 2 MiB at most, so the session's first PMT already names the count and the IDR goes out behind it, not dropped. The video of such a pull is timed from its live pictures, not from that IDR, where the pictures' `frame_num` shows it was cached ([configuration-guide.md](configuration-guide.md#a-pull-primed-with-a-cached-keyframe)). A session whose audio does not come in that time goes out listing the Opus as the TS did before (mono, unless an earlier session was stereo), and a stereo packet later lists it as stereo with a PMT version bump. Once stereo, the TS stays stereo for the input's life (a stereo decoder plays a mono packet on both channels, where a mono one folds a stereo packet down), so a reconnecting pull of a stereo feed runs on with no hold and no version bump. ffmpeg and GStreamer's `tsdemux` keep the channel count of the PMT they started on across a version bump on the same PID (verified on a mono-then-stereo republish), so a receiver already running when the count goes to stereo — a stereo packet after the hold, or a stereo publisher after a mono one — goes on decoding the stream as mono, folded down; one that starts after the change reads stereo. Until 2026-11 the PMT carried the registration alone, so GStreamer's `tsdemux` linked no audio pad ("Opus, but no extension descriptor") and ffmpeg read every publish as stereo. A publisher (or WHEP pull) after another runs on the same TS: continuity counters and PSI versions carry on, its timeline runs on from the last as the wall clock did, its first PCR — the step over the gap no PCR spanned — carries `discontinuity_indicator`, and a layout or channel count different from the last session's goes out with a PMT version bump. A session that would start behind a PTS already sent (the last sender's clock ran fast) is moved past it whole, both tracks by the distance that puts its first frame processed on the last PTS + 1, so its audio and video stay as far apart as they arrived. A track that this still leaves behind that point starts on it instead: its first frame arrived before the first frame processed (an IDR of several packets whose first packet came before an Opus packet that was handed over first), and it ends up closer to the other track than it arrived, by no more than it arrived ahead. No PTS goes behind one already sent. Until 2026-11 each publisher restarted CC, PTS and PCR from zero with no discontinuity_indicator, which the flow's TR 101 290 counted as CC and PCR errors, and the source-discontinuity watcher's DI landed one PCR late. An Opus-in-TS source — a WHIP or WHEP input's, or ffmpeg's `-c:a libopus -f mpegts` — goes out on a WebRTC output's audio track as the packets it carries — no decode or re-encode, each packet on the 48 kHz RTP clock from its PES's PTS (dropped with a one-time Warning until 2026-10). One mono or stereo Opus stream only: a multistream layout (more than two channels, or dual mono, from the PMT's Opus extension descriptor) is dropped with a Warning `opus_layout_unsupported` once per session. **Without `audio_encode`, AAC and other non-Opus sources going to a WebRTC output fall back to video-only.** Setting an `audio_encode` block (codec: `opus`) enables the Phase B chain: input AAC is decoded in-process via the Phase A `engine::audio_decode::AacDecoder` (FDK AAC by default, supporting AAC-LC/HE-AAC v1/v2/multichannel) and re-encoded as Opus via the Phase B `engine::audio_encode::AudioEncoder` (libopus through libavcodec, in-process, on any `media-codecs` build; the ffmpeg subprocess backend is reached only when `media-codecs` is compiled out), then written to the WebRTC audio MID via str0m — an MP2 / AC-3 / E-AC-3 / AAC-LATM or mono / stereo Opus source is decoded through libavcodec and re-encoded the same way. This is the marquee Phase A+B chain — **AAC RTMP contribution → Opus WebRTC distribution** — all inside one bilbycast-edge process with no external transcoder. Requires `video_only=false`; no ffmpeg binary is needed on a default build. The WebRTC output also accepts an optional companion `transcode` block: `transcode.channels` overrides the Opus encoder's channel count (unset keeps the source's, mixed down to stereo when it is wider: the Opus stream WebRTC negotiates is mono or stereo, and a 5.1 source used to open a multichannel encoder no peer reads; an AAC source wider than stereo, or PCE-signalled, used to be refused with a log line), and the full channel-routing matrix / per-channel gain surface works identically to the other outputs — see [transcoding.md](transcoding.md#transcode--channel-shuffle--sample-rate-conversion).
- **Audio track:** the program's first audio stream the output can publish (Opus, AAC, and on a `media-codecs` build MP2 / AC-3 / E-AC-3 / AAC-LATM — never AC-4; without `audio_encode`, the first Opus stream it passes through ahead of one it would have to re-encode) unless `audio_encode.source_audio_pid` pins another; releases up to 0.116.0 took the first audio stream whatever its codec, so an AC-4 first track published silence. A pin is taken only onto a track the output can publish, and otherwise leaves the output on the track it takes unpinned, with the Warning `audio_source_pid_not_found` whenever that is not the pin (releases up to 0.116.0 ignored the pin). When the program has no audio stream the output can publish — AC-4 only, or on a build without `media-codecs` nothing but MP2 / AC-3 / E-AC-3 / AAC-LATM / AC-4 — the output is on its first audio stream and raises the Warning `audio_codec_unpublishable` once for the output, not per viewer (not on a `video_only` output), and `silent_fallback` lays silence there; releases up to 0.116.0 said nothing, and their AC-4 frames held the silence off.
- **MPTS-aware outputs:** on an MPTS input, WHIP/WHEP outputs select program by `program_number` or (default) lock onto the lowest-numbered program in the PAT. Single-program by spec.
- **Interoperability:** Compatible with OBS, browsers, Cloudflare, LiveKit, and other standard WHIP/WHEP implementations.
- **Security:** Bearer token authentication on WHIP/WHEP endpoints, DTLS/SRTP encryption, ICE-lite for server modes.
- **NAT traversal:** Configurable `public_ip` and optional `stun_server` for ICE candidate advertisement.

### MXL (Media eXchange Layer) — behind the `mxl` feature

- **Direction:** Input and Output
- **Status:** Gated by the `mxl` Cargo feature, which is **OFF by default** (heavy build prerequisites — see [`mxl-integration-plan.md`](mxl-integration-plan.md) and `bilbycast-mxl-rs/CLAUDE.md`).
- **Variants:** three input variants and three output variants — `mxl_video` (V210 4:2:2 10-bit), `mxl_audio` (Float32 PCM @ 48 kHz), `mxl_anc` (RFC 8331 ANC) — mirroring the ST 2110-20/-30/-40 pattern over the EBU / Linux Foundation same-host shared-memory bus.
- **PTP:** mandatory at validation time (`master_clock = wallclock` is rejected on MXL flows). The boot probe dlopens `libmxl.so` and only advertises the `mxl-video` / `mxl-audio` / `mxl-anc` capability bits when it loads successfully.

### SDI (Blackmagic DeckLink) — behind the `sdi-decklink` feature

- **Direction:** Input and Output (config `type: "sdi"`)
- **Status:** Gated by the `sdi-decklink` Cargo feature — **off** in a plain
  `cargo build`, but compiled into every `*-full` release artefact (on both
  arches, when `DECKLINK_SDK_TOKEN` is present at build time). Also requires
  `media-codecs` (default on). Talks to the Blackmagic DeckLink SDK directly
  via a C++ shim through the sibling `bilbycast-decklink-rs` crate — **not**
  FFmpeg's `decklink` avdevice, which hides `bmdFrameHasNoInputSource` and
  makes a pulled cable indistinguishable from a live feed.
- **Input (capture):** UYVY422 8-bit capture → encoder (any backend:
  x264 / x265 / NVENC / QSV / VAAPI / `*_auto`) + embedded-PCM → AAC →
  shared `TsMuxer` → the flow's broadcast channel. VANC trigger/metadata
  extraction: SCTE-104/35 (→ SCTE-35 PID), SMPTE 12M ATC timecode, and
  CEA-608/708 caption presence. Signal-loss is surfaced as
  `sdi_signal_lost` / `sdi_signal_restored` events (the card's bars keep
  encoding so the TS stays up).
- **Output (playout):** broadcast → `TsDemuxer` → `VideoDecoder` →
  `pack_uyvy422` → DeckLink playout on the card's clock, with hardware A/V
  sync (video + audio placed from their own source PTS on a shared 90 kHz
  timeline) and optional SCTE-35→SCTE-104 VANC injection.
- **Clocking:** self-clocked, no PTP requirement; SDI flows take the
  Wallclock master-clock kind, with a per-input `SourcePcr` `ClockIdentity`
  (two un-genlocked ports are not co-clocked).
- **Runtime:** `libDeckLinkAPI.so` is `dlopen`ed by Blackmagic Desktop
  Video; the boot probe enumerates cards and advertises the `sdi-decklink`
  capability bit only on success. Per-port hardware health rides
  `HealthPayload.sdi_devices[]`. Full reference: [`docs/sdi.md`](sdi.md).

### Local-display output (HDMI / DisplayPort + ALSA) — the `display` feature

- **Direction:** Output only (config `type: "display"`)
- **Status:** Gated by the `display` Cargo feature (**on by default**,
  Linux-only effect). Decodes the flow's video + audio and renders to a KMS
  connector (HDMI / DisplayPort) plus an ALSA audio device — a confidence /
  playout monitor with no network egress.
- **Pipeline:** demux + decode (`VideoDecoder` + AAC/MP2/AC-3/E-AC-3/Opus
  audio) → KMS/DRM atomic-commit page flip (zero-copy VAAPI DMA-BUF scanout
  where available, CPU-blit fallback otherwise) + blocking ALSA playback.
  A/V sync is audio-master (the ALSA write clock drives the display task's
  dup/drop). Optional audio-bars overlay, HDR-on-HDR passthrough with
  HDR-on-SDR tonemap fallback, and bob deinterlacing.
- **Runtime:** capability `"display"` advertised only when the feature is on
  **and** ≥ 1 KMS connector enumerates; `HealthPayload.display_devices`
  carries the connector list for the manager UI's dropdown.

## MPEG-TS Program Handling

### MPTS / SPTS Support
- **All TS-carrying inputs** (UDP, RTP, SRT) accept both **SPTS** (single-program) and **MPTS** (multi-program) transport streams. Non-TS inputs (RTMP, RTSP, WebRTC) synthesise a single-program TS internally.
- **TS-native outputs** (UDP, RTP, SRT, HLS) pass the full MPTS through by default. Each output may opt into a per-program filter via `program_number`, which rewrites the PAT to a single-program form and drops packets for every PID that isn't part of the selected program. FEC (2022-1) and hitless redundancy (2022-7) protect the filtered bytes, so receivers see a valid SPTS.
- **Re-muxing outputs** (RTMP, WebRTC) and the **thumbnail generator** honour the same `program_number` field to select which program's elementary streams to extract. The default (unset) locks onto the lowest `program_number` in the PAT for deterministic behaviour.
- **Per-output scope:** one flow can fan an MPTS out to multiple outputs, each locked onto a different program, while a sibling output forwards the full MPTS unchanged.
- See [configuration-guide.md — MPTS → SPTS filtering](configuration-guide.md#mpts--spts-filtering) for the full behaviour matrix.

### Flow Assembly (PID bus — build fresh SPTS / MPTS from N inputs)

A flow can optionally carry an `assembly` block (`kind = spts | mpts | passthrough`) that builds a fresh MPEG-TS from elementary streams pulled off any of the flow's inputs. Every output type consumes the assembled TS unchanged — there is **no output-type gate** (any of UDP / RTP / SRT / RIST / RTMP / HLS / CMAF / CMAF-LL / WebRTC works). Slot sources are `pid` (explicit `(input_id, source_pid)`), `essence` (first video/audio/subtitle/data off a named input), or `hitless` (a merger over two carriers of the same ES: primary-preference failover by default, or SMPTE 2022-7 seq-aware dedup + gap-fill with `mode: seq_aware` on legs from RTP or RIST inputs). PCM / AES3 inputs (ST 2110-30, ST 2110-31, `rtp_audio`) become TS carriers for the bus when their input-level `audio_encode` is set (`aac_lc` / `he_aac_v1` / `he_aac_v2` / `s302m`). Runtime hot-swap via `UpdateFlowAssembly` (PMT version bumps mod 32, PAT only when the program set changes). See [configuration-guide.md — Flow Assembly (PID bus)](configuration-guide.md#flow-assembly-pid-bus--spts--mpts-from-n-inputs) for the full schema and rules.

### TS output PID remap (`pid_map`)
- TS-carrying outputs (`udp`, `rtp`, `srt`, `rist`, `hls`, `bonded`) accept an optional `pid_map: { src: tgt }` that rewrites PIDs on egress (PAT / PMT CRCs recomputed). ≤ 256 entries, PIDs in `0x0010..=0x1FFE`, bijective (no source or target collides with another), source ≠ target. Use for downstream systems with hard-coded PID expectations that don't match the upstream (or assembly's `out_pid`) layout.

## Monitoring and Analysis

### TR-101290 Transport Stream Analysis
- Priority 1: Sync byte, continuity counter, PAT/PMT presence
- Priority 2: TEI, PCR discontinuity, PCR accuracy
- Runs as independent broadcast subscriber (zero jitter impact)

### MPEG-TS Program Analysis
- Parses PAT and every PMT from the input broadcast channel
- Reports **per-program stream breakdown** in the manager UI: each program's video PIDs (codec, resolution, frame rate, profile, level) and audio PIDs (codec, sample rate, channels, language)
- Handles PAT/PMT version bumps and programs coming/going mid-stream
- `program_count` in stats reflects the number of programs advertised in the PAT

### VSF TR-07 Awareness
- Auto-detects JPEG XS (stream type 0x61) in PMT
- Reports TR-07 compliance status via API and dashboard
- Enable with `tr07_mode: true` in RTP input config

### SMPTE Trust Boundary Metrics (RP 2129)
- Inter-arrival time (IAT): min/max/avg per reporting window
- Packet delay variation (PDV/jitter): RFC 3550 exponential moving average
- Filtered PDV (CMAX): peak-to-peak filtered metric
- Source IP filtering (C5), payload type filtering (U4), rate limiting (C7)
- DSCP/QoS marking (C10)
- Flow health derivation (M6): Healthy/Warning/Error/Critical

## Cargo Features

The canonical feature table — every flag, its default, build prerequisites, and licensing implications — lives in the monorepo root [`CLAUDE.md`](../../CLAUDE.md) ("Feature Flags"). It is **not** the case that "all features are enabled by default." The real default set (per `Cargo.toml`) is:

```
default = ["tls", "webrtc", "fdk-aac", "media-codecs", "replay", "display"]
```

| Feature | Description |
|---------|-------------|
| `tls` | RTMPS (RTMP over TLS) + HTTPS via `rustls`/`tokio-rustls` |
| `webrtc` | WebRTC WHIP/WHEP input and output via `str0m` |
| `fdk-aac` | In-process AAC decode/encode (Fraunhofer FDK AAC) |
| `media-codecs` | FFmpeg/libavcodec base layer: CPU video decode, Opus/MP2/AC-3 audio, JPEG thumbnails, HW probe scaffolding |
| `replay` | Continuous flow recording to disk + clip playback as a fresh input |
| `display` | Local-display output (HDMI / DisplayPort + ALSA), Linux-only |

Everything outside that `default` list is **off** in a plain `cargo build`: the video encoders (`video-encoder-x264` / `-x265` / `-nvenc` / `-qsv` / `-vaapi` / `-rkmpp`) and their HW-decoder counterparts (`video-decoder-nvdec` / `-qsv` / `-vaapi` / `-rkmpp`), the `video-encoders-full` composite, `multiviewer`, `mxl` (with its `mxl-not-built` CI sub-toggle), `sdi-decklink`, `rga-transfer`, `hardware-monitor-nvml`, `ptp-internal` and `aac-symphonia` (the pure-Rust AAC decoder for a build without `fdk-aac`, which no artefact uses). The published release artefacts turn on different subsets: `multiviewer` and `mxl` are requested on all three; `sdi-decklink` on the two `*-linux-full` builds only; the Rockchip trio (`video-encoder-rkmpp` / `video-decoder-rkmpp` / `rga-transfer`) on `aarch64-linux-rockchip` only; `hardware-monitor-nvml` and `ptp-internal` on none of them. See root `CLAUDE.md` for the full matrix.

## Configuration Examples

See the `config_examples/` directory for JSON configuration examples for each protocol type.

## Architecture Notes

- All outputs subscribe to a shared broadcast channel independently
- Slow outputs receive `Lagged` errors and drop packets — they never block the input or other outputs
- TCP-based outputs (RTMP, HLS) use an mpsc bridge pattern to keep TCP operations off the broadcast receive path
- All monitoring (TR-101290, IAT/PDV, TR-07) runs on independent analyzer tasks with zero impact on the data plane
- **Seamless input switching:** flows with multiple inputs use a TS continuity fixer that lets the new input's CCs pass through (a clean-break CC jump at the cut), injects the new input's cached PAT/PMT (version-bumped to force receivers to re-parse), forwards all packets immediately, and — for inputs with ingress `video_encode` — asks the re-encoder to emit an IDR on its first post-switch frame so decoders can resync without waiting for a natural keyframe. **Fully format-agnostic — inputs can use different codecs, containers, and transports** (e.g., H.264 on one input, H.265 on another, JPEG XS on a third, uncompressed ST 2110 on a fourth). Works for any video (H.264, HEVC, JPEG XS, JPEG 2000, uncompressed), any audio (AAC, HE-AAC, Opus, MP2, AC-3, LPCM, SMPTE 302M, ST 2110-30/-31), ancillary data (ST 2110-40), or any future format. For non-TS transports (raw ST 2110 RTP, `rtp_audio`, MXL audio) the switch mechanism works identically, and the fixer leaves the payload unchanged except for one bit: while a DI is pending (on any PID after a switch, on that PID after a source discontinuity), a 188-byte stride that happens to start 0x47 and parse as a PCR has its discontinuity-indicator bit set. Visible switch latency is one to two frames for both passthrough and ingress-transcoded inputs. Zero overhead on single-input flows.
