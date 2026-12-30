# bilbycast-edge

> 🌐 Learn more at **[bilbycast.com](https://bilbycast.com)** — the official website for the Bilbycast broadcast media transport suite.

Media transport edge node supporting SRT, RIST Simple Profile (VSF TR-06-1), RTP, UDP, RTMP, RTSP, HLS, and WebRTC (WHIP/WHEP) protocols, plus SMPTE ST 2110-30/-31/-40 (Phase 1 audio + data) and ST 2110-20/-23 (Phase 2 uncompressed video, RFC 4175 YCbCr-4:2:2 at 8/10-bit). Inputs, outputs, and flows are independently configurable top-level entities: inputs and outputs live in their own config arrays with stable IDs, and flows reference them via `input_ids` + `output_ids`. A flow may have multiple inputs (one active at a time, zero-gap seamless switching via `POST /api/v1/flows/{id}/activate-input`) fanning out to multiple outputs, with SMPTE 2022-1 FEC and SMPTE 2022-7 hitless redundancy (including 2022-7 Red/Blue dual-network support for ST 2110).

Full MPTS (multi-program transport stream) support end-to-end on UDP/RTP/SRT/HLS with optional per-output `program_number` down-selection for extracting a single program as a rewritten SPTS. RTMP/WebRTC outputs and the thumbnail generator lock onto a chosen program deterministically. A flow-level `thumbnail_program_number` picks which program feeds the manager UI preview.

Supports NMOS IS-04 (Discovery & Registration), IS-05 (Connection Management), IS-08 (Audio Channel Mapping), and BCP-004 receiver capabilities — optionally auth-protected — with mDNS-SD `_nmos-node._tcp` registration for integration with broadcast control systems. Exposes Prometheus `/metrics` for monitoring and WHIP/WHEP signaling endpoints for WebRTC.

## Supported Protocols

| Protocol | Input | Output | Notes                                          |
|----------|-------|--------|-------------------------------------------------|
| SRT      | Yes   | Yes    | Caller, listener, rendezvous modes; AES-128/192/256 encryption (CTR or GCM); Stream ID access control; SRT FEC (row/col/staircase, ARQ modes); 2022-7 redundancy. Optional `audio_encode` / `video_encode` + companion `transcode` blocks. **`transport_mode: "audio_302m"`** for SMPTE 302M LPCM-in-MPEG-TS (output side; input demux deferred) |
| RIST     | Yes   | Yes    | Simple Profile (VSF TR-06-1:2020), RTCP NACK-driven retransmission, dual-leg 2022-7, pure-Rust `bilbycast-rist`, wire-verified interop with librist 0.2.11. Same optional `audio_encode` / `video_encode` / `transcode` as SRT |
| RTP      | Yes   | Yes    | RTP-wrapped over UDP; unicast and multicast; SMPTE 2022-1 FEC; DSCP QoS; optional `audio_encode` / `video_encode` / `transcode` |
| UDP      | Yes   | Yes    | Raw MPEG-TS over UDP; unicast and multicast; DSCP QoS marking; optional `audio_encode` / `video_encode` / `transcode`. **`transport_mode: "audio_302m"`** for SMPTE 302M LPCM-in-MPEG-TS |
| RTMP     | Yes   | Yes    | H.264/AAC + HEVC via Enhanced RTMP v2 (`hvc1`); accepts plain RTMP publish from OBS/ffmpeg; publishes over RTMP or RTMPS (TLS); optional `audio_encode` (AAC-LC / HE-AAC v1/v2) and `video_encode` (H.264 / HEVC via libx264 / libx265 / NVENC) |
| RTSP     | Yes   | No     | Pull H.264/H.265 from IP cameras/media servers; TCP/UDP transport; auto-reconnect |
| HLS      | No    | Yes    | Segment-based egress; supports HEVC/HDR; in-process TS audio remuxing (default `media-codecs` feature); optional `audio_encode` per-segment re-encode (AAC family / MP2 / AC-3) |
| WebRTC   | Yes   | Yes    | WHIP/WHEP (both client and server modes) via pure-Rust `str0m`; H.264 video + Opus audio (enabled by default); optional `audio_encode` (AAC → Opus in-process) and `video_encode` (H.264-only target — HEVC source auto-decoded and re-encoded to H.264 so browsers can play it) |
| **SMPTE ST 2110-30** | Yes | Yes | RFC 3551 PCM audio (L16/L24); 2022-7 Red/Blue dual-network; PTP slave via external `ptp4l`. Optional per-output `transcode` block (sample-rate / bit-depth / channel routing) |
| **SMPTE ST 2110-31** | Yes | Yes | AES3 transparent audio (24-bit), preserves Dolby E and AES3 sub-frame bits |
| **SMPTE ST 2110-40** | Yes | Yes | RFC 8331 ancillary data (SCTE-104, SMPTE 12M timecode, CEA-608/708 captions) |
| **SMPTE ST 2110-20** | Yes | Yes | Uncompressed video (RFC 4175 YCbCr-4:2:2 at 8/10-bit); 2022-7 Red/Blue dual-network. Inputs re-encode to H.264/HEVC via `video_encode` (requires a compiled-in software/NVENC encoder); outputs decode and scale to 4:2:2 planar for RFC 4175 packetization |
| **SMPTE ST 2110-23** | Yes | Yes | Multi-stream single-essence video — 2SI and sample-row partition modes; otherwise same pipeline as -20 |
| **`rtp_audio`** | Yes | Yes | Generic RFC 3551 PCM-over-RTP — wire-identical to ST 2110-30 but **no PTP requirement**, sample rates 32 / 44.1 / 48 / 88.2 / 96 kHz. For radio contribution, talkback, ffmpeg / OBS interop. Same `transcode` block as ST 2110-30. Output supports `transport_mode: "audio_302m"` (RTP/MP2T encapsulation per RFC 2250) |
| **Media Player** | Yes | No | File-backed input — replays MPEG-TS / MP4 / MOV / still images from the edge's media library as a paced fresh MPEG-TS feed. Playlist with `loop_playback` + `shuffle`. 4 GiB per file, 16 GiB library cap, library path resolved via `BILBYCAST_MEDIA_DIR`. Files are uploaded over the manager's chunked REST endpoint (`POST /api/v1/nodes/{id}/media/upload`). Designed to drop onto a PID-bus Hitless leg as an automatic fallback to a live primary |
| **CMAF / CMAF-LL** | No | Yes | Fragmented-MP4 egress over HTTP PUT with HLS + DASH manifests and optional ClearKey CENC; `low_latency: true` + `chunk_duration_ms` emits one `moof+mdat` chunk per chunk into a chunked-transfer PUT. Full reference: [`docs/cmaf.md`](docs/cmaf.md) |
| **SDI** | Yes | Yes | Blackmagic DeckLink capture + playout on the card's own clock (no PTP). Behind the `sdi-decklink` Cargo feature — off in a plain `cargo build`, compiled into both `*-full` release artefacts. `libDeckLinkAPI.so` is `dlopen`ed at boot, so a host with no card simply does not advertise it. Full reference: [`docs/sdi.md`](docs/sdi.md) |
| **Display** | No | Yes | Local-display playout — decodes the flow and renders to a KMS connector (HDMI / DisplayPort) plus an ALSA device, for confidence monitoring with no network egress. Behind the `display` Cargo feature (on by default, Linux-only effect) |
| **MXL** (`mxl_video` / `mxl_audio` / `mxl_anc`) | Yes | Yes | EBU / Linux Foundation Media eXchange Layer — same-host shared-memory essence, mirroring the ST 2110-20/-30/-40 split (V210 4:2:2 10-bit / Float32 PCM @ 48 kHz / RFC 8331 ANC). PTP-disciplined: an MXL flow auto-selects the PTP master clock, keyed on the per-input `clock_domain` (validated `0..=127`) — config validation bounds that domain but does not itself refuse a flow whose `master_clock` is pinned elsewhere. Behind the `mxl` Cargo feature (off by default — heavy build prerequisites) |
| **Bonded** | Yes | Yes | Media-aware multi-path aggregation over N ≥ 2 heterogeneous links (UDP + QUIC legs), with cross-leg ARQ + FEC. Requires a bilbycast node at both ends. Full reference: [`docs/bonding.md`](docs/bonding.md) |
| **Replay** | Yes | No | Plays a clip out of a flow's continuous disk recording as a fresh paced MPEG-TS input; cue / play / stop / speed / step / scrub route to it over the per-flow replay command channel; the in/out marks that mint a clip are a recorder-side command instead. Behind the `replay` Cargo feature (on by default). Full reference: [`docs/replay.md`](docs/replay.md) |
| **Mosaic** | Yes | No | The multiviewer compositor's stream head — composites N node-local inputs into one canvas (capped at 1920x1080 and 64 tiles) and publishes it as an ordinary MPEG-TS flow source. Behind the `multiviewer` Cargo feature (off in `cargo build`, requested by all three release artefacts) and requires a `video-encoder-*` backend. Full reference: [`docs/multiviewer.md`](docs/multiviewer.md) |
| **Test Pattern** | Yes | No | Synthetic colour-bar / test raster with optional screen-ID text, tone / beep ident and an A/V-sync sweep, muxed as a paced MPEG-TS. No source required |

**Compressed-audio bridge (Phase A + Phase B):** AAC contribution audio
carried in MPEG-TS over RTMP / RTSP / SRT / UDP / RTP can be decoded
in-process (Phase A) and either land into the PCM-only ST 2110 /
`rtp_audio` / SMPTE 302M outputs, or be re-encoded (Phase B) into AAC,
HE-AAC v1/v2, Opus, MP2, or AC-3 for the RTMP, HLS, WebRTC, **and SRT /
RIST / UDP / RTP TS outputs**. TS outputs rewrite only the audio ES and
PMT stream_type in place via the streaming `TsAudioReplacer`; video and
other PIDs pass through untouched. Every output that accepts
`audio_encode` also accepts an optional companion `transcode` block
(channel shuffle / sample-rate / bit-depth conversion) — `transcode`
wins on conflicting fields.
**Default (`fdk-aac` + `media-codecs` features):** decode and AAC
encode use Fraunhofer FDK AAC in-process (via `bilbycast-fdk-aac-rs`) —
AAC-LC, HE-AAC v1/v2, multichannel up to 7.1. Opus / MP2 / AC-3 use
in-process libavcodec (via `bilbycast-ffmpeg-video-rs`). **No external
ffmpeg binary required.** **Fallback (features disabled):** decode uses
`symphonia-codec-aac` (pure Rust, AAC-LC mono/stereo only), which needs the
opt-in `aac-symphonia` feature in place of `fdk-aac`; encode uses ffmpeg
subprocess. The marquee chain is **AAC RTMP contribution → Opus
WebRTC distribution** in a single bilbycast-edge process. See
[`docs/audio-gateway.md`](docs/audio-gateway.md).

**Video transcoding (Phase 4):** SRT, RIST, UDP, RTP, RTMP, **and
WebRTC** outputs accept an optional `video_encode` block. TS-carrying
outputs run `TsVideoReplacer` (source H.264/HEVC → decode → re-encode →
re-mux, with a fresh PMT when the codec family changes); RTMP emits
classic FLV for H.264 and Enhanced RTMP v2 `hvc1` for HEVC; WebRTC is
H.264-only target (browsers do not decode HEVC — HEVC source is
auto-transcoded to H.264). HLS `video_encode` is the only remaining
deferred transport. Software encoders (libx264 / libx265) are opt-in
via the `video-encoder-x264` / `video-encoder-x265` Cargo features and
are GPL-2.0-or-later — binaries built with them are an AGPL-3.0-or-later
combined work. NVENC (`video-encoder-nvenc`) is LGPL-clean at the API
layer. The composite `video-encoders-full` feature bundles all three
and is used by the `*-linux-full` release channel. See
[`docs/transcoding.md`](docs/transcoding.md) for the licensing and
capability matrix.

**Output delay:** SRT, RIST, RTP, and UDP outputs accept an optional
`delay` block for synchronizing parallel output paths with different
processing latencies (e.g., a clean feed alongside a
commentary-processed feed). `fixed` (0-10000 ms) and `target_ms`
(1-10000 ms) are the same delay: each packet leaves `ms` after the input
received it (after the output took it, on an RTMP, WebRTC or replay
input). `target_frames` is that many video frames at the frame rate
detected when the output starts, else `fallback_ms`. Each output holds at
most 64 MiB; a delay that needs more at the stream's rate drops packets
into `packets_dropped` and raises a Warning `output_delay_overflow`. See
[configuration-guide.md § Output delay](docs/configuration-guide.md#output-delay).

**PES Switch (node-wide ES bus + access-unit-aligned splice):** the
PID bus is **node-wide** — any flow's assembly can pull elementary
streams from inputs owned by sibling flows on the same edge, with a
master-clock-identity preflight that refuses cross-PTP-domain /
cross-PCR-PLL combinations before the WS round-trip. One edge becomes
a full distribution matrix — fan one input's program out to N flows
without dropping any other flow. `SlotSource::Switch` slots accept
`splice_mode = "pes_aligned"` (default `pmt_bump`): audio splices wait
for the next PUSI=1 PES with monotonically-past PTS, video splices
additionally require an H.264 / HEVC IDR. AAC ADTS, AAC LATM, H.264
SPS, and HEVC SPS sentinels refuse the splice on codec-parameter
mismatch and fall back to PmtBump with a structured Warning event.
Per-switch `splice_mode_override` on `ActivateInput` (REST or WS)
overrides each slot's config-time mode for a single Take. Manager-side
authoring is the [Node Bus Matrix](https://docs.bilbycast.com/manager/node-bus/) —
a three-pane crosspoint UI with click-to-wire + drag-and-drop and
salvo export to a Switcher preset.

## Quick Start

### Option 1: Standalone (no monitoring)

1. **Prerequisites**: Install the [Rust toolchain](https://rustup.rs/) (stable, edition 2024). On Linux, also install the build-time system packages:
   ```bash
   sudo apt install build-essential cmake make clang libclang-dev pkg-config \
                    libssl-dev g++ libasound2-dev
   ```
   `libasound2-dev` is the link-time dep of the on-by-default `display` Cargo feature (HDMI / DisplayPort + ALSA confidence-monitor playout); `drm-rs` is a pure-Rust ioctl crate (no libdrm-dev needed) and connector enumeration walks `/sys/class/drm` via std::fs (no libudev-dev needed). Building the `*-linux-full` variant additionally needs `libx265-dev libnuma-dev` (libx265 + libnuma are statically linked) plus a from-source static `libx264.a` (Debian/Ubuntu's `libx264-dev` ships no static archive), and `libvpl-dev` on x86_64 for QSV — full per-variant matrix in [docs/installation.md](docs/installation.md).

2. **Build**:
   ```bash
   cargo build --release
   ```

3. **Create a config file** (`config.json`) with independent inputs, outputs, and flows that reference them:
   ```json
   {
     "version": 2,
     "server": { "listen_addr": "0.0.0.0", "listen_port": 8080 },
     "monitor": { "listen_addr": "0.0.0.0", "listen_port": 9090 },
     "inputs": [
       {
         "id": "srt-in-1",
         "name": "SRT Listener",
         "active": true,
         "type": "srt",
         "mode": "listener",
         "local_addr": "0.0.0.0:9000",
         "latency_ms": 120
       }
     ],
     "outputs": [
       {
         "id": "rtp-out-1",
         "name": "RTP Output",
         "active": true,
         "type": "rtp",
         "dest_addr": "192.168.1.100:5004"
       }
     ],
     "flows": [
       {
         "id": "srt-to-rtp",
         "name": "SRT Input to RTP Output",
         "enabled": true,
         "input_ids": ["srt-in-1"],
         "output_ids": ["rtp-out-1"]
       }
     ]
   }
   ```

4. **Start the node**:
   ```bash
   ./target/release/bilbycast-edge --config config.json
   ```

5. **Access the monitor dashboard** at `http://localhost:9090` (requires `monitor` section in config).

6. **Access the REST API** at `http://localhost:8080`.

### Option 2: With API Authentication (for Prometheus / external monitoring)

1. Follow build steps from Option 1.

2. **Create a config file** (`config.json`) with server settings, and a **secrets file** (`secrets.json`) with auth credentials:

   **config.json**:
   ```json
   {
     "version": 2,
     "server": {
       "listen_addr": "0.0.0.0",
       "listen_port": 8080
     },
     "inputs": [],
     "outputs": [],
     "flows": []
   }
   ```

   **secrets.json** (set `chmod 600 secrets.json`):
   ```json
   {
     "version": 2,
     "server_auth": {
       "enabled": true,
       "jwt_secret": "your-secret-key-at-least-32-characters",
       "token_lifetime_secs": 3600,
       "clients": [
         {
           "client_id": "prometheus",
           "client_secret": "a-strong-random-secret",
           "role": "monitor"
         },
         {
           "client_id": "admin-tool",
           "client_secret": "another-strong-secret",
           "role": "admin"
         }
       ],
       "public_metrics": true
     }
   }
   ```

   > **Tip**: You can also place the `auth` section inside `config.json` under `server` for convenience — it will be automatically migrated to `secrets.json` on first startup.

3. **Start the node**.

4. **Obtain a JWT token** via the OAuth 2.0 client credentials endpoint:
   ```bash
   curl -X POST http://localhost:8080/oauth/token \
     -d 'grant_type=client_credentials&client_id=prometheus&client_secret=a-strong-random-secret'
   ```

5. **Use the token** to access protected API endpoints:
   ```bash
   curl -H "Authorization: Bearer <token>" http://localhost:8080/api/v1/stats
   ```

6. **Configure Prometheus** to scrape `/metrics` with the Bearer token, or integrate with any monitoring system that supports REST API with JWT auth.

7. When `public_metrics` is `true`, `/metrics` and `/health` are accessible without authentication.

### Option 3: Connected to bilbycast-manager

1. Follow build steps from Option 1.

2. **Get a registration token** from the manager (Dashboard -- register a new node, or use the manager API to create a node entry).

3. **Create a config file** with the `manager` section:

   **config.json**:
   ```json
   {
     "version": 2,
     "server": { "listen_addr": "0.0.0.0", "listen_port": 8080 },
     "manager": {
       "enabled": true,
       "urls": ["wss://manager-host:8443/ws/node"]
     },
     "inputs": [],
     "outputs": [],
     "flows": []
   }
   ```

   **secrets.json** (optional — or use the setup wizard instead):
   ```json
   {
     "version": 2,
     "manager_registration_token": "<token-from-manager>"
   }
   ```

   > **Tip**: You can also place the `registration_token` inside `config.json` under `manager` — it will be automatically migrated to `secrets.json` on first startup.

   > **`urls` is a list, and there is no scalar form.** Single-manager deployments still use a one-element array — there is no `url` alias and no migration, so a config carrying the old scalar fails to start with `` missing field `urls` ``. The list takes 1–16 entries, each must start with `wss://` (plaintext `ws://` is rejected at load), each is capped at 2048 characters, and duplicates are rejected. The node connects to `urls[0]` first and rotates to the next entry on every close or auth failure, waiting a flat 5 s between attempts — the delay never escalates, so there is no exponential back-off to reset. The cursor advances regardless of outcome, so a flapping primary does not starve the standbys.

4. **Start the node** -- it connects to the manager, authenticates with the registration token, and receives a permanent `node_id` and `node_secret`.

5. **The node appears** in the manager dashboard and can be configured and monitored remotely. Commands from the manager (create/update/delete input, create/update/delete output, create/update/delete flow, start/stop flow, rotate secret) are executed automatically.

6. **Credentials are saved automatically** after registration: `node_id` goes to `config.json`, `node_secret` goes to `secrets.json` (with `0600` permissions). The `registration_token` is cleared. On subsequent starts, the node reconnects using the saved credentials. The connection uses exponential backoff (1s to 60s) for automatic reconnection.

### Option 4: Browser-based setup (field deployment)

For COTS hardware deployed at venues where SSH access is impractical:

1. Follow build steps from Option 1. Start the node with `--bind-addrs 0.0.0.0,[::]` (or set `server.listen_addrs` in config.json). A fresh or absent config defaults to loopback-only — `127.0.0.1` + `[::1]` on port 8080 — so `http://<edge-ip>:8080/setup` is unreachable from another machine without it. `--bind` alone is **not** enough on a fresh config: it sets only the legacy scalar `server.listen_addr`, which `effective_listen_addrs()` ignores while the default `listen_addrs` list is present. Opening the listener to the LAN should be paired with enabling `server.auth`.

2. **Open the setup wizard** in a browser at `http://<edge-ip>:8080/setup`.

3. **Fill in the form**: device name, API listen address/port, manager URL, registration token, whether to accept self-signed certificates, and — for any browser that is not on the node itself — the **Setup Token** (see below).

4. **Save** -- the configuration is written to disk.

5. **Restart the service** to apply the new settings (e.g., `systemctl restart bilbycast-edge`).

The setup wizard is enabled by default (`setup_enabled: true` in config). It auto-disables itself (writing `setup_enabled: false` to disk) as soon as the node completes its first successful registration with a manager, so `/setup` stops accepting reconfiguration after provisioning. Operators can also flip the flag manually. **The wizard page loads without credentials, but saving is authenticated**: a POST from a non-loopback address must carry `Authorization: Bearer <setup_token>` or it is refused `401` — only `127.0.0.0/8` and `::1` callers bypass the check, so the browser workflow above needs the token. It is a one-shot 256-bit value generated on first boot and printed to stdout, re-printable with `bilbycast-edge --config <path> --print-setup-token`; paste it into the wizard's **Setup Token** field. It is cleared automatically on the node's first successful manager registration. See [`docs/installation.md`](docs/installation.md) for the `curl` recipe and the reverse-proxy caveat (a proxy that rewrites the source address to `127.0.0.1` defeats the loopback bypass).

## CLI Options

```
bilbycast-edge [OPTIONS]

Options:
  -c, --config <PATH>         Path to configuration file [default: ./config.json]
  -p, --port <PORT>           Override API listen port
  -b, --bind <ADDR>           Override API listen address (legacy single-address override)
      --bind-addrs <ADDRS>    Override API dual-stack listener addresses, comma-separated
                              (e.g. `0.0.0.0,[::]`). Takes precedence over --bind and over
                              the config file's server.listen_addr / server.listen_addrs;
                              v6 entries get IPV6_V6ONLY=1 so they coexist with v4 on the
                              same port
      --monitor-port <PORT>   Override monitor dashboard port
  -l, --log-level <LEVEL>     Log level: trace, debug, info, warn, error [default: info]
      --print-setup-token     Print the one-shot setup-wizard bearer token from the loaded
                              secrets file and exit (for when the first-boot banner was missed)
      --print-capabilities    Print this binary's compiled-in Cargo features and the
                              capability list it would advertise to the manager, then exit.
                              Loads no config, opens no socket, runs no hardware probe — the
                              release workflow's `Verify binary` step relies on that
  -V, --version               Print version
  -h, --help                  Print help
```

## Documentation

**Getting started**

- [Installing bilbycast-edge](docs/installation.md) — install bundle, systemd unit, first boot, the setup-wizard recipes
- [Configuration Guide](docs/configuration-guide.md) — **authoritative** config reference: annotated examples for every input and output type, kept current with the shipping code
- [Configuration Reference](docs/CONFIGURATION.md) — legacy/superseded field reference; consult the Configuration Guide above first
- [Architecture](docs/architecture.md) — internal structure of the edge process

**Protocols and I/O**

- [Supported Protocols](docs/supported-protocols.md) — protocol matrix with feature lists
- **[Audio Gateway Guide](docs/audio-gateway.md)** — bridging PCM audio between studios, transcoding, talkback, radio contribution, and SMPTE 302M LPCM-in-MPEG-TS over SRT/UDP/RTP. Read this if you're using Bilbycast for any audio that isn't strict byte-identical ST 2110-30 passthrough.
- [SMPTE ST 2110](docs/st2110.md) — ST 2110-30/-31/-40 architecture, validation rules, PTP integration
- [CMAF / CMAF-LL Output](docs/cmaf.md) — fragmented-MP4 egress, low-latency chunking, ClearKey CENC
- [Native SDI I/O](docs/sdi.md) — Blackmagic DeckLink capture and playout
- [Replay Server](docs/replay.md) — continuous flow recording and clip playback as a fresh input
- [Multiviewer](docs/multiviewer.md) — the mosaic compositor and stream head
- [Multi-Path Bonding](docs/bonding.md) — config schema, worked examples, tuning guidance
- [Transcoding reference](docs/transcoding.md) — `audio_encode` + `transcode` + `video_encode`
- [Codec matrix](docs/codec-matrix.md) — encoder / decoder support per backend, chroma, bit depth and host class
- [NMOS](docs/nmos.md) — IS-04 / IS-05 / IS-08 / BCP-004 surface, mDNS-SD registration, channel mapping

**Clocking and pacing**

- [Clocking and A/V sync](docs/clocking.md) — master clocks, PCR generation, lipsync trim, cross-node egress alignment
- [Wire pacing](docs/wire-pacing.md) — the SCHED_FIFO releaser, the opt-in SO_TXTIME + ETF qdisc tier, and how to set one up
- [PTP operator mode](docs/ptp.md) — `ptp4l` integration, grandmaster setup, lock monitoring

**Operations and security**

- [Events and Alarms](docs/events-and-alarms.md) — operational event reference
- [API Reference](docs/api-reference.md) — REST and WebSocket API
- [API Security](docs/api-security.md) — TLS, JWT, RBAC, ingress filters
- [Security model](docs/security.md) — trust roots, release signing, manual verification with cosign
- [Remote upgrade](docs/upgrade.md) — manager-driven binary upgrades, manifest schema, boot watchdog
- [Prometheus metrics reference](docs/metrics.md) — the `/metrics` surface
- [Firewall patterns](docs/firewall.md) — which ports each protocol needs, in which direction
- [Production tuning](docs/production-tuning.md) — host tuning for low-latency production
- [Cellular uplink telemetry](docs/cellular.md) — ModemManager modems and RutOS routers
- [Starlink dish telemetry](docs/starlink.md) — dish gRPC `get_status` polling

## Licensing

bilbycast-edge is **dual-licensed**:

- **AGPL-3.0-or-later** for open-source users — free for review, private use, small-scale deployment, and any use where you are comfortable releasing the source of your modifications and any network service built on top of bilbycast under AGPL terms. See [LICENSE](LICENSE).
- **Commercial licence** from Softside Tech Pty Ltd for OEMs, hardware integrators, SaaS providers, and commercial customers who need to ship bilbycast inside a closed-source product or operate it as a network service without AGPL § 13's source-release obligation. Contact **contact@bilbycast.com** for terms. See [LICENSE.commercial](LICENSE.commercial).

AGPL's network-copyleft (§ 13) means that if you modify bilbycast and run it as a service accessed by users over a network, those users must be able to obtain the complete corresponding source of your modified version. The commercial licence removes that obligation.

Contributions are accepted under the Developer Certificate of Origin — see [DCO.md](DCO.md) and [CONTRIBUTING.md](CONTRIBUTING.md).

## Choosing a release binary

Each tagged release publishes three artefacts, all of them **full** builds (every video codec backend the edge knows about, bundled):

| Artefact                        | Target                          | Binary licence       |
|---------------------------------|---------------------------------|----------------------|
| `*-x86_64-linux-full`           | x86_64 Linux                    | AGPL-3.0-or-later combined work (bundles libx264 + libx265 under GPL-2.0-or-later; see `NOTICE.full` inside the tarball) |
| `*-aarch64-linux-full`          | ARM64 Linux                     | same as above |
| `*-aarch64-linux-rockchip`      | ARM64 Rockchip (RK3568 / RK3588) | same as above, plus RKMPP H.264/HEVC encode+decode and RGA DMA-buf transfer |

There is no separate default-only (`*-linux`, AGPL-without-encoders) artefact in the release matrix — the default feature set is still buildable from source (`cargo build --release`), it's just not published as a download. The runtime hardware probe auto-detects which compiled-in backend a host can actually open: NVENC/NVDEC on NVIDIA, QSV on Intel iGPU (x86_64 only), VAAPI on AMD (Mesa radeonsi) or Intel (iHD), RKMPP on the Rockchip artefact, and x264/x265 + libavcodec CPU decode everywhere else. Select `codec: "h264_nvenc"` / `"hevc_nvenc"` / `"h264_qsv"` / `"hevc_qsv"` (or `"h264_auto"` / `"hevc_auto"` to let the probe resolve) in your flow config on a matching host.

The full binaries link glibc 2.39+ dynamically (built on Ubuntu 24.04 / Debian 12+). libx264 + libx265 (and libnuma) are **statically linked**, so the binary needs **no codec runtime package** and is *not* tied to a distro's ABI-versioned `libx264.so`/`libx265.so` SONAME — which is exactly what broke earlier full builds on new Ubuntu releases (24.04 ships `libx264.so.164`, 26.04 ships `.165`, ABI-incompatible). The runtime apt packages it still needs are the stable-SONAME system libs: `libasound2` (on-by-default local-display output), plus `libva2 libva-drm2 libdrm2` for VAAPI and `libvpl2 intel-media-va-driver-non-free` for QSV on x86_64. NVENC needs only the proprietary NVIDIA driver. `install-edge.sh` installs these automatically. See [docs/installation.md](docs/installation.md) for download URLs and the install matrix.

**Commercial-licence customers**: a Softside Tech commercial licence covers the bilbycast source only — it cannot relicense libx264 / libx265, which remain GPL-2.0-or-later in the published full artefacts. Commercial deployments that need to avoid GPL copyleft should build from source with `video-encoder-nvenc` only (LGPL API layer; NVIDIA covers H.264/H.265 patents at the hardware layer) — the plain `cargo build --release` default feature set carries no software video encoders at all. See [LICENSE.commercial](LICENSE.commercial) for the full scope statement.

**Patent notice**: H.264 / H.265 (AVC / HEVC) are patent-encumbered codecs. Patent licensing from MPEG-LA, Access Advance, Velos Media, and other rights holders is separate from software copyright and is the responsibility of the operator in commercial deployments. See the `NOTICE.full` file inside the `*-linux-full` tarball for details.
